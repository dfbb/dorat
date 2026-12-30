use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_client::{
    ACTIVE_IDLE_TTL, CellSpan, ChromeLayout, ClientAction,
    ClientRuntime, ClientViewError, ClipboardPayload, EXIT_BANNER_HEIGHT, EchoMode, Endpoint,
    FixedUrlResult,
    GlyphKind, HitTarget, IconAtlasKind, IconInstance, KeyDownInput, KeyOutcome,
    MAX_BACKGROUND_LRU_REPLICAS, MAX_LIVE_REPLICAS, ModalAction, PlatformChrome, PopoverAction,
    PreparedScene, PointerButtonEvent, PointerCapture, PointerScrollEvent, PointerWindowOp,
    RectF, RemoteConnectStage, RemoteLoginReturn, RemoteStopReason,
    RenderKey, RuntimeOp, STALE_PREDICTION_TIMEOUT, SUPPRESS_COOLDOWN, SceneRenderOpts,
    SettingsCategory, SettingsFieldId, TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT,
    TERMINAL_TOP_PADDING_PT, TextFieldState, TopBarMetrics, ViewportGeometry, WindowCommand,
    WindowSessionView, box_drawing_rects, build_scene, build_scene_with_opts,
    coalesce_outbound_frames, is_box_drawing_or_block, is_powerline, is_procedural_mask_glyph,
    min_desktop_window_size, rasterize_procedural_mask, snap_terminal_grid,
};
use dorat_core::Rgb;
use dorat_core::config::Config;
use dorat_core::i18n::{Language, LanguagePreference, StrKey, t};
use dorat_core::icons::{WORKSPACE_ICON_COUNT, WORKSPACE_ICONS, workspace_icon_index};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, RemoteTunnelState, ResizeReason, ServerControl,
    SnapshotPhase, TabGridSize, TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage,
    WireFrame,
};
use dorat_core::security::{
    REMOTE_PASSWORD_GENERATED_LEN, normalize_remote_host, validate_password_strength,
};
use dorat_core::theme::{SelectionColor, derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabMeta, Workspace};
use dorat_vt::{
    KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput, Terminal, TerminalConfig,
    ThemeColors, default_palette_256, vt_build_id,
};

fn click_rt_point(rt: &ClientRuntime, x_pt: f32, y_pt: f32) {
    let ev = PointerButtonEvent {
        x_pt,
        y_pt,
        button: MouseButton::Left,
        mods: Mods::default(),
        click_count: 1,
     clipboard_has_content: None };
    let _ = rt.pointer_down(ev);
    let _ = rt.pointer_up(ev);
}

fn host_platform_chrome() -> PlatformChrome {
    if cfg!(target_os = "macos") {
        PlatformChrome::MacOs
    } else {
        PlatformChrome::Windows
    }
}

fn click_rt_modal_action(rt: &ClientRuntime, win_w: f32, win_h: f32, target: ModalAction) {
    let prep = rt
        .prepare_scene(host_platform_chrome(), win_w, win_h, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene for modal button click");
    let modal = prep.scene.chrome.modal.expect("modal must be open");
    let rect = modal
        .close_button
        .iter()
        .chain(modal.static_buttons.iter())
        .chain(modal.scroll_buttons.iter())
        .find(|b| b.target == target)
        .map(|b| b.rect)
        .unwrap_or_else(|| panic!("modal action {target:?} not found in scene"));
    click_rt_point(rt, rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
}

fn click_rt_settings_button(rt: &ClientRuntime, win_w: f32, win_h: f32) {
    let prep = rt
        .prepare_scene(host_platform_chrome(), win_w, win_h, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene for settings button click");
    let rect = prep.scene.chrome.settings_button.rect;
    click_rt_point(rt, rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
}

fn english_config() -> Config {
    Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    }
}

fn make_tab(id: &str, ws_id: &str, title: &str) -> TabMeta {
    TabMeta {
        id: id.to_string(),
        workspace_id: ws_id.to_string(),
        title: title.to_string(),
        initial_title: None,
        custom_title: None,
        cwd: None,
        shell: None,
        exit_state: TabExitState::Running,
        attention: false,
        agent_status: TabAgentStatus::None,
        runtime_status: Default::default(),
        cols: 80,
        rows: 25,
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
        server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
        server_pid: 4242,
        server_instance_id: "inst-remote-1".to_string(),
        resize_pull_scrollback: false,
        scrollback_max_bytes: 2 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: false,
        conpty_fallback: true,
        client_id: 7,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: None,
        max_attachment_bytes: None,
        theme: None,
        host_config: None,
    })
    .unwrap();
    let _ = view.handle_server_frame(welcome).expect("handle welcome");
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
        active_workspace_id: None,
        closed_tab_count: 0,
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
    let _ = view.handle_server_frame(WireFrame::SnapshotChunk {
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
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 101,
        data: Bytes::from_static(b";60mLIVE"),
    })
    .expect("interleaved live PtyOutput during snapshot restore");

    for range in &snap1.history_ranges {
        let _ = view.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 100,
            phase: SnapshotPhase::HistoryRecord,
            data: Bytes::copy_from_slice(&snap1.raw[range.clone()]),
        })
        .expect("decode history chunk");
    }
    let _ = view.handle_server_frame(WireFrame::SnapshotChunk {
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
        let out = view.select_tab((*tid).to_string());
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
    let make_view = |cfg: Config, is_remote: bool, tabs: Vec<TabMeta>| {
        let ws_obj = Workspace {
            tab_ids: tabs.iter().map(|t| t.id.clone()).collect(),
            last_active_tab_id: tabs.first().map(|t| t.id.clone()),
            ..ws.clone()
        };
        let mut v = WindowSessionView::new(
            if is_remote {
                ClientKind::RemoteDesktop
            } else {
                ClientKind::LocalDesktop
            },
            cfg,
            true,
            None,
        );
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![ws_obj],
                tabs,
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-work".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        v
    };
    let tabs2 = vec![
        make_tab("t1", "ws-work", "Tab 1"),
        make_tab("t2", "ws-work", "Tab 2"),
    ];
    let mut v = make_view(english_config(), false, tabs2.clone());

    // ── macOS exact order: [●●●] [<ws-icon>] [⚙] [Tab 1 ×] [Tab 2 ×] [drag gap] [+] ──
    let mac = v
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let tl = mac.traffic_lights_rect.expect("macOS traffic lights rect");
    assert!(mac.caption_min.is_none());
    assert!(mac.caption_max.is_none());
    assert!(mac.caption_close.is_none());
    assert_eq!(mac.tabs.len(), 2);
    assert!(mac.workspace_button.label.is_empty(), "workspace button must be icon-only");
    assert_eq!(mac.workspace_button.icon_index, Some(0));
    assert!(mac.workspace_button.color_dot.is_none());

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

    // ── Windows exact order: [<ws-icon>] [⚙] [Tab 1 ×] [Tab 2 ×] [drag gap] [+] [—][□][×] ──
    let win = v
        .build_scene(PlatformChrome::Windows, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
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

    // ── Local Settings modal (SettingsButton): Remote category exposes remote toggle, StopServer, Public URL ──
    let _ = v.handle_hit_target(HitTarget::SettingsButton);
    let _ = v.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let local_settings = v
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let modal = local_settings.modal.as_ref().expect("settings modal");
    assert!(
        modal
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::ToggleRemoteEnabled && b.enabled),
        "local settings Remote tab must expose enabled ToggleRemoteEnabled"
    );
    let _ = v.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Terminal,
    )));
    let term_modal = v
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(
        term_modal
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::RequestStopServer)
    );
    let _ = v.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));

    // Connected tunnel shows Public URL + latency in Settings -> Remote:
    let mut cfg_conn = english_config();
    cfg_conn.remote.enabled = true;
    cfg_conn.remote.password = "super-secret-password".to_string();
    v.reload_local_config(cfg_conn);
    v.remote_tunnel = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://pop-test.trycloudflare.com".to_string(),
        edge_colo: Some("SJC".to_string()),
        rtt_ms: Some(34),
    };
    v.mark_dirty();
    let modal_conn = v
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(
        modal_conn
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("https://pop-test.trycloudflare.com") && l.text.contains("34 ms")),
        "expected Public URL notice in settings modal, got: {:?}",
        modal_conn
            .scroll_labels
            .iter()
            .map(|l| &l.text)
            .collect::<Vec<_>>()
    );

    // Remote Settings modal omits StopServer & ToggleRemoteEnabled:
    let mut rv = make_view(english_config(), true, tabs2.clone());
    let _ = rv.handle_hit_target(HitTarget::SettingsButton);
    let _ = rv.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let rmodal = rv
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(!rmodal.scroll_buttons.iter().any(|b| matches!(
        b.target,
        ModalAction::RequestStopServer
            | ModalAction::ConfirmStopServer
            | ModalAction::ToggleRemoteEnabled
    )));

    // ── Abnormal exit banner & Restart hit test ──
    let mut exit_tabs = tabs2;
    exit_tabs[0].exit_state = TabExitState::ExitedAbnormal {
        code: 137,
        signal: Some("SIGKILL".to_string()),
    };
    let mut ev = make_view(english_config(), false, exit_tabs);
    let exited_layout = ev
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let banner = exited_layout.exit_banner.as_ref().expect("exit banner");
    assert!(banner.message.contains("SIGKILL"));
    assert!(banner.message.contains("137"));
    let (x, y) = center(banner.restart_button.rect);
    assert_eq!(
        exited_layout.hit_test(x, y),
        HitTarget::ExitBannerRestart("t1".to_string())
    );

    // ── Named empty workspace state & + New Tab button ──
    let mut empty_v = make_view(english_config(), false, Vec::new());
    let empty_layout = empty_v
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let empty = empty_layout.empty_state.as_ref().expect("empty workspace state");
    assert!(empty.message.contains("Work"));
    let (x, y) = center(empty.new_tab_button.rect);
    assert_eq!(empty_layout.hit_test(x, y), HitTarget::EmptyStateNewTab);
}

#[test]
fn test_box_drawing_graphemes_and_version_skew_fallback() {
    // 1. Every single codepoint in U+2500..=U+259F (160 chars) + Powerline U+E0B0..=U+E0BF
    // must produce either non-empty snapped procedural quads (straight box drawing & blocks)
    // or a non-empty anti-aliased procedural coverage mask (Powerline, rounded corners, diagonals).
    let cw = 10.0_f32;
    let ch = 20.0_f32;
    for cp in (0x2500u32..=0x259Fu32).chain(0xE0B0u32..=0xE0BFu32) {
        let c = char::from_u32(cp).unwrap();
        assert!(is_box_drawing_or_block(c) || is_powerline(c));
        if is_procedural_mask_glyph(c) {
            assert!(
                box_drawing_rects(c, cw, ch).is_none(),
                "procedural mask glyph U+{cp:04X} must not emit legacy quads"
            );
            let mask = rasterize_procedural_mask(c, cw as u32, ch as u32)
                .unwrap_or_else(|| panic!("expected procedural mask for U+{cp:04X}"));
            assert_eq!(mask.len(), (cw as usize) * (ch as usize));
            assert!(
                mask.iter().any(|&a| a > 0),
                "expected non-empty mask coverage for U+{cp:04X}"
            );
        } else {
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
    // Write box-drawing "┌─█▒", ZWJ emoji "👨‍💻", underlined/struck text "XY", and mask glyphs "\u{e0b0}╭╱"
    term.vt_write(
        "┌─█▒\u{1f468}\u{200d}\u{1f4bb}\x1b[4;9;53mXY\x1b[0m\u{e0b0}\u{256d}\u{2571}".as_bytes(),
    );
    term.set_selection_viewport((6, 0), (7, 0), false).unwrap();

    let mut rs = dorat_vt::RenderState::new().unwrap();
    let render_frame = rs.update(&term).unwrap();

    let mut theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    theme.selection_background = SelectionColor::CellForeground;
    theme.selection_foreground = SelectionColor::CellBackground;
    let palette = derive_chrome_palette(&theme);
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        1024.0,
        720.0,
        Config::default().ui_font_size,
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

    // Straight box drawing / block elements must NOT appear in text glyphs;
    // procedural mask glyphs must emit GlyphKind::ProceduralMask.
    for g in &scene.glyphs {
        if g.grapheme.len() == 1 {
            let ch = g.grapheme[0];
            if is_procedural_mask_glyph(ch) {
                assert_eq!(g.kind, GlyphKind::ProceduralMask);
                assert_eq!(g.draw_constraint_cells, 1);
            } else {
                assert!(
                    !is_box_drawing_or_block(ch),
                    "box drawing char {ch:?} should be rendered as quad, not font glyph"
                );
            }
        }
    }
    for expected_mask in ['\u{e0b0}', '\u{256d}', '\u{2571}'] {
        let mask_glyph = scene
            .glyphs
            .iter()
            .find(|g| g.grapheme.as_slice() == [expected_mask])
            .unwrap_or_else(|| panic!("expected ProceduralMask glyph for {expected_mask:?}"));
        assert_eq!(mask_glyph.kind, GlyphKind::ProceduralMask);
        assert_eq!(mask_glyph.draw_constraint_cells, 1);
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
        server_instance_id: "inst-skew-1".to_string(),
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 1,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: None,
        max_attachment_bytes: None,
        theme: None,
        host_config: None,
    })
    .unwrap();
    let _ = skew_view.handle_server_frame(welcome_skew).unwrap();
    assert!(skew_view.version_skew_notice);
    assert!(!skew_view.prefer_snapshot());

    let state = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![make_workspace("ws1", None, &["tab1"])],
        tabs: vec![make_tab("tab1", "ws1", "Shell")],
        tab_sizes: BTreeMap::new(),
        active_workspace_id: None,
        closed_tab_count: 0,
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
    let _ = skew_view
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
        server_instance_id: "inst-bad-1".to_string(),
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 1,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: None,
        max_attachment_bytes: None,
        theme: None,
        host_config: None,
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
        server_instance_id: "inst-desktop-1".to_string(),
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 2,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: None,
        max_attachment_bytes: None,
        theme: None,
        host_config: None,
    })
    .unwrap();
    let _ = view.handle_server_frame(welcome).unwrap();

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
        active_workspace_id: None,
        closed_tab_count: 0,
    })
    .unwrap();
    let _ = view.handle_server_frame(state).unwrap();

    // Restore a 160x45 terminal via FormatterSync containing text + mode 9001 + mode 2004 + SGR mouse.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 160,
        rows: 45,
        data: Bytes::from_static(b"hello dorat\x1b[?9001h\x1b[?2004h\x1b[?1000h\x1b[?1006h"),
    })
    .unwrap();

    // Desktop no-font-scaling: focus gain on 390x700 (8x16 cell) -> 80x43 (scale = 1.0, cols clamped >= 80, rows = floor(700/16) = 43)!
    let focus_frames = view.on_focus_change(true, (390.0, 700.0), (8.0, 16.0));
    assert!(focus_frames.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::ResizeTab {
            cols: 80,
            rows: 43,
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

    // Desktop unscaled mouse mapping (scale = 1.0, offset = 0):
    // Click at (400, 300) with 8x16 cell -> 0-based (50, 18) -> SGR 1-based (51, 19)!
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
            data: Bytes::from_static(b"\x1b[<0;51;19M"),
        }
    );

    // Non-desktop Web client still uses aspect-fit inverse-scaled mouse mapping:
    // 160x45 inside 800x600 (8x16) -> scale=0.625, offset_y=75.0
    let mut web_view = WindowSessionView::new(ClientKind::Web, Config::default(), true, None);
    let _ = web_view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("w1", None, &["t1"])],
                tabs: vec![make_tab("t1", "w1", "Main")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = web_view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 160,
            rows: 45,
            data: Bytes::from_static(b"\x1b[?1000h\x1b[?1006h"),
        })
        .unwrap();
    let margin_click = web_view.encode_mouse(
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
    assert!(margin_click.is_none(), "letterbox margin click must be ignored on web");
    let web_center_click = web_view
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
        .expect("web center mouse click encoded");
    assert_eq!(
        web_center_click,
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
                server_instance_id: "inst-uds-1".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 8 * 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: true,
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap();
            write_ipc_frame(&mut stream, &welcome).await.unwrap();

            let state = WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-a", Some("Alpha"), &["tab-a"])],
                tabs: vec![make_tab("tab-a", "ws-a", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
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
    let mut submitted_gen = 0u64;
    let mut submitted_key: Option<RenderKey> = None;
    for _ in 0..100 {
        if let Some(prepared) = runtime.prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            submitted_gen,
            submitted_key.as_ref(),
            false,
        ) {
            submitted_gen = prepared.dirty_gen;
            submitted_key = Some(prepared.key);
            let chars: String = prepared
                .scene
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

    // Idle prepare_scene returns None when nothing changed since submitted_gen/key.
    assert!(
        runtime
            .prepare_scene(
                PlatformChrome::MacOs,
                1024.0,
                720.0,
                2.0,
                8.0,
                16.0,
                None,
                submitted_gen,
                submitted_key.as_ref(),
                false,
            )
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

    // Execute FontSizeIncrease -> preserves comment in config.toml + emits ConfigChanged!
    runtime.execute(WindowCommand::FontSizeIncrease);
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

#[test]
fn test_tab_resized_before_attach_does_not_skip_pty_output() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);

    let make_welcome = |client_id: u64| {
        WireFrame::server_control(&ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: vt_build_id().to_string(),
            server_version: "0.1.0".to_string(),
            server_pid: 42,
            server_instance_id: "inst-same-42".to_string(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 8 * 1024 * 1024,
            continuation_max_bytes: 65536,
            is_local: true,
            conpty_fallback: false,
            client_id,
            search_url_template: None,
            auto_attached_tab_id: None,
            server_os: None,
            max_attachment_bytes: None,
            theme: None,
        host_config: None,
        })
        .unwrap()
    };

    // 1. Initial connection: Welcome must NOT emit redundant ListState.
    let welcome_eff = view.handle_server_frame(make_welcome(1)).unwrap();
    assert!(
        !welcome_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::ListState)
        )),
        "Welcome must not emit redundant ListState"
    );

    let state = || {
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::from([(
                "t1".to_string(),
                TabGridSize {
                    cols: 80,
                    rows: 25,
                    cell_w_px: 8,
                    cell_h_px: 16,
                },
            )]),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap()
    };
    let _ = view.handle_server_frame(state()).unwrap();

    // Populate warm replica at last_seq = 100.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 100,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"INIT:"),
    })
    .unwrap();
    assert_eq!(view.replica_last_seq("t1"), Some(100));

    // 2. Simulate disconnect & reconnect.
    view.on_disconnected();
    let _ = view.handle_server_frame(make_welcome(2)).unwrap();

    // Before StateSnapshot triggers AttachTab, another client resizes t1 -> broadcast TabResized(seq=103).
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabResized {
            tab_id: "t1".to_string(),
            cols: 110,
            rows: 32,
            cell_w_px: 8,
            cell_h_px: 16,
            seq: 103,
        })
        .unwrap(),
    )
    .unwrap();

    // TabResized MUST update tab_sizes & local replica dimensions WITHOUT advancing last_seq!
    assert_eq!(view.replica_last_seq("t1"), Some(100));
    assert_eq!(view.tab_sizes.get("t1").map(|s| (s.cols, s.rows)), Some((110, 32)));

    // 3. StateSnapshot arrives -> subsequent AttachTab MUST carry last_seq = Some(100)!
    let reattach_eff = view.handle_server_frame(state()).unwrap();
    let attach_seq = reattach_eff
        .outbound
        .iter()
        .find_map(|f| match f.parse_client_control().ok().flatten() {
            Some(ClientControl::AttachTab {
                tab_id, last_seq, ..
            }) if tab_id == "t1" => Some(last_seq),
            _ => None,
        })
        .expect("expected AttachTab for t1 on reconnect");
    assert_eq!(
        attach_seq,
        Some(100),
        "AttachTab must still carry last_seq=100 after control-plane TabResized(103)"
    );

    // 4. Subsequent PtyOutput(101..102) MUST be applied and not dropped!
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 101,
        data: Bytes::from_static(b"ALPHA"),
    })
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 102,
        data: Bytes::from_static(b"BETA"),
    })
    .unwrap();
    assert_eq!(view.replica_last_seq("t1"), Some(102));

    let rf = view.active_render_frame().unwrap().unwrap();
    let line0: String = rf.rows_data[0]
        .cells
        .iter()
        .flat_map(|c| c.grapheme.iter().copied())
        .collect();
    assert!(
        line0.contains("INIT:ALPHABETA"),
        "expected INIT:ALPHABETA without dropped PtyOutput, got: {line0:?}"
    );
}

#[test]
fn test_client_runtime_hot_reloads_config_and_unlocks_remote_toggle() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-client-hotreload-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(tmp_dir.join("themes")).unwrap();

    // Custom theme in config_path.parent()/themes (also verifies Minor #13 extra_dirs).
    let custom_theme_path = tmp_dir.join("themes").join("DoratCustomHotTheme");
    std::fs::write(
        &custom_theme_path,
        "background = #123456\nforeground = #eeeeee\n",
    )
    .unwrap();

    let config_path = tmp_dir.join("config.toml");
    std::fs::write(&config_path, "language = \"en\"\nfont_size = 13\n").unwrap();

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

    // Open Settings modal and switch to Remote category; verify Remote Access toggle is ENABLED even when empty.
    click_rt_settings_button(&runtime, 1024.0, 720.0);
    click_rt_modal_action(
        &runtime,
        1024.0,
        720.0,
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    );
    let scene_before = runtime
        .prepare_scene(host_platform_chrome(), 1024.0, 720.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene before hot reload")
        .scene;
    let modal_before = scene_before
        .chrome
        .modal
        .as_ref()
        .expect("settings modal open");
    let toggle_before = modal_before
        .scroll_buttons
        .iter()
        .find(|i| i.target == ModalAction::ToggleRemoteEnabled)
        .expect("remote toggle button present");
    assert!(
        toggle_before.enabled,
        "remote toggle must remain enabled even when remote.password is empty"
    );

    // Drain initial actions and reset wake counter before external config save.
    let _ = runtime.poll_actions();
    wakes.store(0, Ordering::SeqCst);

    // Externally atomically overwrite config.toml with a 16-char password & custom theme.
    let tmp_cfg = tmp_dir.join(".config.toml.atomic-tmp");
    std::fs::write(
        &tmp_cfg,
        "theme = \"DoratCustomHotTheme\"\nfont_size = 15\n\n[remote]\npassword = \"super-secret-16c\"\n",
    )
    .unwrap();
    std::fs::rename(&tmp_cfg, &config_path).unwrap();

    // Within 2 seconds, ClientRuntime must emit ClientAction::ConfigChanged with the new password.
    let mut reloaded_cfg: Option<Config> = None;
    for _ in 0..100 {
        for act in runtime.poll_actions() {
            if let ClientAction::ConfigChanged(cfg) = act
                && cfg.remote.password == "super-secret-16c"
            {
                reloaded_cfg = Some(cfg);
                break;
            }
        }
        if reloaded_cfg.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let cfg = reloaded_cfg.expect("expected ClientAction::ConfigChanged within 2s after external config save");
    assert!((cfg.font_size - 15.0).abs() < 0.01);
    assert_eq!(cfg.theme, "DoratCustomHotTheme");
    assert!(wakes.load(Ordering::SeqCst) > 0, "waker must fire on hot-reload");
    assert_eq!(runtime.current_config().remote.password, "super-secret-16c");

    // Verify Remote Access toggle is now UNLOCKED and custom theme from config_dir/themes applied!
    let scene_after = runtime
        .prepare_scene(host_platform_chrome(), 1024.0, 720.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene after hot reload")
        .scene;
    let modal_after = scene_after
        .chrome
        .modal
        .as_ref()
        .expect("settings modal remains open");
    let toggle_after = modal_after
        .scroll_buttons
        .iter()
        .find(|i| i.target == ModalAction::ToggleRemoteEnabled)
        .expect("remote toggle button present");
    assert!(
        toggle_after.enabled,
        "remote toggle must unlock after hot-reloading >= 12-char password"
    );
    let expected_bg = Rgb::new(0x12, 0x34, 0x56).to_f32_rgba(1.0);
    assert!(
        (scene_after.clear_color[0] - expected_bg[0]).abs() < 0.01
            && (scene_after.clear_color[1] - expected_bg[1]).abs() < 0.01
            && (scene_after.clear_color[2] - expected_bg[2]).abs() < 0.01,
        "expected custom theme background #123456 from config_path.parent()/themes, got {:?}",
        scene_after.clear_color
    );

    // Also verify editing the external theme file itself triggers hot-reload + ConfigChanged!
    let _ = runtime.poll_actions();
    std::fs::write(
        &custom_theme_path,
        "background = #654321\nforeground = #ffffff\n",
    )
    .unwrap();
    let mut saw_theme_reload = false;
    for _ in 0..100 {
        if runtime
            .poll_actions()
            .into_iter()
            .any(|a| matches!(a, ClientAction::ConfigChanged(_)))
        {
            saw_theme_reload = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_theme_reload,
        "expected ConfigChanged within 2s after external theme file edit"
    );
    let scene_theme = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 720.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene after theme file edit")
        .scene;
    let expected_bg2 = Rgb::new(0x65, 0x43, 0x21).to_f32_rgba(1.0);
    assert!(
        (scene_theme.clear_color[0] - expected_bg2[0]).abs() < 0.01
            && (scene_theme.clear_color[1] - expected_bg2[1]).abs() < 0.01
            && (scene_theme.clear_color[2] - expected_bg2[2]).abs() < 0.01,
        "expected hot-reloaded theme background #654321, got {:?}",
        scene_theme.clear_color
    );

    drop(runtime);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_ui_scale_independence_topbar_hierarchy_and_terminal_top_padding() {
    let ws = make_workspace("ws-1", Some("Work"), &["t1", "t2"]);
    let mut ui_view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = ui_view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![ws],
            tabs: vec![
                make_tab("t1", "ws-1", "ActiveTab"),
                make_tab("t2", "ws-1", "OtherTab"),
            ],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );

    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);

    let chrome_closed = ui_view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 7.5, 15.5, None)
        .unwrap()
        .chrome;
    assert_eq!(
        chrome_closed.terminal_viewport.y,
        chrome_closed.topbar_rect.bottom() + TERMINAL_TOP_PADDING_PT
    );
    assert_eq!(chrome_closed.terminal_rect(), chrome_closed.terminal_viewport);
    assert_eq!(TERMINAL_TOP_PADDING_PT, 6.0);
    // Padding strip right below topbar divider is not Terminal and not WindowDrag.
    assert_eq!(
        chrome_closed.hit_test(120.0, chrome_closed.topbar_rect.bottom() + 3.0),
        HitTarget::None
    );

    // 1. Dual-atlas UI independence: zooming terminal from ~13pt (7.5x15.5) to ~24pt (15x31)
    //    must leave UI font glyphs completely invariant in position, scale, and UI-atlas routing.
    let scene_13 = build_scene(
        None,
        chrome_closed.clone(),
        &theme,
        &palette,
        7.5,
        15.5,
        1.0,
        true,
        None,
    );
    let scene_24 = build_scene(
        None,
        chrome_closed.clone(),
        &theme,
        &palette,
        15.0,
        31.0,
        1.0,
        true,
        None,
    );
    assert_eq!(
        scene_13.overlay_ui_texts.len(),
        scene_24.overlay_ui_texts.len()
    );
    assert!(!scene_13.overlay_ui_texts.is_empty());
    for (t13, t24) in scene_13
        .overlay_ui_texts
        .iter()
        .zip(scene_24.overlay_ui_texts.iter())
    {
        assert_eq!(t13.text, t24.text);
        assert!(
            (t13.x - t24.x).abs() < 0.01,
            "logical UI text origin x must stay invariant across terminal font zoom"
        );
        assert!(
            (t24.scale - t13.scale).abs() < 0.001,
            "UI text scale must stay invariant across terminal font zoom (13pt={}, 24pt={})",
            t13.scale,
            t24.scale
        );
    }

    // 2. Topbar visual hierarchy:
    // - Active tab explicitly renders rounded `palette.tab_active_bg` quad.
    // - Inactive/unhovered `⚙` settings button has NO heavy background quad.
    let active_tab_rect = chrome_closed.tabs[0].rect;
    let active_tab_bg = palette.tab_active_bg.to_f32_rgba(1.0);
    assert!(
        scene_13.overlay_quads.iter().any(|q| {
            (q.x - active_tab_rect.x).abs() < 0.01
                && (q.y - active_tab_rect.y).abs() < 0.01
                && (q.w - active_tab_rect.w).abs() < 0.01
                && (q.h - active_tab_rect.h).abs() < 0.01
                && q.color == active_tab_bg
                && q.radius > 0.0
        }),
        "active tab must draw rounded palette.tab_active_bg quad"
    );

    let gear_rect = chrome_closed.settings_button.rect;
    let has_gear_bg = |quads: &[dorat_client::QuadInstance]| {
        quads.iter().any(|q| {
            (q.x - gear_rect.x).abs() < 0.01
                && (q.y - gear_rect.y).abs() < 0.01
                && (q.w - gear_rect.w).abs() < 0.01
                && (q.h - gear_rect.h).abs() < 0.01
        })
    };
    assert!(
        !has_gear_bg(&scene_13.overlay_quads),
        "closed/unhovered settings gear button must not render a heavy background pill"
    );

    let _ = ui_view.handle_hit_target(HitTarget::SettingsButton);
    let chrome_open = ui_view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 7.5, 15.5, None)
        .unwrap()
        .chrome;
    let scene_open = build_scene(None, chrome_open, &theme, &palette, 7.5, 15.5, 1.0, true, None);
    assert!(
        has_gear_bg(&scene_open.overlay_quads),
        "settings gear button must highlight when Settings popover is open"
    );

    // 3. Terminal top padding aligns build_scene glyph placement with inverse mouse mapping.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("w1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "w1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"A\x1b[?1000h\x1b[?1006h"),
    })
    .unwrap();

    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let vp = scene.chrome.terminal_viewport;
    assert_eq!(vp.y, 42.0);
    let glyph_a = scene
        .glyphs
        .iter()
        .find(|g| g.grapheme.as_slice() == ['A'])
        .expect("glyph A rendered");
    assert_eq!(glyph_a.y, vp.y + scene.terminal_viewport_transform.offset_y);
    assert_eq!(scene.chrome.hit_test(glyph_a.x + 1.0, glyph_a.y + 1.0), HitTarget::Terminal);

    let click_frame = view
        .encode_mouse(
            MouseInput {
                action: MouseAction::Press,
                button: Some(MouseButton::Left),
                mods: Mods::default(),
                x_px: (glyph_a.x + 1.0) - vp.x,
                y_px: (glyph_a.y + 1.0) - vp.y,
                screen_w_px: vp.w as u32,
                screen_h_px: vp.h as u32,
                cell_w_px: 8,
                cell_h_px: 16,
                any_button_pressed: true,
            },
            (vp.w, vp.h),
            (8.0, 16.0),
        )
        .expect("SGR mouse press encoded");
    assert_eq!(
        click_frame,
        WireFrame::PtyInput {
            tab_id: "t1".to_string(),
            data: Bytes::from_static(b"\x1b[<0;1;1M"),
        }
    );
}

#[test]
fn test_send_mouse_bool_return_prompt_rename_workspace_and_no_redundant_resize() {
    // 1. select_tab must NOT send a redundant ResizeTab after AttachTab with DesktopTabSwitch.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let switch_frames = view.select_tab("t2".to_string());
    assert!(
        switch_frames.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::AttachTab {
                ref tab_id,
                reason: Some(ResizeReason::DesktopTabSwitch),
                ..
            }) if tab_id == "t2"
        )),
        "select_tab must embed DesktopTabSwitch in AttachTab"
    );
    assert!(
        !switch_frames.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::ResizeTab { .. })
        )),
        "select_tab must not send a redundant ResizeTab right after AttachTab"
    );

    // 2. WindowSessionView seam: viewed_workspace_id, mouse reporting outbound bool-equivalent,
    // WorkspaceRename modal open/cancel/confirm, and inline tab rename commit.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, english_config(), true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-a", Some("Alpha"), &["tab-a"])],
                tabs: vec![make_tab("tab-a", "ws-a", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "tab-a".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 80,
            rows: 25,
            data: Bytes::from_static(b"PLAIN"),
        })
        .unwrap();
    let init_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("PLAIN scene");
    let init_txt: String = init_scene
        .glyphs
        .iter()
        .flat_map(|g| g.grapheme.iter().copied())
        .collect();
    assert!(init_txt.contains("PLAIN"), "expected PLAIN state");
    assert_eq!(view.viewed_workspace_id.as_deref(), Some("ws-a"));

    // Mouse wheel when terminal mouse reporting is OFF -> no PtyInput emitted.
    let wheel_input = MouseInput {
        action: MouseAction::Press,
        button: Some(MouseButton::WheelUp),
        mods: Mods::default(),
        x_px: 40.0,
        y_px: 40.0,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: false,
    };
    let plain_mouse_eff = view.encode_mouse_with_effects(wheel_input, (640.0, 400.0), (8.0, 16.0));
    assert!(
        !plain_mouse_eff
            .outbound
            .iter()
            .any(|f| matches!(f, WireFrame::PtyInput { .. })),
        "encode_mouse_with_effects must not emit PtyInput when mouse reporting is inactive"
    );

    // Enable SGR mouse reporting on the tab.
    let _ = view
        .handle_server_frame(WireFrame::PtyOutput {
            tab_id: "tab-a".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\x1b[?1000h\x1b[?1006hMOUSE"),
        })
        .unwrap();
    let mouse_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("MOUSE scene");
    let mouse_txt: String = mouse_scene
        .glyphs
        .iter()
        .flat_map(|g| g.grapheme.iter().copied())
        .collect();
    assert!(mouse_txt.contains("MOUSE"), "view did not apply ?1000h/?1006h");

    // Now encode_mouse_with_effects(WheelUp) MUST emit PtyInput!
    let active_mouse_eff =
        view.encode_mouse_with_effects(wheel_input, (640.0, 400.0), (8.0, 16.0));
    assert!(
        active_mouse_eff
            .outbound
            .iter()
            .any(|f| matches!(f, WireFrame::PtyInput { .. })),
        "encode_mouse_with_effects must emit PtyInput when terminal mouse reporting is active"
    );

    // Click Workspace popover rename button -> opens self-drawn WorkspaceRename modal (zero OS dialog).
    let _ = view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::RenameWorkspace(
        "ws-a".to_string(),
    )));
    let rename_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("rename modal scene");
    let rename_modal = rename_scene
        .chrome
        .modal
        .as_ref()
        .expect("WorkspaceRename modal must open");
    assert_eq!(rename_modal.title, "Rename Workspace");
    assert_eq!(rename_modal.static_fields[0].field.text, "Alpha");
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::WorkspaceRenameCancel));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_none(),
        "WorkspaceRenameCancel must close modal"
    );

    // Re-open rename modal, commit "Backend", and verify exact UpdateWorkspace frame (no '*').
    let _ = view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::RenameWorkspace(
        "ws-a".to_string(),
    )));
    assert!(view.handle_text_commit("Backend"));
    let ws_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::WorkspaceRenameConfirm));
    assert!(ws_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::UpdateWorkspace {
            ref workspace_id,
            name: Some(Some(ref n)),
            ..
        }) if workspace_id == "ws-a" && n == "Backend"
    )));
    assert!(!ws_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::UpdateWorkspace {
            name: Some(Some(ref n)),
            ..
        }) if n.ends_with('*')
    )));

    // Begin inline tab rename, commit "Editor", press Enter, and verify RenameTab frame.
    assert!(view.begin_inline_tab_rename("tab-a"));
    assert!(view.handle_text_commit("Editor"));
    let (outcome, tab_eff) = view.handle_key_down(KeyDownInput {
        mods: dorat_core::keybindings::KeyMods::default(),
        key: Some(dorat_core::keybindings::KeyCode::Enter),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(outcome, KeyOutcome::Consumed);
    assert!(tab_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::RenameTab {
            ref tab_id,
            custom_title: Some(ref t),
        }) if tab_id == "tab-a" && t == "Editor"
    )));
}

#[test]
fn test_prepare_scene_two_phase_monotonic_contract_and_deferred_present() {
    use dorat_core::protocol::encode_frame;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::Message;

    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-client-two-phase-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let config_path = tmp_dir.join("config.toml");
    std::fs::write(&config_path, "language = \"en\"\nfont_size = 13\n").unwrap();

    let server_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener = server_rt.block_on(async {
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()
    });
    let addr = listener.local_addr().unwrap();

    let server_thread = std::thread::spawn(move || {
        server_rt.block_on(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let _hello = stream.next().await;

            let welcome = WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: "0.1.0".to_string(),
                server_pid: 5150,
                server_instance_id: "inst-two-phase".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 8 * 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: false,
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap();
            sink.send(Message::Binary(encode_frame(&welcome)))
                .await
                .unwrap();

            let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Dev"), &["t1"])],
                tabs: vec![make_tab("t1", "ws1", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap();
            sink.send(Message::Binary(encode_frame(&snap)))
                .await
                .unwrap();

            let mut scrollback = String::new();
            for i in 0..80 {
                scrollback.push_str(&format!("line-{i:03}\r\n"));
            }
            scrollback.push_str("DEFERRED-OK");
            let sync = WireFrame::FormatterSync {
                tab_id: "t1".to_string(),
                sync_id: 1,
                seq: 1,
                cols: 80,
                rows: 25,
                data: Bytes::from(scrollback),
            };
            sink.send(Message::Binary(encode_frame(&sync)))
                .await
                .unwrap();

            // Keep socket open until client disconnects.
            while let Some(Ok(msg)) = stream.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        });
    });

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_clone = Arc::clone(&wakes);
    let url = normalize_remote_host(&format!("127.0.0.1:{}", addr.port()), false).unwrap();
    let runtime = ClientRuntime::spawn(
        Endpoint::Remote {
            url,
            password: "test-password-1234".to_string(),
        },
        ClientKind::RemoteDesktop,
        config_path,
        Config::default(),
        Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .expect("spawn runtime");

    // 1. Wait until terminal text arrives, WITHOUT advancing submitted_gen (simulates deferred present!).
    let mut first_prepared = None;
    for _ in 0..100 {
        if let Some(prep) = runtime.prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            0,
            None,
            false,
        ) {
            let txt: String = prep
                .scene
                .glyphs
                .iter()
                .flat_map(|g| g.grapheme.iter().copied())
                .collect();
            if txt.contains("DEFERRED-OK") {
                first_prepared = Some(prep);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let prep1: PreparedScene =
        first_prepared.expect("expected initial prepared scene with DEFERRED-OK");
    assert!(prep1.dirty_gen >= 1);

    // 2. Simulate GPU failure / deferred present: caller does NOT advance submitted_gen!
    // Re-calling prepare_scene with submitted_gen = 0 MUST still return Some(...) with full glyphs!
    let prep2: PreparedScene = runtime
        .prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            0,
            None,
            false,
        )
        .expect("deferred frame must NOT lose dirty state");
    assert_eq!(prep2.dirty_gen, prep1.dirty_gen);
    let txt2: String = prep2
        .scene
        .glyphs
        .iter()
        .flat_map(|g| g.grapheme.iter().copied())
        .collect();
    assert!(
        txt2.contains("DEFERRED-OK"),
        "cached last_frame must preserve full rendered text on retry"
    );

    // 3. Caller commits presentation: advances submitted_gen & submitted_key.
    let submitted_gen = prep2.dirty_gen;
    let submitted_key: RenderKey = prep2.key.clone();
    let key_now: RenderKey =
        runtime.make_render_key(PlatformChrome::MacOs, 1024.0, 720.0, 2.0, 8.0, 16.0, None);
    assert!(!runtime.has_pending_render(submitted_gen, Some(&submitted_key), &key_now));
    assert!(
        runtime
            .prepare_scene(
                PlatformChrome::MacOs,
                1024.0,
                720.0,
                2.0,
                8.0,
                16.0,
                None,
                submitted_gen,
                Some(&submitted_key),
                false,
            )
            .is_none()
    );

    // 4. Changing dpi_scale invalidates RenderKey even with unchanged dirty_gen.
    let key_1x = runtime.make_render_key(PlatformChrome::MacOs, 1024.0, 720.0, 1.0, 8.0, 16.0, None);
    assert!(runtime.has_pending_render(submitted_gen, Some(&submitted_key), &key_1x));
    assert!(
        runtime
            .prepare_scene(
                PlatformChrome::MacOs,
                1024.0,
                720.0,
                1.0,
                8.0,
                16.0,
                None,
                submitted_gen,
                Some(&submitted_key),
                false,
            )
            .is_some()
    );

    // 5. Hovering a chrome button via pointer_move bumps dirty_gen only when changed.
    let prep_hover = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 720.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene for workspace button rect");
    let ws_rect = prep_hover.scene.chrome.workspace_button.rect;
    let wx = ws_rect.x + ws_rect.w * 0.5;
    let wy = ws_rect.y + ws_rect.h * 0.5;
    let gen_before_hover = runtime.dirty_gen();
    runtime.pointer_move(wx, wy, Mods::default());
    let gen_after_hover = runtime.dirty_gen();
    assert!(gen_after_hover > gen_before_hover);
    runtime.pointer_move(wx, wy, Mods::default());
    assert_eq!(runtime.dirty_gen(), gen_after_hover);

    // 6. Scroll up into scrollback, then send_key & send_paste must bump dirty_gen AND wake GUI!
    let vp = prep_hover.scene.chrome.terminal_viewport;
    let scroll_up_10 = PointerScrollEvent {
        x_pt: vp.x + vp.w * 0.5,
        y_pt: vp.y + vp.h * 0.5,
        mods: Mods::default(),
        modal_delta_y_pt: 0.0,
        smooth_delta_px: None,
        discrete_notches_delta: 10.0,
        lines_per_notch: 1,
    };
    runtime.pointer_scroll(scroll_up_10);
    let gen_before_key = runtime.dirty_gen();
    wakes.store(0, Ordering::SeqCst);
    const GHOSTTY_KEY_A: i32 = 20;
    runtime.send_key(KeyInput {
        action: KeyAction::Press,
        key: GHOSTTY_KEY_A,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: "a".to_string(),
        unshifted_codepoint: 'a' as u32,
    });
    assert!(
        runtime.dirty_gen() > gen_before_key,
        "send_key in scrollback must bump dirty_gen"
    );
    assert!(
        wakes.load(Ordering::SeqCst) > 0,
        "send_key in scrollback must wake GUI"
    );

    runtime.pointer_scroll(scroll_up_10);
    let gen_before_paste = runtime.dirty_gen();
    wakes.store(0, Ordering::SeqCst);
    runtime.handle_clipboard_paste(ClipboardPayload::Text("hello".to_string()), false);
    assert!(
        runtime.dirty_gen() > gen_before_paste,
        "send_paste in scrollback must bump dirty_gen"
    );
    assert!(
        wakes.load(Ordering::SeqCst) > 0,
        "send_paste in scrollback must wake GUI"
    );

    // 7. update_local_config bumps BOTH config_gen (in RenderKey) and dirty_gen.
    let key_before_cfg =
        runtime.make_render_key(PlatformChrome::MacOs, 1024.0, 720.0, 2.0, 8.0, 16.0, None);
    let gen_before_cfg = runtime.dirty_gen();
    let mut new_cfg = runtime.current_config();
    new_cfg.opacity = 0.85;
    runtime.update_local_config(new_cfg);
    let key_after_cfg =
        runtime.make_render_key(PlatformChrome::MacOs, 1024.0, 720.0, 2.0, 8.0, 16.0, None);
    assert!(key_after_cfg.config_gen > key_before_cfg.config_gen);
    assert!(runtime.dirty_gen() > gen_before_cfg);

    drop(runtime);
    server_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

fn view_has_blocking_overlay(v: &mut WindowSessionView) -> bool {
    v.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .is_ok_and(|s| {
            s.chrome.modal.is_some()
                || s.chrome.inline_tab_rename.is_some()
                || s.chrome.context_menu.is_some()
        })
}

#[test]
fn test_send_key_and_send_paste_in_scrollback_bump_dirty_gen_and_scroll_bounds() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    let mut content = String::new();
    for i in 0..120 {
        content.push_str(&format!("scroll-row-{i:03}\r\n"));
    }
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from(content),
    })
    .unwrap();

    // At bottom bound: scrolling down further is a no-op and must NOT bump dirty_gen.
    let gen0 = view.dirty_gen();
    assert!(!view.on_scroll(5));
    assert_eq!(view.dirty_gen(), gen0);

    // Scrolling up into scrollback bumps dirty_gen.
    assert!(view.on_scroll(-10));
    let gen1 = view.dirty_gen();
    assert!(gen1 > gen0);

    // Scrolling past the top clamps, then another scroll up at top bound must NOT bump dirty_gen.
    assert!(view.on_scroll(-10_000));
    let gen_top = view.dirty_gen();
    assert!(gen_top > gen1);
    assert!(!view.on_scroll(-5));
    assert_eq!(view.dirty_gen(), gen_top);

    // encode_key while scrolled up snaps to bottom and bumps dirty_gen!
    const GHOSTTY_KEY_A: i32 = 20;
    let key_in = KeyInput {
        action: KeyAction::Press,
        key: GHOSTTY_KEY_A,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: "a".to_string(),
        unshifted_codepoint: 'a' as u32,
    };
    assert!(view.encode_key(key_in.clone()).is_some());
    let gen_after_key = view.dirty_gen();
    assert!(
        gen_after_key > gen_top,
        "encode_key while scrolled up must bump dirty_gen"
    );

    // Already at bottom: encode_key must not spuriously bump dirty_gen.
    assert!(view.encode_key(key_in).is_some());
    assert_eq!(view.dirty_gen(), gen_after_key);

    // Scroll up again, then encode_paste must snap to bottom and bump dirty_gen!
    assert!(view.on_scroll(-15));
    let gen_scrolled = view.dirty_gen();
    assert!(view.encode_paste("pasted").is_some());
    assert!(
        view.dirty_gen() > gen_scrolled,
        "encode_paste while scrolled up must bump dirty_gen"
    );
}

#[test]
fn test_tab_resized_metadata_only_pty_resize_event_dedup_and_metrics_isolation() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 10,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"BASE"),
    })
    .unwrap();
    assert_eq!(view.replica_terminal("t1").unwrap().size(), (80, 25));

    // Control-plane TabResized updates tab_sizes metadata ONLY and NEVER resizes the replica VT!
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabResized {
            tab_id: "t1".to_string(),
            cols: 120,
            rows: 40,
            cell_w_px: 8,
            cell_h_px: 16,
            seq: 11,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        view.tab_sizes.get("t1").map(|s| (s.cols, s.rows)),
        Some((120, 40))
    );
    assert_eq!(
        view.replica_terminal("t1").unwrap().size(),
        (80, 25),
        "TabResized must NOT resize replica VT out-of-band"
    );
    assert_eq!(view.replica_last_seq("t1"), Some(10));

    // Ordered data-plane PtyResizeEvent DOES resize the replica VT and advances last_seq!
    let _ = view.handle_server_frame(WireFrame::PtyResizeEvent {
        tab_id: "t1".to_string(),
        seq: 11,
        cols: 120,
        rows: 40,
        cell_w_px: 8,
        cell_h_px: 16,
    })
    .unwrap();
    assert_eq!(view.replica_terminal("t1").unwrap().size(), (120, 40));
    assert_eq!(view.replica_last_seq("t1"), Some(11));

    // on_window_resize dedups identical (tab_id, cols, rows, cell_w_px, cell_h_px).
    let r1 = view.on_window_resize((1600.0, 960.0), (16.0, 32.0));
    assert_eq!(r1.len(), 1);
    let r2 = view.on_window_resize((1604.0, 962.0), (16.0, 32.0)); // same 100x30 grid!
    assert!(r2.is_empty(), "identical grid resize must be deduplicated");
    let r3 = view.on_window_resize((1632.0, 960.0), (16.0, 32.0)); // 102x30 grid!
    assert_eq!(r3.len(), 1);

    // build_scene with logical DIP must NEVER overwrite physical last_view_px / last_cell_px!
    let metrics_before = view.last_viewport_metrics();
    assert_eq!(metrics_before, ((1632.0, 960.0), (16.0, 32.0)));
    let _scene = view
        .build_scene(PlatformChrome::MacOs, 816.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    assert_eq!(
        view.last_viewport_metrics(),
        metrics_before,
        "build_scene must not clobber physical px metrics with logical DIP"
    );
}

#[test]
fn test_server_restart_seq_gap_resync_all_ready_fallback_late_detach_and_sync_output() {
    use std::time::Instant;

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);

    let make_welcome = |pid: u32, inst: &str, client_id: u64| {
        WireFrame::server_control(&ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: vt_build_id().to_string(),
            server_version: "0.1.0".to_string(),
            server_pid: pid,
            server_instance_id: inst.to_string(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 8 * 1024 * 1024,
            continuation_max_bytes: 65536,
            is_local: true,
            conpty_fallback: false,
            client_id,
            search_url_template: None,
            auto_attached_tab_id: None,
            server_os: None,
            max_attachment_bytes: None,
            theme: None,
        host_config: None,
        })
        .unwrap()
    };

    // 1. Initial connection + warm replica on t1 (seq=50).
    let _ = view.handle_server_frame(make_welcome(42, "inst-A", 1))
        .unwrap();
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 50,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"OLD-SERVER"),
    })
    .unwrap();
    assert!(view.has_replica("t1"));

    // 2. Server restart with SAME PID but DIFFERENT server_instance_id wipes all replicas and sends fresh AttachTab { last_seq: None }!
    let gen_before_restart = view.dirty_gen();
    let restart_eff = view
        .handle_server_frame(make_welcome(42, "inst-B", 2))
        .unwrap();
    assert!(!view.has_replica("t1"), "server restart must wipe stale replicas");
    assert_eq!(view.live_replica_count(), 0);
    assert!(view.dirty_gen() > gen_before_restart);
    assert!(
        restart_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::AttachTab {
                ref tab_id,
                last_seq: None,
                ..
            }) if tab_id == "t1"
        )),
        "server restart must trigger fresh AttachTab with last_seq: None"
    );

    // 3. Sequence gap on PtyOutput drops replica and requests AttachTab { last_seq: None, prefer_snapshot: true }.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 2,
        seq: 10,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"OK"),
    })
    .unwrap();
    let gap_eff = view
        .handle_server_frame(WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 12, // gap! expected 11
            data: Bytes::from_static(b"GAP"),
        })
        .unwrap();
    assert!(!view.has_replica("t1"), "seq gap must drop replica immediately");
    assert!(gap_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab {
            ref tab_id,
            last_seq: None,
            prefer_snapshot: true,
            ..
        }) if tab_id == "t1"
    )));

    // 4. SnapshotPhase::Ready decode error falls back to AttachTab { last_seq: None, prefer_snapshot: false }.
    let corrupt_eff = view
        .handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 3,
            snapshot_seq: 15,
            phase: SnapshotPhase::Ready,
            data: Bytes::from_static(b"corrupt-snapshot-payload"),
        })
        .expect("corrupt Ready chunk must recover instead of hard-failing");
    assert!(!view.has_replica("t1"));
    assert!(corrupt_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab {
            ref tab_id,
            last_seq: None,
            prefer_snapshot: false,
            ..
        }) if tab_id == "t1"
    )));

    // 5. ResyncRequired with empty tab_id invalidates ALL replicas (visible + background LRU) and re-attaches active tab.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 4,
        seq: 20,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"T1"),
    })
    .unwrap();
    let _ = view.select_tab("t2".to_string());
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t2".to_string(),
        sync_id: 5,
        seq: 30,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"T2"),
    })
    .unwrap();
    assert_eq!(view.live_replica_count(), 2);
    assert_eq!(view.background_lru_len(), 1);

    let resync_all_eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::ResyncRequired {
                tab_id: String::new(),
                reason: "global overflow".to_string(),
                oldest_available_seq: None,
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(view.live_replica_count(), 0);
    assert_eq!(view.background_lru_len(), 0);
    assert!(resync_all_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab {
            ref tab_id,
            last_seq: None,
            ..
        }) if tab_id == "t2"
    )));

    // 6. Late FormatterSync for an unsubscribed/detached tab is dropped and never resurrects a zombie replica.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t-zombie".to_string(),
        sync_id: 99,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"ZOMBIE"),
    })
    .unwrap();
    assert!(!view.has_replica("t-zombie"));

    // 7. DEC Mode 2026 Synchronized Output holds non-forced renders up to 150ms and clears on ?2026l.
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t2".to_string(),
        sync_id: 6,
        seq: 40,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"READY"),
    })
    .unwrap();
    let t0 = Instant::now();
    assert!(!view.is_sync_output_held(t0));
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t2".to_string(),
        seq: 41,
        data: Bytes::from_static(b"\x1b[?2026hMIDFRAME"),
    })
    .unwrap();
    assert!(view.is_sync_output_held(Instant::now()));
    assert!(view.sync_hold_deadline().is_some());
    assert!(
        !view.is_sync_output_held(Instant::now() + Duration::from_millis(200)),
        "sync output hold must clear after 150ms safety deadline"
    );
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t2".to_string(),
        seq: 42,
        data: Bytes::from_static(b"END\x1b[?2026l"),
    })
    .unwrap();
    assert!(!view.is_sync_output_held(Instant::now()));
    assert!(view.sync_hold_deadline().is_none());
}

#[test]
fn test_desktop_no_font_scaling_padding_and_min_window_size() {
    let metrics = TopBarMetrics::default();
    let (min_w, min_h) = min_desktop_window_size(metrics, 8.0, 16.0, false);
    assert_eq!(min_w, 80.0 * 8.0 + TERMINAL_SIDE_PADDING_PT * 2.0);
    assert_eq!(
        min_h,
        metrics.height_pt
            + TERMINAL_TOP_PADDING_PT
            + 25.0 * 16.0
            + TERMINAL_BOTTOM_PADDING_PT
    );

    let (min_w_banner, min_h_banner) = min_desktop_window_size(metrics, 8.0, 16.0, true);
    assert_eq!(min_w_banner, min_w);
    assert_eq!(min_h_banner, min_h + EXIT_BANNER_HEIGHT);

    // At exact min_desktop_window_size, terminal_viewport fits exactly 80x25 cells + safe padding!
    let chrome_min = ChromeLayout::initial(
        PlatformChrome::MacOs,
        min_w,
        min_h,
        Config::default().ui_font_size,
    );
    assert_eq!(chrome_min.terminal_viewport.x, TERMINAL_SIDE_PADDING_PT);
    assert_eq!(chrome_min.terminal_viewport.w, 80.0 * 8.0);
    assert_eq!(chrome_min.terminal_viewport.h, 25.0 * 16.0);
    assert_eq!(
        min_h - chrome_min.terminal_viewport.bottom(),
        TERMINAL_BOTTOM_PADDING_PT
    );

    // Even when window is smaller than 80x25, desktop build_scene MUST keep scale == 1.0!
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let tiny_chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        300.0,
        200.0,
        Config::default().ui_font_size,
    );
    let tiny_scene = build_scene(
        None,
        tiny_chrome,
        &theme,
        &palette,
        8.0,
        16.0,
        1.0,
        true,
        None,
    );
    assert_eq!(tiny_scene.terminal_viewport_transform.scale, 1.0);
    assert_eq!(tiny_scene.terminal_viewport_transform.offset_x, 0.0);
    assert_eq!(tiny_scene.terminal_viewport_transform.offset_y, 0.0);
}

#[test]
fn test_icon_only_workspace_button_and_64_icon_picker() {
    let mut ws1 = make_workspace("ws-1", Some("Coding"), &["t1"]);
    ws1.icon = "terminal".to_string();
    let mut ws2 = make_workspace("ws-2", Some("Deploy"), &["t2"]);
    ws2.icon = "rocket".to_string();

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![ws1, ws2],
            tabs: vec![make_tab("t1", "ws-1", "Sh1"), make_tab("t2", "ws-2", "Sh2")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // 1. Default workspace button: icon-only, empty label, icon_index == Some(0), one 20x20 Workspace overlay_icon + UI icons.
    let scene1 = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene1.chrome.workspace_button.label.is_empty());
    assert_eq!(scene1.chrome.workspace_button.icon_index, Some(0));
    assert!(scene1.chrome.workspace_button.color_dot.is_none());
    let ws_icons1: Vec<IconInstance> = scene1
        .overlay_icons
        .iter()
        .copied()
        .filter(|i| i.atlas == IconAtlasKind::Workspace)
        .collect();
    assert_eq!(ws_icons1.len(), 1);
    let ws_icon: IconInstance = ws_icons1[0];
    assert_eq!(ws_icon.icon_index, 0);
    assert_eq!(ws_icon.w, 20.0);
    assert_eq!(ws_icon.h, 20.0);
    assert_eq!(ws_icon.alpha, 1.0);
    // Topbar also emits UI atlas icons (Settings + Tab Close + New Tab)
    assert!(
        scene1
            .overlay_icons
            .iter()
            .filter(|i| i.atlas == IconAtlasKind::Ui)
            .count()
            >= 3
    );

    // 2. Switching active workspace immediately switches workspace_button.icon_index to ws-2 ("rocket" = 7).
    let _ = view.select_workspace("ws-2".to_string());
    let scene2 = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let rocket_idx = workspace_icon_index("rocket");
    assert_eq!(scene2.chrome.workspace_button.icon_index, Some(rocket_idx));
    let ws_icons2: Vec<IconInstance> = scene2
        .overlay_icons
        .iter()
        .copied()
        .filter(|i| i.atlas == IconAtlasKind::Workspace)
        .collect();
    assert_eq!(ws_icons2.len(), 1);
    assert_eq!(ws_icons2[0].icon_index, rocket_idx);

    // 3. Clicking workspace icon opens foreground WorkspaceIconPicker modal (NEVER inline in popover).
    let _ = view.handle_hit_target(HitTarget::WorkspaceButton);
    view.toggle_workspace_icon_picker("ws-2".to_string());
    let scene_picker = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene_picker.chrome.popover.is_none(),
        "opening foreground icon picker modal must close the workspace dropdown popover"
    );
    let modal = scene_picker
        .chrome
        .modal
        .as_ref()
        .expect("foreground WorkspaceIconPicker modal open");
    assert!(
        modal
            .static_labels
            .iter()
            .any(|l| l.text.contains("Deploy") && l.text.contains("Coding")),
        "expected selected icon caption in modal, got: {:?}",
        modal.static_labels
    );
    assert_eq!(
        modal.scroll_icon_tiles.len(),
        WORKSPACE_ICON_COUNT,
        "foreground workspace icon picker modal must render all 64 preset icons"
    );
    for (i, tile) in modal.scroll_icon_tiles.iter().enumerate() {
        assert_eq!(tile.icon_index, WORKSPACE_ICONS[i].index);
        assert_eq!(tile.selected, WORKSPACE_ICONS[i].id == "rocket");
        assert_eq!(
            tile.target,
            ModalAction::WorkspaceIconPickerSelect(
                "ws-2".to_string(),
                WORKSPACE_ICONS[i].id.to_string()
            )
        );
    }
    // 1 topbar ws icon in base overlay + 64 picker tiles inside scissored modal scroll layer!
    let ws_icons_picker = scene_picker
        .overlay_icons
        .iter()
        .chain(scene_picker.overlay_layers.iter().flat_map(|l| l.icons.iter()))
        .filter(|i| i.atlas == IconAtlasKind::Workspace)
        .count();
    assert_eq!(ws_icons_picker, 1 + WORKSPACE_ICON_COUNT);

    // Hovering an icon tile in the modal updates the live caption line.
    assert!(view.set_hovered_target(Some(HitTarget::ModalItem(
        ModalAction::WorkspaceIconPickerSelect("ws-2".to_string(), "robot".to_string()),
    ))));
    let scene_hover = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_hover = scene_hover.chrome.modal.as_ref().unwrap();
    assert!(
        modal_hover
            .static_labels
            .iter()
            .any(|l| l.text.contains("AI Agent") && l.text.contains("AI & Data")),
        "expected hovered icon label+category caption, got: {:?}",
        modal_hover.static_labels
    );

    // On a short window, the foreground modal strictly clamps inside the viewport and supports scrolling.
    let scene_tiny = view
        .build_scene(PlatformChrome::MacOs, 420.0, 240.0, 8.0, 16.0, None)
        .unwrap();
    let modal_tiny = scene_tiny.chrome.modal.as_ref().unwrap();
    assert!(modal_tiny.modal_rect.right() <= 420.0 && modal_tiny.modal_rect.bottom() <= 240.0);
    assert!(
        modal_tiny.max_scroll() > 0.0,
        "foreground icon picker must scroll on short windows instead of overflowing off-screen"
    );
    let mx = modal_tiny.modal_rect.x + modal_tiny.modal_rect.w * 0.5;
    let my = modal_tiny.modal_rect.y + modal_tiny.modal_rect.h * 0.5;
    assert!(view.handle_modal_scroll(mx, my, 48.0));
    let scene_scrolled = view
        .build_scene(PlatformChrome::MacOs, 420.0, 240.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene_scrolled.chrome.modal.as_ref().unwrap().scroll_y > 0.0);

    // 4. Selecting an icon emits ClientControl::UpdateWorkspace { icon: Some(...) } and closes modal!
    let out = view.select_workspace_icon("ws-2".to_string(), "brain");
    assert!(view.icon_picker_workspace().is_none());
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_none()
    );
    assert!(out.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::UpdateWorkspace {
            ref workspace_id,
            name: None,
            color: None,
            icon: Some(ref icon_id),
        }) if workspace_id == "ws-2" && icon_id == "brain"
    )));
    let scene_updated = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert_eq!(
        scene_updated.chrome.workspace_button.icon_index,
        Some(workspace_icon_index("brain"))
    );
}

#[test]
fn test_remote_tunnel_status_update_does_not_redraw_when_settings_closed() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let init_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(init_scene.chrome.modal.is_none());
    assert!(init_scene.chrome.popover.is_none());
    assert!(!view.needs_remote_rtt_poll());

    let before_gen = view.dirty_gen();
    let connected_state = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://silent-bg.trycloudflare.com".to_string(),
        edge_colo: Some("SJC".to_string()),
        rtt_ms: Some(38),
    };
    let logs = vec![TunnelLogEntry {
        timestamp_secs: 45_001,
        level: TunnelLogLevel::Info,
        message: "Registered at edge colo SJC".to_string(),
    }];
    let frame = WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
        state: connected_state.clone(),
        logs: logs.clone(),
    })
    .unwrap();
    let effects = view.handle_server_frame(frame).unwrap();

    assert_eq!(view.remote_tunnel, connected_state);
    assert_eq!(view.remote_tunnel_logs, logs);
    assert_eq!(
        view.dirty_gen(),
        before_gen,
        "background RemoteTunnelStatus must NOT increment dirty_gen while Settings is closed"
    );
    assert!(
        !effects.actions.contains(&ClientAction::Redraw),
        "background RemoteTunnelStatus must NOT emit ClientAction::Redraw while Settings is closed"
    );
    assert!(
        !view.needs_remote_rtt_poll(),
        "needs_remote_rtt_poll must remain false while Settings -> Remote is closed"
    );

    // ServerStatusReport while Settings is closed also updates silently with zero redraws.
    let status_frame = WireFrame::server_control(&ServerControl::ServerStatusReport {
        pid: 42,
        version: "0.1.0".to_string(),
        vt_build_id: vt_build_id().to_string(),
        workspace_count: 1,
        tab_count: 1,
        local_clients: 1,
        remote_clients: 2,
        remote_enabled: true,
        remote_listen_addr: Some("127.0.0.1:7681".to_string()),
        conpty_fallback: false,
        uptime_secs: 100,
        remote_tunnel: connected_state.clone(),
        remote_tunnel_logs: logs.clone(),
    })
    .unwrap();
    let status_eff = view.handle_server_frame(status_frame).unwrap();
    assert_eq!(view.connected_clients, 3);
    assert_eq!(view.remote_listening.as_deref(), Some("127.0.0.1:7681"));
    assert_eq!(view.dirty_gen(), before_gen);
    assert!(!status_eff.actions.contains(&ClientAction::Redraw));

    // Even when Settings is open on a DIFFERENT category (Appearance), tunnel updates must not redraw.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let appearance_gen = view.dirty_gen();
    let connecting_frame = WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
        state: RemoteTunnelState::Connecting {
            stage: TunnelStage::ConnectingQuic,
            progress_pct: 65,
            detail: "Dialing edge".to_string(),
        },
        logs,
    })
    .unwrap();
    let appearance_eff = view.handle_server_frame(connecting_frame).unwrap();
    assert_eq!(view.dirty_gen(), appearance_gen);
    assert!(!appearance_eff.actions.contains(&ClientAction::Redraw));
    assert!(!view.needs_remote_rtt_poll());
}

#[test]
fn test_remote_tunnel_status_redraws_and_enables_rtt_poll_when_settings_remote_open() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    assert!(
        !view.needs_remote_rtt_poll(),
        "RTT poll must remain false until tunnel reaches Connected"
    );

    let before_gen = view.dirty_gen();
    let connected = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://live-ui.trycloudflare.com".to_string(),
        edge_colo: Some("SJC".to_string()),
        rtt_ms: Some(38),
    };
    let logs = vec![TunnelLogEntry {
        timestamp_secs: 45_123,
        level: TunnelLogLevel::Info,
        message: "Connected".to_string(),
    }];
    let frame = WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
        state: connected.clone(),
        logs: logs.clone(),
    })
    .unwrap();
    let effects = view.handle_server_frame(frame).unwrap();
    assert!(view.dirty_gen() > before_gen);
    assert!(effects.actions.contains(&ClientAction::Redraw));
    assert!(view.needs_remote_rtt_poll());

    // First ServerStatusReport with identical fields (apart from client count / listen addr) updates once.
    let report = ServerControl::ServerStatusReport {
        pid: 10,
        version: "0.1.0".to_string(),
        vt_build_id: vt_build_id().to_string(),
        workspace_count: 1,
        tab_count: 1,
        local_clients: 1,
        remote_clients: 0,
        remote_enabled: true,
        remote_listen_addr: Some("127.0.0.1:7681".to_string()),
        conpty_fallback: false,
        uptime_secs: 10,
        remote_tunnel: connected.clone(),
        remote_tunnel_logs: logs.clone(),
    };
    let _ = view
        .handle_server_frame(WireFrame::server_control(&report).unwrap())
        .unwrap();
    let stable_gen = view.dirty_gen();

    // Identical ServerStatusReport (same RTT & fields) must NOT trigger a redundant redraw!
    let dup_eff = view
        .handle_server_frame(WireFrame::server_control(&report).unwrap())
        .unwrap();
    assert_eq!(view.dirty_gen(), stable_gen);
    assert!(!dup_eff.actions.contains(&ClientAction::Redraw));

    // Updated RTT MUST redraw!
    let updated_report = ServerControl::ServerStatusReport {
        pid: 10,
        version: "0.1.0".to_string(),
        vt_build_id: vt_build_id().to_string(),
        workspace_count: 1,
        tab_count: 1,
        local_clients: 1,
        remote_clients: 0,
        remote_enabled: true,
        remote_listen_addr: Some("127.0.0.1:7681".to_string()),
        conpty_fallback: false,
        uptime_secs: 13,
        remote_tunnel: RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://live-ui.trycloudflare.com".to_string(),
            edge_colo: Some("SJC".to_string()),
            rtt_ms: Some(42),
        },
        remote_tunnel_logs: logs.clone(),
    };
    let rtt_eff = view
        .handle_server_frame(WireFrame::server_control(&updated_report).unwrap())
        .unwrap();
    assert!(view.dirty_gen() > stable_gen);
    assert!(rtt_eff.actions.contains(&ClientAction::Redraw));

    // Switching category away from Remote disables RTT polling immediately.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    assert!(!view.needs_remote_rtt_poll());

    // Closing modal stops RTT polling cleanly.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::Close));
    assert!(!view.needs_remote_rtt_poll());

    // Remote desktop client must never poll local RTT even if Settings -> Remote is open.
    let mut remote_view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        Config::default(),
        true,
        Some("https://host.trycloudflare.com".to_string()),
    );
    let _ = remote_view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    remote_view.remote_tunnel = connected;
    assert!(!remote_view.needs_remote_rtt_poll());
}

#[test]
fn test_settings_remote_modal_renders_progress_status_latency_error_and_logs() {
    let mut cfg = english_config();
    cfg.remote.password.clear();
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));

    // 1. Disabled + empty password: no progress bar, 2 clean cards (Remote Access + Tunnel Log),
    //    zero proxy/bind-address fields, Remote Access toggle ENABLED.
    let scene_disabled = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_disabled = scene_disabled.chrome.modal.as_ref().unwrap();
    assert!(modal_disabled.scroll_progress_bars.is_empty());
    assert!(
        modal_disabled
            .scroll_cards
            .iter()
            .any(|c| c.title.as_deref() == Some("Remote Access"))
    );
    assert!(
        modal_disabled
            .scroll_cards
            .iter()
            .any(|c| c.title.as_deref() == Some("Tunnel Log (UTC)"))
    );
    assert!(
        !modal_disabled
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("Trusted Proxy") || l.text.contains("Bind Address")),
        "Settings -> Remote must not expose proxy or non-127.0.0.1 bind settings"
    );
    let toggle = modal_disabled
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::ToggleRemoteEnabled)
        .expect("Remote Access toggle button");
    assert!(toggle.enabled, "Remote Access toggle must be unlocked when password empty");
    assert!(
        modal_disabled
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::RegenerateRemotePassword && b.enabled)
    );
    // Also verify build-version skew notice fires for stale server_version while keeping snapshot compat.
    let mut skew_check = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = skew_check
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: "0.0.0-stale".to_string(),
                server_pid: 99,
                server_instance_id: "stale-inst".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: true,
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap(),
        )
        .unwrap();
    assert!(skew_check.version_skew_notice);
    assert!(skew_check.prefer_snapshot());

    // 2. Connecting (ConnectingQuic, 65%): progress == 0.65, danger == false, emits track+fill quads.
    view.local_config.remote.enabled = true;
    view.local_config.remote.password = "valid-remote-password-123".to_string();
    view.remote_listening = Some("127.0.0.1:7681".to_string());
    view.remote_tunnel = RemoteTunnelState::Connecting {
        stage: TunnelStage::ConnectingQuic,
        progress_pct: 65,
        detail: "Dialing Cloudflare edge...".to_string(),
    };
    view.mark_dirty();
    let scene_conn = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_conn = scene_conn.chrome.modal.as_ref().unwrap();
    assert_eq!(modal_conn.scroll_progress_bars.len(), 1);
    let bar = &modal_conn.scroll_progress_bars[0];
    assert!((bar.progress - 0.65).abs() < 0.001);
    assert!(!bar.danger);
    assert!(bar.active);
    assert!(
        modal_conn
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("Connecting QUIC") && l.text.contains("65%"))
    );
    // Scissored scroll layer must emit both track and fill quads for the progress bar.
    let scroll_layer = scene_conn
        .overlay_layers
        .iter()
        .find(|l| l.clip_rect == modal_conn.scroll_viewport)
        .expect("scissored scroll overlay layer");
    let matching_bar_quads = scroll_layer
        .quads
        .iter()
        .filter(|q| (q.y - bar.rect.y).abs() < 0.01 && (q.h - bar.rect.h).abs() < 0.01)
        .count();
    assert_eq!(matching_bar_quads, 2, "expected track + fill quad for progress bar");

    // 3. Connected (SJC, 38 ms): progress == 1.0, status has Connected (SJC) + 38 ms, Copy URL/Token enabled.
    view.remote_tunnel = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://bright-otter.trycloudflare.com".to_string(),
        edge_colo: Some("SJC".to_string()),
        rtt_ms: Some(38),
    };
    view.mark_dirty();
    let scene_ready = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_ready = scene_ready.chrome.modal.as_ref().unwrap();
    assert_eq!(modal_ready.scroll_progress_bars.len(), 1);
    assert!((modal_ready.scroll_progress_bars[0].progress - 1.0).abs() < 0.001);
    assert!(!modal_ready.scroll_progress_bars[0].danger);
    assert!(
        modal_ready
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("Connected (SJC)") && l.text.contains("38 ms"))
    );
    assert!(
        modal_ready
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("Cloudflare: https://bright-otter.trycloudflare.com"))
    );
    assert!(
        modal_ready
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::CopyPublicUrl && b.enabled)
    );
    assert!(
        modal_ready
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::CopyRemoteToken && b.enabled)
    );
    assert!(
        !modal_ready
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::RetryRemoteTunnel)
    );

    // 3b. Connected via SSH fallback provider (tunnl.gg, no edge colo, 42 ms) renders provider label
    //     while preserving the single-toggle card layout.
    view.remote_tunnel = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::TunnlGg),
        public_url: "https://fresh-star.tunnl.gg:443".to_string(),
        edge_colo: None,
        rtt_ms: Some(42),
    };
    view.mark_dirty();
    let scene_ssh = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_ssh = scene_ssh.chrome.modal.as_ref().unwrap();
    assert!(
        modal_ssh
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("tunnl.gg: https://fresh-star.tunnl.gg:443")
                && l.text.contains("42 ms"))
    );
    assert!(
        modal_ssh
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::ToggleRemoteEnabled)
    );

    // 4. Reconnecting (legacy provider: None falls back to "Cloudflare"): danger label contains last_error, Retry button present.
    view.remote_tunnel = RemoteTunnelState::Reconnecting {
        provider: None,
        public_url: Some("https://bright-otter.trycloudflare.com".to_string()),
        stage: TunnelStage::Backoff,
        progress_pct: 40,
        attempt: 2,
        last_error: "QUIC handshake timed out".to_string(),
    };
    view.mark_dirty();
    let scene_reconn = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_reconn = scene_reconn.chrome.modal.as_ref().unwrap();
    assert!(
        modal_reconn
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("Cloudflare: https://bright-otter.trycloudflare.com"))
    );
    assert!(
        modal_reconn
            .scroll_labels
            .iter()
            .any(|l| l.danger && l.text.contains("QUIC handshake timed out"))
    );
    assert!(
        modal_reconn
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::RetryRemoteTunnel && b.enabled)
    );

    // 5. Error with retry_in_secs + populated 15 tunnel log entries (shows latest 12 + Copy Log).
    view.remote_tunnel = RemoteTunnelState::Error {
        message: "Unable to reach Cloudflare (UDP 7844 blocked)".to_string(),
        retry_in_secs: Some(60),
    };
    view.remote_tunnel_logs = (0..15)
        .map(|i| TunnelLogEntry {
            timestamp_secs: 36_600 + i,
            level: match i % 3 {
                0 => TunnelLogLevel::Info,
                1 => TunnelLogLevel::Warn,
                _ => TunnelLogLevel::Error,
            },
            message: format!("tunnel event #{i}"),
        })
        .collect();
    view.mark_dirty();
    let scene_err = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal_err = scene_err.chrome.modal.as_ref().unwrap();
    assert_eq!(modal_err.scroll_progress_bars.len(), 1);
    assert!(modal_err.scroll_progress_bars[0].danger);
    assert!(
        modal_err
            .scroll_labels
            .iter()
            .any(|l| l.danger && l.text.contains("UDP 7844 blocked"))
    );
    assert!(
        modal_err
            .scroll_labels
            .iter()
            .any(|l| l.danger && l.text.contains("Next auto-retry in 60s"))
    );
    assert!(
        modal_err
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::RetryRemoteTunnel && b.enabled)
    );
    assert!(
        modal_err
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::CopyTunnelLog && b.enabled)
    );
    // Latest 12 of 15 entries rendered (events #3..=#14, NOT #0..=#2)
    assert!(
        modal_err
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("10:10:14 [ERR] tunnel event #14"))
    );
    assert!(
        modal_err
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("10:10:03 [INFO] tunnel event #3"))
    );
    assert!(
        !modal_err
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("tunnel event #0"))
    );
    assert!(modal_err.modal_rect.right() <= 1024.0 && modal_err.modal_rect.bottom() <= 720.0);
    assert!(modal_err.max_scroll() > 0.0);
}

#[cfg(unix)]
#[test]
fn test_modal_actions_copy_url_copy_token_regenerate_retry_copy_log() {
    use dorat_core::security::format_remote_url_with_token;

    let custom_pw = "my+pass&100%#ok";
    let mut initial_cfg = english_config();
    initial_cfg.remote.enabled = true;
    initial_cfg.remote.password = custom_pw.to_string();
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, initial_cfg, true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
                state: RemoteTunnelState::Connected {
                    provider: Some(TunnelProvider::Cloudflare),
                    public_url: "https://demo.trycloudflare.com".to_string(),
                    edge_colo: Some("SJC".to_string()),
                    rtt_ms: Some(38),
                },
                logs: vec![
                    TunnelLogEntry {
                        timestamp_secs: 3_661,
                        level: TunnelLogLevel::Info,
                        message: "Assigned https://demo.trycloudflare.com".to_string(),
                    },
                    TunnelLogEntry {
                        timestamp_secs: 3_662,
                        level: TunnelLogLevel::Warn,
                        message: "Retrying alternate edge".to_string(),
                    },
                    TunnelLogEntry {
                        timestamp_secs: 3_663,
                        level: TunnelLogLevel::Error,
                        message: "Transient timeout".to_string(),
                    },
                ],
            })
            .unwrap(),
        )
        .unwrap();

    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let scene = view
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    assert!(
        scene
            .chrome
            .modal
            .as_ref()
            .unwrap()
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("https://demo.trycloudflare.com"))
    );

    // 1. CopyPublicUrl: percent-encodes custom password with + & % #
    let eff_url = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyPublicUrl));
    let expected_url = format_remote_url_with_token("https://demo.trycloudflare.com", custom_pw);
    assert!(
        eff_url
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(s) if s == &expected_url))
    );

    // 2. Unsaved password draft: CopyPublicUrl still copies active saved password and warns!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::RemotePassword,
    )));
    assert!(view.handle_text_commit("-unsaved"));
    let eff_draft = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyPublicUrl));
    assert!(
        eff_draft
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(s) if s == &expected_url))
    );
    let scene_warn = view
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    assert!(
        scene_warn
            .chrome
            .modal
            .as_ref()
            .unwrap()
            .static_labels
            .iter()
            .any(|l| l.text.contains("unsaved") && l.text.contains("active saved"))
    );

    // 3. CopyRemoteToken: copies active saved password
    let eff_tok = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyRemoteToken));
    assert!(
        eff_tok
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(s) if s == custom_pw))
    );

    // 4. CopyTunnelLog: formats all stored tunnel logs
    let eff_log = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyTunnelLog));
    let copied_log = eff_log
        .actions
        .iter()
        .find_map(|a| match a {
            ClientAction::CopyClipboard(s) => Some(s.clone()),
            _ => None,
        })
        .expect("CopyTunnelLog must emit CopyClipboard");
    assert!(copied_log.contains("01:01:01 [INFO] Assigned https://demo.trycloudflare.com"));
    assert!(copied_log.contains("01:01:02 [WARN] Retrying alternate edge"));
    assert!(copied_log.contains("01:01:03 [ERR] Transient timeout"));

    // 5. RegenerateRemotePassword: emits CommitConfig (no ConfigChanged until commit succeeds)
    let eff_regen =
        view.handle_hit_target(HitTarget::ModalItem(ModalAction::RegenerateRemotePassword));
    assert!(
        !eff_regen
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::ConfigChanged(_)))
    );
    assert_eq!(view.local_config.remote.password, custom_pw);
    let commit = eff_regen
        .runtime_ops
        .into_iter()
        .find_map(|op| match op {
            RuntimeOp::CommitConfig(c) => Some(*c),
            _ => None,
        })
        .expect("expected RuntimeOp::CommitConfig");
    let committed_eff = view.complete_config_commit(commit, Ok(()));
    let regen_pw = view.local_config.remote.password.clone();
    assert_eq!(regen_pw.len(), REMOTE_PASSWORD_GENERATED_LEN);
    assert_ne!(regen_pw, custom_pw);
    assert!(validate_password_strength(&regen_pw).is_ok());
    assert!(committed_eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(c) if c.remote.password == regen_pw
    )));
    let scene_regen = view
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            2.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    let pw_field = scene_regen
        .chrome
        .modal
        .as_ref()
        .unwrap()
        .scroll_fields
        .iter()
        .find(|f| f.target == ModalAction::FocusSettingsField(SettingsFieldId::RemotePassword))
        .expect("RemotePassword field");
    assert_eq!(pw_field.field.text, regen_pw);

    // 6. RetryRemoteTunnel: emits ClientControl::RetryRemoteTunnel
    let eff_retry = view.handle_hit_target(HitTarget::ModalItem(ModalAction::RetryRemoteTunnel));
    assert!(eff_retry.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::RetryRemoteTunnel)
    )));
}

#[test]
fn test_toggle_remote_enabled_auto_generates_password_and_rejects_short_draft() {
    let mut cfg = english_config();
    cfg.remote.enabled = false;
    cfg.remote.password.clear();
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None);

    // 1. Open Settings -> Remote with empty password; type short non-empty draft -> MUST reject!
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::RemotePassword,
    )));
    assert!(view.handle_text_commit("too-short"));
    let eff_short = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ToggleRemoteEnabled));
    assert!(eff_short.runtime_ops.is_empty());
    assert!(!view.local_config.remote.enabled);

    // 2. Reopen Settings -> Remote (empty password) and click ToggleRemoteEnabled -> auto-generates 32-char password!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::Close));
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let eff_gen = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ToggleRemoteEnabled));
    let commit = eff_gen
        .runtime_ops
        .into_iter()
        .find_map(|op| match op {
            RuntimeOp::CommitConfig(c) => Some(*c),
            _ => None,
        })
        .expect("expected CommitConfig");
    let _ = view.complete_config_commit(commit, Ok(()));
    assert!(view.local_config.remote.enabled);
    assert_eq!(view.local_config.remote.password.len(), REMOTE_PASSWORD_GENERATED_LEN);
    assert!(validate_password_strength(&view.local_config.remote.password).is_ok());

    // Turning Remote Access back Off commits cleanly.
    let eff_off = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ToggleRemoteEnabled));
    let commit_off = eff_off
        .runtime_ops
        .into_iter()
        .find_map(|op| match op {
            RuntimeOp::CommitConfig(c) => Some(*c),
            _ => None,
        })
        .expect("expected CommitConfig for off");
    let _ = view.complete_config_commit(commit_off, Ok(()));
    assert!(!view.local_config.remote.enabled);

    // 3. PopoverAction::ToggleRemoteServer with empty password also auto-generates 32-char password + enables!
    let mut pop_view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let eff_pop =
        pop_view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer));
    let pop_commit = eff_pop
        .runtime_ops
        .into_iter()
        .find_map(|op| match op {
            RuntimeOp::CommitConfig(c) => Some(*c),
            _ => None,
        })
        .expect("expected CommitConfig from popover");
    let _ = pop_view.complete_config_commit(pop_commit, Ok(()));
    assert!(pop_view.local_config.remote.enabled);
    assert_eq!(
        pop_view.local_config.remote.password.len(),
        REMOTE_PASSWORD_GENERATED_LEN
    );
    assert!(validate_password_strength(&pop_view.local_config.remote.password).is_ok());
}

#[test]
fn test_redacted_debug_and_remote_origin_header() {
    let secret = "super-secret-token-value-1234";
    let mut pw_field = TextFieldState::new(secret).with_password(true);
    pw_field.set_preedit("ime-secret-pw");
    let dbg_masked = format!("{pw_field:?}");
    assert!(dbg_masked.contains("[REDACTED]"));
    assert!(!dbg_masked.contains(secret));
    assert!(!dbg_masked.contains("ime-secret-pw"));

    // Even when revealed in UI, Debug must still redact password fields.
    pw_field.toggle_reveal();
    let dbg_revealed = format!("{pw_field:?}");
    assert!(dbg_revealed.contains("[REDACTED]"));
    assert!(!dbg_revealed.contains(secret));

    // Plain (non-password) fields remain inspectable in Debug.
    let plain_field = TextFieldState::new("127.0.0.1");
    assert!(format!("{plain_field:?}").contains("127.0.0.1"));

    // ClientAction::CopyClipboard must redact payload in Debug.
    let copy_act = ClientAction::CopyClipboard(format!(
        "https://demo.trycloudflare.com/#token={secret}"
    ));
    let copy_dbg = format!("{copy_act:?}");
    assert_eq!(copy_dbg, "CopyClipboard(\"[REDACTED]\")");
    assert!(!copy_dbg.contains(secret));

    // remote_ws_origin_header attaches Origin for TLS URLs only.
    let tls_url = normalize_remote_host("https://foo.trycloudflare.com/", false).unwrap();
    assert_eq!(
        dorat_client::transport::remote_ws_origin_header(&tls_url).as_deref(),
        Some("https://foo.trycloudflare.com")
    );
    let plain_url = normalize_remote_host("http://127.0.0.1:7681", false).unwrap();
    assert_eq!(dorat_client::transport::remote_ws_origin_header(&plain_url), None);
}

#[test]
fn test_local_echo_all_seven_scenarios() {
    use dorat_vt::UnderlineStyle;
    use std::time::Instant;

    const GHOSTTY_KEY_UNIDENTIFIED: i32 = 0;
    const GHOSTTY_KEY_A: i32 = 20;
    const GHOSTTY_KEY_BACKSPACE: i32 = 53;
    const GHOSTTY_KEY_ENTER: i32 = 58;

    let make_char_key = |ch: &str, key: i32| KeyInput {
        action: KeyAction::Press,
        key,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: ch.to_string(),
        unshifted_codepoint: ch.chars().next().map(|c| c as u32).unwrap_or(0),
    };
    let make_enter_key = || KeyInput {
        action: KeyAction::Press,
        key: GHOSTTY_KEY_ENTER,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: String::new(),
        unshifted_codepoint: 0,
    };
    let make_bs_key = || KeyInput {
        action: KeyAction::Press,
        key: GHOSTTY_KEY_BACKSPACE,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: String::new(),
        unshifted_codepoint: 0,
    };

    let setup_remote_view = |cols: u16, rows: u16, initial_prompt: &[u8]| {
        let mut view = WindowSessionView::new(
            ClientKind::RemoteDesktop,
            english_config(),
            true,
            Some("https://echo.example.com".to_string()),
        );
        let welcome = WireFrame::server_control(&ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: vt_build_id().to_string(),
            server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
            server_pid: 1001,
            server_instance_id: "inst-echo".to_string(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 1024 * 1024,
            continuation_max_bytes: 65536,
            is_local: false,
            conpty_fallback: false,
            client_id: 1,
            search_url_template: None,
            auto_attached_tab_id: None,
            server_os: None,
            max_attachment_bytes: None,
            theme: None,
        host_config: None,
        })
        .unwrap();
        let _ = view.handle_server_frame(welcome).unwrap();
        let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws-1", Some("Echo"), &["t1"])],
            tabs: vec![make_tab("t1", "ws-1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap();
        let _ = view.handle_server_frame(snap).unwrap();
        let sync = WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols,
            rows,
            data: Bytes::copy_from_slice(initial_prompt),
        };
        let _ = view.handle_server_frame(sync).unwrap();
        view
    };

    let t0 = Instant::now();

    // ── Scenario 1: Confirm-first password safety after Enter ──
    let mut view = setup_remote_view(40, 10, b"$ ");
    assert_eq!(view.active_local_echo_mode(), Some(EchoMode::Probing));

    // First char 'a' probes silently (NOT rendered locally yet).
    let _ = view.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    assert_eq!(view.active_local_echo_mode(), Some(EchoMode::Probing));
    let frame_probing = view.active_render_frame().unwrap().unwrap();
    assert_ne!(frame_probing.rows_data[0].cells[2].grapheme.as_slice(), &['a']);
    assert_eq!(frame_probing.rows_data[0].cells[2].flags.underline, UnderlineStyle::None);

    // Remote echoes 'a' -> transitions Probing -> Active!
    let _ = view
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(40),
        )
        .unwrap();
    assert_eq!(view.active_local_echo_mode(), Some(EchoMode::Active));

    // Pressing Enter ALWAYS resets back to Probing (zero password echo on next prompt!).
    let _ = view.encode_key_at(make_enter_key(), t0 + Duration::from_millis(80)).unwrap();
    assert_eq!(view.active_local_echo_mode(), Some(EchoMode::Probing));
    let _ = view
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 3,
                data: Bytes::from_static(b"\r\nPassword: "),
            },
            t0 + Duration::from_millis(120),
        )
        .unwrap();
    // Typing secret password 's','e','c' where remote does NOT echo -> NEVER appears locally!
    let _ = view.encode_key_at(make_char_key("s", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(140));
    let _ = view.encode_key_at(make_char_key("e", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(160));
    let _ = view.encode_key_at(make_char_key("c", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(180));
    assert_eq!(view.active_local_echo_mode(), Some(EchoMode::Probing));
    let pw_frame = view.active_render_frame().unwrap().unwrap();
    for cell in &pw_frame.rows_data[1].cells[10..] {
        assert_eq!(cell.flags.underline, UnderlineStyle::None);
        assert_ne!(cell.grapheme.as_slice(), &['s']);
        assert_ne!(cell.grapheme.as_slice(), &['e']);
    }

    // ── Scenario 2: ASCII + wide CJK dotted underline in active_render_frame & build_scene_at + reconciliation ──
    let mut view2 = setup_remote_view(40, 10, b"$ ");
    let _ = view2.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = view2
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(20),
        )
        .unwrap();
    assert_eq!(view2.active_local_echo_mode(), Some(EchoMode::Active));

    let scene_before = view2
        .build_scene_at(PlatformChrome::MacOs, 640.0, 400.0, 8.0, 16.0, None, t0 + Duration::from_millis(30))
        .unwrap();
    let bg_quads_before = scene_before.bg_quads.len();

    // Predict narrow 'b' at col 3 and wide CJK '中' at col 4..6!
    let _ = view2.encode_key_at(make_char_key("b", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(40)).unwrap();
    let _ = view2.encode_key_at(make_char_key("中", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(50)).unwrap();

    let pred_frame = view2.active_render_frame().unwrap().unwrap();
    assert_eq!(pred_frame.rows_data[0].cells[3].grapheme.as_slice(), &['b']);
    assert_eq!(pred_frame.rows_data[0].cells[3].flags.underline, UnderlineStyle::Dotted);
    assert_eq!(pred_frame.rows_data[0].cells[4].grapheme.as_slice(), &['中']);
    assert_eq!(pred_frame.rows_data[0].cells[4].cell_span, 2);
    assert_eq!(pred_frame.rows_data[0].cells[4].flags.underline, UnderlineStyle::Dotted);
    assert_eq!(pred_frame.rows_data[0].cells[5].cell_span, 0);
    assert_eq!(pred_frame.cursor.col, 6);

    let scene_pred = view2
        .build_scene_at(PlatformChrome::MacOs, 640.0, 400.0, 8.0, 16.0, None, t0 + Duration::from_millis(55))
        .unwrap();
    let scene_text: String = scene_pred
        .glyphs
        .iter()
        .flat_map(|g| g.grapheme.iter().copied())
        .collect();
    assert!(scene_text.contains('b') && scene_text.contains('中'));
    assert!(
        scene_pred.bg_quads.len() > bg_quads_before,
        "predicted cells must emit dotted underline quads in build_scene_at"
    );

    // Authoritative PtyOutput arrives -> reconciles predictions & strips dotted underline!
    let _ = view2
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 3,
                data: Bytes::from("b中"),
            },
            t0 + Duration::from_millis(100),
        )
        .unwrap();
    assert_eq!(view2.active_local_echo_mode(), Some(EchoMode::Active));
    let confirmed_frame = view2.active_render_frame().unwrap().unwrap();
    assert_eq!(confirmed_frame.rows_data[0].cells[3].grapheme.as_slice(), &['b']);
    assert_eq!(confirmed_frame.rows_data[0].cells[3].flags.underline, UnderlineStyle::None);
    assert_eq!(confirmed_frame.rows_data[0].cells[4].grapheme.as_slice(), &['中']);
    assert_eq!(confirmed_frame.rows_data[0].cells[4].flags.underline, UnderlineStyle::None);

    // ── Scenario 3: Wide CJK right-margin guard (col + span >= cols) ──
    let mut view3 = setup_remote_view(10, 5, b"1234567");
    let _ = view3.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = view3
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(10),
        )
        .unwrap();
    // Cursor is now at col 8 on a 10-col grid: CJK span=2 => 8 + 2 = 10 >= 10 -> MUST NOT predict!
    assert_eq!(view3.active_local_echo_mode(), Some(EchoMode::Active));
    let _ = view3.encode_key_at(make_char_key("中", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(20)).unwrap();
    assert_eq!(view3.active_local_echo_mode(), Some(EchoMode::Probing));
    let guard_frame = view3.active_render_frame().unwrap().unwrap();
    assert_ne!(guard_frame.rows_data[0].cells[8].grapheme.as_slice(), &['中']);

    // ── Scenario 4: Backspace pops only predicted cells; Enter resets to Probing ──
    let _ = view2.encode_key_at(make_char_key("x", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(120)).unwrap();
    let _ = view2.encode_key_at(make_char_key("y", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(130)).unwrap();
    let _ = view2.encode_key_at(make_bs_key(), t0 + Duration::from_millis(140)).unwrap();
    let bs_frame = view2.active_render_frame().unwrap().unwrap();
    assert_eq!(bs_frame.rows_data[0].cells[6].grapheme.as_slice(), &['x']);
    assert_eq!(bs_frame.rows_data[0].cells[6].flags.underline, UnderlineStyle::Dotted);
    assert_ne!(bs_frame.rows_data[0].cells[7].grapheme.as_slice(), &['y']);
    // Popping remaining 'x' and one extra Backspace must NOT erase server-owned '中' at col 4!
    let _ = view2.encode_key_at(make_bs_key(), t0 + Duration::from_millis(150)).unwrap();
    let _ = view2.encode_key_at(make_bs_key(), t0 + Duration::from_millis(160)).unwrap();
    let bs_frame2 = view2.active_render_frame().unwrap().unwrap();
    assert_eq!(bs_frame2.rows_data[0].cells[4].grapheme.as_slice(), &['中']);

    // ── Scenario 5: 2-mispredict backoff -> Suppressed (2s) + 1500ms stale prediction expiry ──
    let mut view5 = setup_remote_view(40, 10, b"$ ");
    // Confirm Active
    let _ = view5.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = view5
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(10),
        )
        .unwrap();
    // Mispredict #1: predict 'x', remote echoes 'Z' instead!
    let _ = view5.encode_key_at(make_char_key("x", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(20)).unwrap();
    let _ = view5
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 3,
                data: Bytes::from_static(b"Z"),
            },
            t0 + Duration::from_millis(30),
        )
        .unwrap();
    assert_eq!(view5.active_local_echo_mode(), Some(EchoMode::Probing));
    // Re-probe & confirm 'b' -> Active (streak preserved until an Active prediction confirms)
    let _ = view5.encode_key_at(make_char_key("b", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(40)).unwrap();
    let _ = view5
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 4,
                data: Bytes::from_static(b"b"),
            },
            t0 + Duration::from_millis(50),
        )
        .unwrap();
    assert_eq!(view5.active_local_echo_mode(), Some(EchoMode::Active));
    // Mispredict #2 via 1500ms stale prediction expiry!
    let t_pred = t0 + Duration::from_millis(60);
    let _ = view5.encode_key_at(make_char_key("q", GHOSTTY_KEY_UNIDENTIFIED), t_pred).unwrap();
    assert!(view5.local_echo_expiry_deadline().is_some());
    assert!(!view5.expire_local_echo_if_due(t_pred + Duration::from_millis(500)));
    assert!(view5.expire_local_echo_if_due(t_pred + STALE_PREDICTION_TIMEOUT));
    assert!(matches!(
        view5.active_local_echo_mode(),
        Some(EchoMode::Suppressed { .. })
    ));
    // During 2s cooldown, typing does not enter Probing or render predictions.
    let _ = view5.encode_key_at(make_char_key("k", GHOSTTY_KEY_UNIDENTIFIED), t_pred + STALE_PREDICTION_TIMEOUT + Duration::from_millis(500));
    assert!(matches!(
        view5.active_local_echo_mode(),
        Some(EchoMode::Suppressed { .. })
    ));
    // After 2s cooldown expires, typing resumes Probing cleanly.
    let t_after = t_pred + STALE_PREDICTION_TIMEOUT + SUPPRESS_COOLDOWN + Duration::from_millis(10);
    let _ = view5.encode_key_at(make_char_key("k", GHOSTTY_KEY_UNIDENTIFIED), t_after);
    assert_eq!(view5.active_local_echo_mode(), Some(EchoMode::Probing));
    let _ = ACTIVE_IDLE_TTL;

    // ── Scenario 6: Restoring (SnapshotPhase::Ready + HistoryRecord) anchor stability ──
    let (_srv, snap_data) = make_server_snapshot_terminal("restore-echo");
    let mut view6 = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        english_config(),
        true,
        Some("https://restore.example.com".to_string()),
    );
    let _ = view6
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                server_pid: 2002,
                server_instance_id: "inst-rest".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: false,
                conpty_fallback: false,
                client_id: 2,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view6
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-1", Some("R"), &["t1"])],
                tabs: vec![make_tab("t1", "ws-1", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view6
        .handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 10,
            snapshot_seq: 1,
            phase: SnapshotPhase::Ready,
            data: Bytes::copy_from_slice(snap_data.ready_bytes()),
        })
        .unwrap();
    // Finish make_server_snapshot_terminal's intentional mid-CSI sequence (`\x1b[38;2;40;50`)
    // before probing echo while still in Restoring mode (before HistoryRecord chunks arrive).
    let _ = view6
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"m"),
            },
            t0,
        )
        .unwrap();
    // Confirm Active while still in Restoring mode (before HistoryRecord chunks arrive!)
    let _ = view6.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = view6
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 3,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(10),
        )
        .unwrap();
    assert_eq!(view6.active_local_echo_mode(), Some(EchoMode::Active));
    let _ = view6.encode_key_at(make_char_key("z", GHOSTTY_KEY_UNIDENTIFIED), t0 + Duration::from_millis(20)).unwrap();
    // Deliver a HistoryRecord chunk while prediction 'z' is pending -> must preserve Active & prediction!
    if let Some(hist_chunk) = snap_data.history_chunk(0) {
        let _ = view6
            .handle_server_frame_at(
                WireFrame::SnapshotChunk {
                    tab_id: "t1".to_string(),
                    sync_id: 10,
                    snapshot_seq: 1,
                    phase: SnapshotPhase::HistoryRecord,
                    data: Bytes::copy_from_slice(hist_chunk),
                },
                t0 + Duration::from_millis(25),
            )
            .unwrap();
    }
    assert_eq!(view6.active_local_echo_mode(), Some(EchoMode::Active));
    let restoring_frame = view6.active_render_frame().unwrap().unwrap();
    let has_dotted_z = restoring_frame.rows_data.iter().any(|r| {
        r.cells
            .iter()
            .any(|c| c.grapheme.as_slice() == ['z'] && c.flags.underline == UnderlineStyle::Dotted)
    });
    assert!(has_dotted_z, "prediction must remain anchored across HistoryRecord in Restoring");

    // ── Scenario 7: Disabled on local IPC, alt-screen, IME, and Settings -> Remote toggle ──
    let mut local_view = WindowSessionView::new(ClientKind::LocalDesktop, english_config(), true, None);
    let _ = local_view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-l", Some("L"), &["t1"])],
                tabs: vec![make_tab("t1", "ws-l", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-l".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = local_view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 40,
            rows: 10,
            data: Bytes::from_static(b"$ "),
        })
        .unwrap();
    let _ = local_view.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = local_view
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(10),
        )
        .unwrap();
    assert_eq!(local_view.active_local_echo_mode(), Some(EchoMode::Probing));

    // Alt-screen disables local echo on remote tab.
    let _ = view2
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 4,
                data: Bytes::from_static(b"\x1b[?1049h"),
            },
            t0 + Duration::from_millis(200),
        )
        .unwrap();
    assert_eq!(view2.active_local_echo_mode(), Some(EchoMode::Probing));

    // IME preedit disables local echo and clears active predictions.
    let mut view_ime = setup_remote_view(40, 10, b"$ ");
    let _ = view_ime.encode_key_at(make_char_key("a", GHOSTTY_KEY_A), t0).unwrap();
    let _ = view_ime
        .handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"a"),
            },
            t0 + Duration::from_millis(10),
        )
        .unwrap();
    assert_eq!(view_ime.active_local_echo_mode(), Some(EchoMode::Active));
    view_ime.set_terminal_ime_active(true);
    assert_eq!(view_ime.active_local_echo_mode(), Some(EchoMode::Probing));
    // Composing key must not probe or predict.
    view_ime.set_terminal_ime_active(false);
    let mut comp_key = make_char_key("n", GHOSTTY_KEY_UNIDENTIFIED);
    comp_key.composing = true;
    let _ = view_ime.encode_key_at(comp_key, t0 + Duration::from_millis(20));
    assert_eq!(view_ime.active_local_echo_mode(), Some(EchoMode::Probing));

    // Settings -> Remote renders ToggleRemoteLocalEcho button in BOTH local and remote modes.
    let _ = view_ime.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    let remote_settings_scene = view_ime
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let remote_modal = remote_settings_scene.chrome.modal.as_ref().unwrap();
    assert!(
        remote_modal
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::ToggleRemoteLocalEcho && b.active)
    );
    let mut disabled_cfg = english_config();
    disabled_cfg.remote.local_echo = false;
    view_ime.update_local_config(disabled_cfg);
    assert!(!view_ime.local_config.remote.local_echo);
}

#[test]
fn test_zero_rtt_auto_attach_match_and_mismatch_and_hello_flags() {
    // 1. Before set_viewport_metrics: Hello omits initial_attach_size; remote sets supports_compression = true.
    let mut view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        english_config(),
        true,
        Some("https://zero-rtt.example.com".to_string()),
    );
    assert!(
        (view
            .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .unwrap()
            .static_progress_bars[0]
            .progress
            - 0.20)
            .abs()
            < 0.01
    );
    view.set_remote_connect_stage(RemoteConnectStage::Authenticating);
    assert!(
        (view
            .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .unwrap()
            .static_progress_bars[0]
            .progress
            - 0.55)
            .abs()
            < 0.01
    );
    view.set_remote_connect_stage(RemoteConnectStage::Syncing);
    assert!(
        (view
            .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .unwrap()
            .static_progress_bars[0]
            .progress
            - 0.85)
            .abs()
            < 0.01
    );
    let hello_before = view.hello_frame().parse_client_control().unwrap().unwrap();
    assert!(matches!(
        hello_before,
        ClientControl::Hello {
            supports_compression: true,
            initial_attach_size: None,
            ..
        }
    ));

    // 2. After set_viewport_metrics: Hello includes initial_attach_size.
    view.set_viewport_metrics((960.0, 640.0), (8.0, 16.0));
    let hello_after = view.hello_frame().parse_client_control().unwrap().unwrap();
    assert!(matches!(
        hello_after,
        ClientControl::Hello {
            supports_compression: true,
            initial_attach_size: Some(TabGridSize { cols: 120, rows: 40, .. }),
            ..
        }
    ));

    // 3. Matching auto_attached_tab_id: skips redundant AttachTab while STILL emitting SetFocus!
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                server_pid: 3001,
                server_instance_id: "inst-0rtt".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: false,
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: Some("t1".to_string()),
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap(),
        )
        .unwrap();
    let eff_match = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-1", Some("Main"), &["t1", "t2"])],
                tabs: vec![make_tab("t1", "ws-1", "One"), make_tab("t2", "ws-1", "Two")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    assert!(
        !eff_match.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::AttachTab { .. })
        )),
        "matching auto_attached_tab_id must skip redundant AttachTab"
    );
    assert!(
        eff_match.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::SetFocus { tab_id: Some(ref id), focused: true }) if id == "t1"
        )),
        "matching auto_attached_tab_id must preserve SetFocus"
    );
    // RemoteConnecting modal was auto-dismissed on first StateSnapshot!
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_none()
    );

    // 4. Mismatched auto_attached_tab_id: emits DetachTab for wrong tab AND AttachTab for viewed tab!
    let mut view_mis = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        english_config(),
        true,
        Some("https://zero-rtt.example.com".to_string()),
    );
    let _ = view_mis
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                server_pid: 3002,
                server_instance_id: "inst-0rtt-mis".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: false,
                conpty_fallback: false,
                client_id: 2,
                search_url_template: None,
                auto_attached_tab_id: Some("t-wrong".to_string()),
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap(),
        )
        .unwrap();
    let eff_mis = view_mis
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-1", Some("Main"), &["t1"])],
                tabs: vec![make_tab("t1", "ws-1", "One")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    assert!(eff_mis.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::DetachTab { ref tab_id }) if tab_id == "t-wrong"
    )));
    assert!(eff_mis.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab { ref tab_id, .. }) if tab_id == "t1"
    )));
}

#[test]
fn test_text_field_mask_after_marker_utf8_cursor_toggle_and_redacted_debug() {
    let secret_suffix = "秘🔒a"; // 3 chars, 8 UTF-8 bytes!
    let full_url = format!("https://demo.trycloudflare.com/#token={secret_suffix}");
    let mut field = TextFieldState::new(&full_url).with_mask_after_marker("#token=");
    assert!(!field.password);

    // Masked display keeps prefix visible and replaces suffix by EXACTLY char count (3 bullets, NOT 8!).
    let expected_masked = "https://demo.trycloudflare.com/#token=\u{2022}\u{2022}\u{2022}";
    assert_eq!(field.display_text(), expected_masked);
    assert_eq!(field.display_text().chars().count(), full_url.chars().count());
    assert_eq!(field.cursor, full_url.chars().count());

    // Carbon Fix #6: Debug redacts mask_after_marker fields BOTH masked AND revealed!
    let dbg_masked = format!("{field:?}");
    assert!(dbg_masked.contains("[REDACTED]"));
    assert!(!dbg_masked.contains(secret_suffix));

    // Carbon Fix #6: toggle_reveal works when mask_after_marker.is_some() even with password == false!
    field.toggle_reveal();
    assert!(field.reveal_password);
    assert_eq!(field.display_text(), full_url);
    let dbg_revealed = format!("{field:?}");
    assert!(dbg_revealed.contains("[REDACTED]"));
    assert!(!dbg_revealed.contains(secret_suffix));

    field.toggle_reveal();
    assert!(!field.reveal_password);
    assert_eq!(field.display_text(), expected_masked);
}

#[test]
fn test_outbound_pty_input_coalescing_and_compressed_batch_recv() {
    use dorat_client::ClientTransport;
    use dorat_core::protocol::encode_wire_packet;
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::protocol::Message;

    // 1. Outbound PtyInput coalescing preserves FIFO around controls and merges up to 16 KiB per tab.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"hel"),
    })
    .unwrap();
    tx.send(WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"lo"),
    })
    .unwrap();
    tx.send(WireFrame::PtyInput {
        tab_id: "t2".to_string(),
        data: Bytes::from_static(b"X"),
    })
    .unwrap();
    tx.send(WireFrame::client_control(&ClientControl::Ping { nonce: 7 }).unwrap())
        .unwrap();
    tx.send(WireFrame::PtyInput {
        tab_id: "t2".to_string(),
        data: Bytes::from_static(b"Y"),
    })
    .unwrap();
    let first = rx.try_recv().unwrap();
    let coalesced = coalesce_outbound_frames(first, &mut rx);
    assert_eq!(coalesced.len(), 4);
    assert_eq!(
        coalesced[0],
        WireFrame::PtyInput {
            tab_id: "t1".to_string(),
            data: Bytes::from_static(b"hello"),
        }
    );
    assert_eq!(
        coalesced[1],
        WireFrame::PtyInput {
            tab_id: "t2".to_string(),
            data: Bytes::from_static(b"X"),
        }
    );
    assert!(matches!(
        coalesced[2].parse_client_control().unwrap(),
        Some(ClientControl::Ping { nonce: 7 })
    ));
    assert_eq!(
        coalesced[3],
        WireFrame::PtyInput {
            tab_id: "t2".to_string(),
            data: Bytes::from_static(b"Y"),
        }
    );

    // 2. Real WS compressed multi-frame batch decoded cleanly by TransportReceiver::recv_batch!
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let big = "dorat-compressed-line-payload-".repeat(40);
            let f1 = WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 1,
                data: Bytes::from(big.clone()),
            };
            let f2 = WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: 2,
                data: Bytes::from_static(b"END"),
            };
            let pkt = encode_wire_packet(&[f1, f2], true).unwrap();
            assert_eq!(pkt[0], 0x80, "expected compressed wire packet header 0x80");
            ws.send(Message::Binary(pkt)).await.unwrap();
            let _ = ws.send(Message::Close(None)).await;
        });

        let url = normalize_remote_host(&format!("127.0.0.1:{}", addr.port()), false).unwrap();
        let ep = Endpoint::Remote {
            url,
            password: "batch-test-password-1234".to_string(),
        };
        let transport = ClientTransport::connect(&ep).await.expect("connect ws");
        let (_tx, mut rx) = transport.split();
        let batch = rx.recv_batch().await.expect("recv compressed batch");
        assert_eq!(batch.len(), 2);
        assert!(matches!(&batch[0], WireFrame::PtyOutput { seq: 1, .. }));
        assert!(matches!(&batch[1], WireFrame::PtyOutput { seq: 2, data, .. } if data.as_ref() == b"END"));
        server_task.await.unwrap();
    });
}

#[test]
fn test_remote_connecting_fast_fail_401_and_cancel_dialing() {
    use tokio::io::AsyncWriteExt;

    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-remote-401-cancel-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("config.toml");
    std::fs::write(&cfg_path, "language = \"en\"\n").unwrap();

    let secret_pw = "ultra-secret-wrong-password-9999";

    // 1. Mock TCP server immediately answering HTTP 401 Unauthorized on WebSocket upgrade.
    let srv_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener_401 = srv_rt
        .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap() });
    let addr_401 = listener_401.local_addr().unwrap();
    let srv_401 = std::thread::spawn(move || {
        srv_rt.block_on(async move {
            if let Ok((mut sock, _)) = listener_401.accept().await {
                let mut buf = [0u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
    });

    let url_401 = normalize_remote_host(&format!("127.0.0.1:{}", addr_401.port()), false).unwrap();
    let rt_401 = ClientRuntime::spawn_with_state_dir(
        Endpoint::Remote {
            url: url_401,
            password: secret_pw.to_string(),
        },
        ClientKind::RemoteDesktop,
        cfg_path.clone(),
        tmp_dir.clone(),
        english_config(),
        Arc::new(|| {}),
    )
    .expect("spawn remote runtime");

    // Wait for fast-fail RemoteConnectFailed modal (< 3s).
    let mut failed_modal = None;
    for _ in 0..150 {
        if let Some(prep) = rt_401.prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            680.0,
            2.0,
            8.0,
            16.0,
            None,
            0,
            None,
            true,
        ) && let Some(modal) = prep.scene.chrome.modal
            && modal.title == t(Language::En, StrKey::RemoteConnectFailedTitle)
        {
            failed_modal = Some(modal);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let modal = failed_modal.expect("HTTP 401 must fast-fail into RemoteConnectFailed modal");
    // 401 is NEVER retryable: no [Retry] button, yes [Switch to Local] + [Quit], and secret NEVER leaked!
    assert!(
        !modal
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::RetryRemoteConnect),
        "HTTP 401 must NOT display [Retry]"
    );
    assert!(modal
        .static_buttons
        .iter()
        .any(|b| b.target == ModalAction::SwitchToLocal));
    assert!(modal
        .static_buttons
        .iter()
        .any(|b| b.target == ModalAction::QuitFromRemoteModal));
    for lbl in &modal.static_labels {
        assert!(!lbl.text.contains(secret_pw), "secret password must never leak into modal");
    }
    rt_401.close();
    let _ = srv_401.join();

    // 2. Cancel during hung dialing: clicking [Switch to Local] transitions immediately to StartingLocal,
    //    emits SwitchToLocalMode, and set_remote_connect_error surfaces local startup failure!
    let hung_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let hung_listener = hung_rt
        .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap() });
    let hung_addr = hung_listener.local_addr().unwrap();
    let (drop_tx, mut drop_rx) = tokio::sync::oneshot::channel::<()>();
    let hung_srv = std::thread::spawn(move || {
        hung_rt.block_on(async move {
            tokio::select! {
                _accepted = hung_listener.accept() => {
                    let _ = drop_rx.await;
                }
                _ = &mut drop_rx => {}
            }
        });
    });

    let url_hung = normalize_remote_host(&format!("127.0.0.1:{}", hung_addr.port()), false).unwrap();
    let rt_hung = ClientRuntime::spawn_with_state_dir(
        Endpoint::Remote {
            url: url_hung,
            password: "hung-password-123456".to_string(),
        },
        ClientKind::RemoteDesktop,
        cfg_path,
        tmp_dir.clone(),
        english_config(),
        Arc::new(|| {}),
    )
    .expect("spawn hung runtime");
    let _ = rt_hung.poll_actions();

    click_rt_modal_action(&rt_hung, 1024.0, 680.0, ModalAction::SwitchToLocal);
    let actions = rt_hung.poll_actions();
    assert!(
        actions.contains(&ClientAction::SwitchToLocalMode),
        "SwitchToLocal click during dialing must emit ClientAction::SwitchToLocalMode"
    );
    let prep_starting = rt_hung
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    let starting_modal = prep_starting.scene.chrome.modal.expect("StartingLocal modal");
    assert!(starting_modal
        .static_labels
        .iter()
        .any(|l| l.text.contains("Starting local dorat server")));

    // If local server startup fails, set_remote_connect_error surfaces error modal cleanly.
    rt_hung.set_remote_connect_error(
        "Failed to start local dorat server: spawn failed".to_string(),
        String::new(),
        false,
    );
    let prep_err = rt_hung
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    let err_modal = prep_err.scene.chrome.modal.expect("local start failure modal");
    assert_eq!(err_modal.title, t(Language::En, StrKey::RemoteConnectFailedTitle));

    let _ = drop_tx.send(());
    rt_hung.close();
    let _ = hung_srv.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_remote_server_stopped_host_disabled_and_ws_1008_revocation_recovery() {
    use dorat_core::protocol::encode_frame;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::Message;
    use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, coding::CloseCode};

    // 1. Synchronous ServerShuttingDown (host_stopped & remote_disabled) wipes tabs/workspaces/replicas,
    //    reverts active_workspace_icon_index to None, emits ParkRemoteTransport, and opens RemoteServerStopped.
    for (wire_reason, expected_reason, expected_title_key) in [
        (
            "host_stopped",
            RemoteStopReason::HostStopped,
            StrKey::RemoteStoppedHostTitle,
        ),
        (
            "remote_disabled",
            RemoteStopReason::RemoteDisabled,
            StrKey::RemoteStoppedDisabledTitle,
        ),
    ] {
        let mut view = WindowSessionView::new(
            ClientKind::RemoteDesktop,
            english_config(),
            true,
            Some("https://host.example.com".to_string()),
        );
        let _ = view
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::StateSnapshot {
                    workspaces: vec![make_workspace("ws-1", Some("Remote"), &["t1"])],
                    tabs: vec![make_tab("t1", "ws-1", "Shell")],
                    tab_sizes: BTreeMap::new(),
                    active_workspace_id: Some("ws-1".to_string()),
                    closed_tab_count: 0,
                })
                .unwrap(),
            )
            .unwrap();
        assert!(view.active_workspace_icon_index().is_some());

        let eff = view
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::ServerShuttingDown {
                    reason: wire_reason.to_string(),
                })
                .unwrap(),
            )
            .unwrap();
        assert!(view.workspaces.is_empty());
        assert!(view.tabs.is_empty());
        assert_eq!(view.live_replica_count(), 0);
        assert_eq!(view.active_workspace_icon_index(), None);
        assert!(eff.actions.contains(&ClientAction::ParkRemoteTransport));
        let scene = view
            .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap();
        let modal = scene.chrome.modal.expect("RemoteServerStopped modal");
        assert_eq!(modal.title, t(Language::En, expected_title_key));
        let _ = expected_reason;
        assert!(modal
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::SwitchToLocal));
        assert!(modal
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::OpenRemoteLoginFromStopped));
    }

    // 2. Real WS mid-session Close 1008 (Policy Violation) triggers CredentialsRevoked, wipes tabs,
    //    and [Login to Remote] -> [Cancel] returns cleanly back to RemoteServerStopped!
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-ws-1008-revoked-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("config.toml");
    std::fs::write(&cfg_path, "language = \"en\"\n").unwrap();

    let srv_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener = srv_rt
        .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap() });
    let addr = listener.local_addr().unwrap();
    let srv_thread = std::thread::spawn(move || {
        srv_rt.block_on(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _hello = ws.next().await;
            let welcome = WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                server_pid: 4001,
                server_instance_id: "inst-1008".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: false,
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
        host_config: None,
            })
            .unwrap();
            let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-r", Some("Prod"), &["t1"])],
                tabs: vec![make_tab("t1", "ws-r", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-r".to_string()),
                closed_tab_count: 0,
            })
            .unwrap();
            ws.send(Message::Binary(encode_frame(&welcome))).await.unwrap();
            ws.send(Message::Binary(encode_frame(&snap))).await.unwrap();
            // Wait for the client's post-snapshot frame (e.g. AttachTab) so we deterministically
            // know initial sync completed AND drain unread client bytes from the TCP recv buffer
            // before closing (on Windows Winsock, closing with unread recv data sends TCP RST and
            // can discard the in-flight Close(1008) frame).
            let _ = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
            ws.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "password changed".into(),
            })))
            .await
            .unwrap();
            // Complete the RFC 6455 closing handshake before dropping the TCP stream so Winsock
            // delivers Close(1008) cleanly instead of resetting the peer socket.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(item) = ws.next().await {
                    if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                        break;
                    }
                }
            })
            .await;
        });
    });

    let url = normalize_remote_host(&format!("127.0.0.1:{}", addr.port()), false).unwrap();
    let rt = ClientRuntime::spawn_with_state_dir(
        Endpoint::Remote {
            url,
            password: "revoked-password-1234".to_string(),
        },
        ClientKind::RemoteDesktop,
        cfg_path,
        tmp_dir.clone(),
        english_config(),
        Arc::new(|| {}),
    )
    .expect("spawn runtime");

    let mut stopped_modal = None;
    for _ in 0..150 {
        if let Some(prep) = rt.prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            680.0,
            2.0,
            8.0,
            16.0,
            None,
            0,
            None,
            true,
        ) && let Some(modal) = prep.scene.chrome.modal
            && modal.title == t(Language::En, StrKey::RemoteStoppedRevokedTitle)
        {
            stopped_modal = Some(modal);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _modal = stopped_modal.expect("WS Close 1008 must open CredentialsRevoked modal");
    assert_eq!(rt.active_workspace_icon_index(), None);

    // Click [Login to Remote] -> opens RemoteLogin; click [Cancel] -> returns to RemoteServerStopped!
    click_rt_modal_action(&rt, 1024.0, 680.0, ModalAction::OpenRemoteLoginFromStopped);
    let prep_login = rt
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert_eq!(
        prep_login.scene.chrome.modal.as_ref().unwrap().title,
        t(Language::En, StrKey::RemoteLoginTitle)
    );
    let _ = RemoteLoginReturn::RemoteServerStopped;
    click_rt_modal_action(&rt, 1024.0, 680.0, ModalAction::CancelRemoteLogin);
    let prep_back = rt
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert_eq!(
        prep_back.scene.chrome.modal.as_ref().unwrap().title,
        t(Language::En, StrKey::RemoteStoppedRevokedTitle)
    );

    rt.close();
    let _ = srv_thread.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_carbon_review_edit_url_cancel_open_settings_guard_and_local_host_label() {

    // 1. Carbon Important #1: RemoteConnectFailed -> [Edit URL] -> [Cancel] must restore
    //    RemoteConnectFailed (never drop into Settings or blank parked remote window).
    let mut view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        english_config(),
        true,
        Some("https://bad-host.example.com".to_string()),
    );
    // Carbon Important #2: open_settings() must NOT overwrite RemoteConnecting.
    let modal_is_connecting = |v: &mut WindowSessionView| {
        v.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| !m.static_progress_bars.is_empty())
    };
    let modal_has_edit_url = |v: &mut WindowSessionView| {
        v.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| {
                m.static_buttons
                    .iter()
                    .any(|b| b.target == ModalAction::EditRemoteLoginUrl)
            })
    };
    assert!(modal_is_connecting(&mut view));
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(modal_is_connecting(&mut view));

    // Transition into RemoteConnectFailed (as after in-app login failure with can_edit_url = true).
    let _ = view.set_pending_remote_login(
        "https://bad-host.example.com/#token=bad".to_string(),
        true,
        RemoteLoginReturn::SettingsRemote,
        "https://bad-host.example.com".to_string(),
    );
    view.set_remote_connect_failed(
        "Authentication failed".to_string(),
        "Unauthorized".to_string(),
        false,
    );
    assert!(modal_has_edit_url(&mut view));

    // Carbon Important #2: open_settings() must NOT overwrite RemoteConnectFailed.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(modal_has_edit_url(&mut view));

    // Open RemoteLogin via Edit URL with RemoteLoginReturn::ConnectFailed.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::EditRemoteLoginUrl));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| m.title == t(Language::En, StrKey::RemoteLoginTitle))
    );
    // Carbon Important #2: open_settings() must NOT overwrite RemoteLogin.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| m.title == t(Language::En, StrKey::RemoteLoginTitle))
    );

    // Cancelling RemoteLogin returns directly to RemoteConnectFailed.
    let _ = view.restore_remote_connect_failed();
    let failed_modal = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(
        failed_modal
            .static_labels
            .iter()
            .any(|l| l.text.contains("https://bad-host.example.com"))
    );
    assert!(
        failed_modal
            .static_labels
            .iter()
            .any(|l| l.text.contains("Authentication failed"))
    );

    // 2. Carbon Minor #2: [Switch to Local] failure shows Local Server, not stale remote host.
    let _ = view.begin_switch_to_local();
    view.set_explicit_connect_failed(
        "Failed to start local server".to_string(),
        String::new(),
        false,
    );
    let local_failed = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(
        local_failed
            .static_labels
            .iter()
            .any(|l| l.text.contains(t(Language::En, StrKey::CommonLocalServer)))
    );
}

fn make_synth_cell(
    grapheme: &[char],
    cell_span: u8,
    fg: dorat_vt::Rgb,
    bg: Option<dorat_vt::Rgb>,
    flags: dorat_vt::CellFlags,
) -> dorat_vt::RenderCell {
    dorat_vt::RenderCell {
        grapheme: smallvec::SmallVec::from_slice(grapheme),
        cell_span,
        fg,
        bg,
        underline_color: None,
        flags,
    }
}

fn make_synth_frame(
    cols: u16,
    rows_data: Vec<dorat_vt::RenderRow>,
    cursor: dorat_vt::CursorRenderState,
    default_fg: dorat_vt::Rgb,
    default_bg: dorat_vt::Rgb,
) -> dorat_vt::RenderFrame {
    let rows = rows_data.len().max(1) as u16;
    dorat_vt::RenderFrame {
        cols,
        rows,
        dirty: dorat_vt::RenderDirty::Full,
        cursor,
        default_fg,
        default_bg,
        cursor_color: None,
        rows_data,
        overscan_above: None,
        overscan_below: None,
    }
}

fn hidden_cursor() -> dorat_vt::CursorRenderState {
    dorat_vt::CursorRenderState {
        visible: false,
        viewport_visible: false,
        col: 0,
        row: 0,
        wide_tail: false,
        style: dorat_vt::CursorStyle::Block,
        blinking: false,
        password_input: false,
    }
}

#[test]
fn test_fractional_dpi_adjacent_bg_edges_match() {
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let default_fg = dorat_vt::Rgb::new(220, 220, 220);
    let default_bg = dorat_vt::Rgb::new(24, 24, 32);
    let cursor_rgb = dorat_vt::Rgb::new(12, 234, 56);

    for (backing_scale, vp_x, vp_y, cell_w, cell_h) in [
        (1.25_f32, 31.0 / 1.25, 42.0_f32, 13.0 / 1.25, 23.0 / 1.25),
        (1.5_f32, 4.0_f32, 42.0_f32, 13.0 / 1.5, 25.0 / 1.5),
    ] {
        let cells = vec![
            make_synth_cell(
                &['a'],
                1,
                default_fg,
                Some(dorat_vt::Rgb::new(40, 50, 60)),
                dorat_vt::CellFlags::default(),
            ),
            make_synth_cell(
                &['b'],
                1,
                default_fg,
                Some(dorat_vt::Rgb::new(60, 70, 80)),
                dorat_vt::CellFlags::default(),
            ),
            make_synth_cell(
                &['c'],
                1,
                default_fg,
                Some(dorat_vt::Rgb::new(80, 90, 100)),
                dorat_vt::CellFlags::default(),
            ),
            make_synth_cell(
                &['d'],
                1,
                default_fg,
                Some(dorat_vt::Rgb::new(100, 110, 120)),
                dorat_vt::CellFlags::default(),
            ),
            make_synth_cell(&[' '], 1, default_fg, None, dorat_vt::CellFlags::default()),
            make_synth_cell(&[' '], 1, default_fg, None, dorat_vt::CellFlags::default()),
        ];
        let mut frame = make_synth_frame(
            6,
            vec![dorat_vt::RenderRow {
                y: 0,
                dirty: true,
                cells,
            }],
            dorat_vt::CursorRenderState {
                visible: true,
                viewport_visible: true,
                col: 2,
                row: 0,
                wide_tail: false,
                style: dorat_vt::CursorStyle::Underline,
                blinking: false,
                password_input: false,
            },
            default_fg,
            default_bg,
        );
        frame.cursor_color = Some(cursor_rgb);

        let mut chrome = ChromeLayout::initial(
            PlatformChrome::Windows,
            1024.0,
            720.0,
            Config::default().ui_font_size,
        );
        chrome.terminal_viewport = RectF::new(vp_x, vp_y, 800.0, 600.0);
        chrome.hovered_url_spans = vec![CellSpan {
            row: 0,
            col_start: 1,
            col_end: 4,
        }];

        let scene = build_scene_with_opts(
            Some(&frame),
            chrome,
            &theme,
            &palette,
            cell_w,
            cell_h,
            1.0,
            true,
            Some("ab"),
            0,
            SceneRenderOpts {
                backing_scale,
                minimum_contrast: 1.0,
                ..SceneRenderOpts::default()
            },
        );
        let grid = scene.terminal_snapped_grid;
        assert_eq!(grid.scale, backing_scale);
        if (backing_scale - 1.25).abs() < 1e-6 {
            assert_eq!(grid.origin_x_px, 31.0);
            assert_eq!(grid.cell_w_px, 13.0);
        }

        // Adjacent cell bg quads must share exact integer physical-pixel edges (hover pill is
        // emitted as a translucent accent quad after the 4 opaque cell backgrounds).
        let cell_bg_quads: Vec<_> = scene
            .bg_quads
            .iter()
            .filter(|q| q.color[3] >= 0.99)
            .collect();
        assert_eq!(cell_bg_quads.len(), 4);
        for pair in cell_bg_quads.windows(2) {
            assert_eq!(
                ((pair[0].x + pair[0].w) * backing_scale).round(),
                (pair[1].x * backing_scale).round(),
                "adjacent bg quads drifted at backing_scale={backing_scale}"
            );
        }
        let hover_pill = scene
            .bg_quads
            .iter()
            .find(|q| q.color[3] < 0.99)
            .expect("translucent hover highlight bg pill");
        assert_eq!(
            (hover_pill.x * backing_scale).round(),
            grid.origin_x_px + grid.cell_w_px
        );
        assert_eq!(
            ((hover_pill.x + hover_pill.w) * backing_scale).round(),
            grid.origin_x_px + 4.0 * grid.cell_w_px
        );

        // URL hover underline shares snapped origin and cell width in `terminal_overlay_quads`.
        let ul_color = palette.accent.to_f32_rgba(0.95);
        let ul_quad = scene
            .terminal_overlay_quads
            .iter()
            .find(|q| q.color == ul_color && q.y >= vp_y - 1.0)
            .expect("URL hover underline quad");
        assert_eq!(
            (ul_quad.x * backing_scale).round(),
            grid.origin_x_px + grid.cell_w_px
        );
        assert_eq!(
            ((ul_quad.x + ul_quad.w) * backing_scale).round(),
            grid.origin_x_px + 4.0 * grid.cell_w_px
        );

        // Non-block cursor shares snapped origin and cell width in `terminal_overlay_quads`.
        let cur_color = Rgb::new(cursor_rgb.r, cursor_rgb.g, cursor_rgb.b).to_f32_rgba(1.0);
        let cur_quad = scene
            .terminal_overlay_quads
            .iter()
            .find(|q| q.color == cur_color)
            .expect("underline cursor overlay quad");
        assert_eq!(
            (cur_quad.x * backing_scale).round(),
            grid.origin_x_px + 2.0 * grid.cell_w_px
        );
        assert_eq!(
            ((cur_quad.x + cur_quad.w) * backing_scale).round(),
            grid.origin_x_px + 3.0 * grid.cell_w_px
        );

        // IME preedit rect aligns to the exact same snapped grid origin.
        let ime = scene.ime_cursor_rect.expect("IME preedit rect");
        assert_eq!(
            (ime.x * backing_scale).round(),
            grid.origin_x_px + 2.0 * grid.cell_w_px
        );
        assert_eq!((ime.y * backing_scale).round(), grid.origin_y_px);
        assert_eq!(
            ((ime.x + ime.w) * backing_scale).round(),
            grid.origin_x_px + 4.0 * grid.cell_w_px
        );
    }
}

#[test]
fn test_snapped_grid_hit_test_175_dpi() {
    let vp = RectF::new(4.0, 42.0, 900.0, 600.0);
    let tf = dorat_core::grid::ViewportTransform::unscaled(80, 25, 19.0 / 1.75, 34.0 / 1.75);
    let grid = snap_terminal_grid(vp, &tf, 1.75);
    assert_eq!(grid.origin_x_px, 7.0);
    assert_eq!(grid.origin_y_px, 74.0);
    assert_eq!(grid.cell_w_px, 19.0);
    assert_eq!(grid.cell_h_px, 34.0);
    assert_eq!(grid.scale, 1.75);

    assert_eq!(grid.hit_test_cell_px(482.0, 74.0, 80, 25), Some((25, 0)));
    assert_eq!(grid.hit_test_cell_px(481.9, 74.0, 80, 25), Some((24, 0)));
    assert_eq!(grid.hit_test_cell_px(6.9, 74.0, 80, 25), None);
    assert_eq!(grid.hit_test_cell_px(7.0, 73.9, 80, 25), None);
    assert_eq!(
        grid.hit_test_cell_px(7.0 + 80.0 * 19.0, 74.0, 80, 25),
        None
    );
    assert_eq!(grid.hit_test_cell_px(482.0, 74.0, 0, 25), None);
    let (ox, oy) = grid.origin_pt();
    assert!((ox - 7.0 / 1.75).abs() < 1e-6);
    assert!((oy - 74.0 / 1.75).abs() < 1e-6);
}

#[test]
fn test_ligature_grouping_exclusions_and_cursor_split() {
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let fg = dorat_vt::Rgb::new(220, 220, 220);
    let bg = dorat_vt::Rgb::new(24, 24, 32);

    let build_line = |text: &str, cursor: dorat_vt::CursorRenderState| {
        let cells: Vec<dorat_vt::RenderCell> = text
            .chars()
            .map(|c| make_synth_cell(&[c], 1, fg, None, dorat_vt::CellFlags::default()))
            .collect();
        let cols = cells.len().max(1) as u16;
        let frame = make_synth_frame(
            cols,
            vec![dorat_vt::RenderRow {
                y: 0,
                dirty: true,
                cells,
            }],
            cursor,
            fg,
            bg,
        );
        let chrome = ChromeLayout::initial(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            Config::default().ui_font_size,
        );
        build_scene_with_opts(
            Some(&frame),
            chrome,
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts::default(),
        )
    };

    // 1. Standard 2/3/4-char operator runs merge into single GlyphKind::Ligature requests.
    let s_ops = build_line("-> === <!--", hidden_cursor());
    assert_eq!(s_ops.glyphs.len(), 3);
    assert_eq!(s_ops.glyphs[0].kind, GlyphKind::Ligature);
    assert_eq!(s_ops.glyphs[0].grapheme.as_slice(), &['-', '>']);
    assert_eq!(s_ops.glyphs[0].cell_span, 2);
    assert_eq!(s_ops.glyphs[0].draw_constraint_cells, 2);
    assert_eq!(s_ops.glyphs[1].kind, GlyphKind::Ligature);
    assert_eq!(s_ops.glyphs[1].grapheme.as_slice(), &['=', '=', '=']);
    assert_eq!(s_ops.glyphs[1].cell_span, 3);
    assert_eq!(s_ops.glyphs[1].draw_constraint_cells, 3);
    assert_eq!(s_ops.glyphs[2].kind, GlyphKind::Ligature);
    assert_eq!(s_ops.glyphs[2].grapheme.as_slice(), &['<', '!', '-', '-']);
    assert_eq!(s_ops.glyphs[2].cell_span, 4);
    assert_eq!(s_ops.glyphs[2].draw_constraint_cells, 4);

    // 2. Dividers > 4 chars ("========") emit 8 single-cell Text requests (never merging).
    let s_div = build_line("========", hidden_cursor());
    assert_eq!(s_div.glyphs.len(), 8);
    assert!(s_div.glyphs.iter().all(|g| {
        g.kind == GlyphKind::Text
            && g.grapheme.as_slice() == ['=']
            && g.cell_span == 1
            && g.draw_constraint_cells == 1
    }));

    // 3. Brackets stay excluded: "foo(/*bar*/)" emits "/*" and "*/" ligatures while "(" & ")" stay Text.
    let s_comment = build_line("foo(/*bar*/)", hidden_cursor());
    let ligs: Vec<&[char]> = s_comment
        .glyphs
        .iter()
        .filter(|g| g.kind == GlyphKind::Ligature)
        .map(|g| g.grapheme.as_slice())
        .collect();
    assert_eq!(ligs, vec![&['/', '*'][..], &['*', '/'][..]]);
    for ch in ['(', ')'] {
        let g = s_comment
            .glyphs
            .iter()
            .find(|g| g.grapheme.as_slice() == [ch])
            .unwrap_or_else(|| panic!("expected bracket {ch:?}"));
        assert_eq!(g.kind, GlyphKind::Text);
        assert_eq!(g.cell_span, 1);
    }

    // 4. Block cursor on col 0 of "===" splits ALL 3 chars into Text (tail "==" must NOT merge!).
    let s_split = build_line(
        "===",
        dorat_vt::CursorRenderState {
            visible: true,
            viewport_visible: true,
            col: 0,
            row: 0,
            wide_tail: false,
            style: dorat_vt::CursorStyle::Block,
            blinking: false,
            password_input: false,
        },
    );
    assert_eq!(s_split.glyphs.len(), 3);
    assert!(s_split.glyphs.iter().all(|g| {
        g.kind == GlyphKind::Text && g.grapheme.as_slice() == ['='] && g.cell_span == 1
    }));
}

#[test]
fn test_minimum_contrast_wide_block_cursor_and_graphics_exemption() {
    let mut theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    theme.cursor_color = Some(Rgb::new(40, 40, 45));
    theme.cursor_text = Some(Rgb::new(50, 50, 55));
    let palette = derive_chrome_palette(&theme);

    let default_fg = dorat_vt::Rgb::new(220, 220, 220);
    let default_bg = dorat_vt::Rgb::new(25, 25, 30);
    let low_dark_fg = dorat_vt::Rgb::new(30, 30, 35);
    let low_light_fg = dorat_vt::Rgb::new(235, 235, 235);
    let light_bg = dorat_vt::Rgb::new(245, 245, 245);

    // 1. Low-contrast text snaps at 3.0, stays original at 1.0; VS15 graphics cells route
    //    to procedural quads / masks and stay exempt from minimum_contrast (Carbon I1).
    let frame_contrast = make_synth_frame(
        4,
        vec![dorat_vt::RenderRow {
            y: 0,
            dirty: true,
            cells: vec![
                make_synth_cell(&['A'], 1, low_dark_fg, None, dorat_vt::CellFlags::default()),
                make_synth_cell(
                    &['B'],
                    1,
                    low_light_fg,
                    Some(light_bg),
                    dorat_vt::CellFlags::default(),
                ),
                make_synth_cell(
                    &['\u{2588}', '\u{FE0E}'],
                    1,
                    low_dark_fg,
                    None,
                    dorat_vt::CellFlags::default(),
                ),
                make_synth_cell(
                    &['\u{EE04}', '\u{FE0E}'],
                    1,
                    low_dark_fg,
                    None,
                    dorat_vt::CellFlags::default(),
                ),
            ],
        }],
        hidden_cursor(),
        default_fg,
        default_bg,
    );
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        1024.0,
        720.0,
        Config::default().ui_font_size,
    );
    let scene_off = build_scene_with_opts(
        Some(&frame_contrast),
        chrome.clone(),
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        true,
        None,
        0,
        SceneRenderOpts {
            backing_scale: 1.0,
            minimum_contrast: 1.0,
            ..SceneRenderOpts::default()
        },
    );
    let scene_on = build_scene_with_opts(
        Some(&frame_contrast),
        chrome.clone(),
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        true,
        None,
        0,
        SceneRenderOpts {
            backing_scale: 1.0,
            minimum_contrast: 3.0,
            ..SceneRenderOpts::default()
        },
    );

    let orig_dark_rgba = Rgb::new(30, 30, 35).to_f32_rgba(1.0);
    let orig_light_rgba = Rgb::new(235, 235, 235).to_f32_rgba(1.0);
    let white_rgba = Rgb::new(255, 255, 255).to_f32_rgba(1.0);
    let black_rgba = Rgb::new(0, 0, 0).to_f32_rgba(1.0);

    fn find_glyph<'a>(
        scene: &'a dorat_client::SceneFrame,
        chars: &[char],
    ) -> &'a dorat_client::GlyphRequest {
        scene
            .glyphs
            .iter()
            .find(|g| g.grapheme.as_slice() == chars)
            .expect("expected glyph")
    }
    assert_eq!(find_glyph(&scene_off, &['A']).color, orig_dark_rgba);
    assert_eq!(find_glyph(&scene_off, &['B']).color, orig_light_rgba);
    assert!(
        scene_off.bg_quads.iter().any(|q| q.color == orig_dark_rgba),
        "VS15 full-block cell must route to procedural box_drawing quad"
    );
    let mask_off = find_glyph(&scene_off, &['\u{EE04}']);
    assert_eq!(mask_off.kind, GlyphKind::ProceduralMask);
    assert_eq!(mask_off.color, orig_dark_rgba);

    assert_eq!(find_glyph(&scene_on, &['A']).color, white_rgba);
    assert_eq!(find_glyph(&scene_on, &['B']).color, black_rgba);
    assert!(
        scene_on.bg_quads.iter().any(|q| q.color == orig_dark_rgba),
        "VS15 block quad must stay exempt from minimum_contrast"
    );
    let mask_on = find_glyph(&scene_on, &['\u{EE04}']);
    assert_eq!(mask_on.kind, GlyphKind::ProceduralMask);
    assert_eq!(
        mask_on.color, orig_dark_rgba,
        "VS15 procedural sprite mask must stay exempt from minimum_contrast"
    );

    // 2. Wide-char block cursor with wide_tail == true on col 1 of 2-cell CJK at col 0.
    let frame_wide_cur = make_synth_frame(
        2,
        vec![dorat_vt::RenderRow {
            y: 0,
            dirty: true,
            cells: vec![
                make_synth_cell(
                    &['中'],
                    2,
                    default_fg,
                    Some(dorat_vt::Rgb::new(0, 0, 200)),
                    dorat_vt::CellFlags::default(),
                ),
                make_synth_cell(
                    &[],
                    0,
                    default_fg,
                    Some(dorat_vt::Rgb::new(200, 0, 0)),
                    dorat_vt::CellFlags::default(),
                ),
            ],
        }],
        dorat_vt::CursorRenderState {
            visible: true,
            viewport_visible: true,
            col: 1,
            row: 0,
            wide_tail: true,
            style: dorat_vt::CursorStyle::Block,
            blinking: false,
            password_input: false,
        },
        default_fg,
        default_bg,
    );
    let scene_wide = build_scene_with_opts(
        Some(&frame_wide_cur),
        chrome,
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        true,
        None,
        0,
        SceneRenderOpts {
            backing_scale: 1.0,
            minimum_contrast: 3.0,
            ..SceneRenderOpts::default()
        },
    );

    // Exactly ONE 2-cell cursor_rgb quad starting at col 0; tail spacer bg must NOT paint over it.
    assert_eq!(scene_wide.bg_quads.len(), 1);
    let cur_quad = scene_wide.bg_quads[0];
    assert_eq!(cur_quad.color, Rgb::new(40, 40, 45).to_f32_rgba(1.0));
    assert!((cur_quad.x - scene_wide.terminal_snapped_grid.origin_pt().0).abs() < 1e-4);
    assert!((cur_quad.w - 20.0).abs() < 1e-4);

    // Cursor text contrast evaluated against (cursor_text_rgb=(50,50,55), cursor_rgb=(40,40,45)) -> white.
    let cjk_glyph = find_glyph(&scene_wide, &['中']);
    assert_eq!(cjk_glyph.color, white_rgba);
}

#[test]
fn test_nerd_symbol_borrowing_safety() {
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let fg = dorat_vt::Rgb::new(220, 220, 220);
    let bg = dorat_vt::Rgb::new(24, 24, 32);
    let sym = '\u{F012}';
    let other_sym = '\u{F013}';

    let eval_symbol = |cells: Vec<dorat_vt::RenderCell>,
                       cursor_col: Option<u16>,
                       target_ch: char|
     -> (GlyphKind, u8) {
        let cols = cells.len() as u16;
        let cursor = match cursor_col {
            Some(col) => dorat_vt::CursorRenderState {
                visible: true,
                viewport_visible: true,
                col,
                row: 0,
                wide_tail: false,
                style: dorat_vt::CursorStyle::Block,
                blinking: false,
                password_input: false,
            },
            None => hidden_cursor(),
        };
        let frame = make_synth_frame(
            cols,
            vec![dorat_vt::RenderRow {
                y: 0,
                dirty: true,
                cells,
            }],
            cursor,
            fg,
            bg,
        );
        let chrome = ChromeLayout::initial(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            Config::default().ui_font_size,
        );
        let scene = build_scene_with_opts(
            Some(&frame),
            chrome,
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts::default(),
        );
        let g = scene
            .glyphs
            .iter()
            .find(|g| g.grapheme.as_slice() == [target_ch])
            .expect("expected Nerd Font symbol glyph");
        (g.kind, g.draw_constraint_cells)
    };

    let cell = |ch: &[char]| make_synth_cell(ch, 1, fg, None, dorat_vt::CellFlags::default());

    // Allowed: followed by space / EN SPACE / NUL / empty with matching bg & selection, no cursor, non-symbol prev.
    assert_eq!(
        eval_symbol(vec![cell(&['A']), cell(&[sym]), cell(&[' '])], None, sym),
        (GlyphKind::NerdSymbol, 2)
    );
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&['\u{2002}'])], None, sym),
        (GlyphKind::NerdSymbol, 2)
    );
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&['\0'])], None, sym),
        (GlyphKind::NerdSymbol, 2)
    );
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&[])], None, sym),
        (GlyphKind::NerdSymbol, 2)
    );
    // Allowed: preceded by graphics Powerline cell.
    assert_eq!(
        eval_symbol(
            vec![cell(&['\u{E0B0}']), cell(&[sym]), cell(&[' '])],
            None,
            sym
        ),
        (GlyphKind::NerdSymbol, 2)
    );

    // Blocked: next cell has different bg.
    assert_eq!(
        eval_symbol(
            vec![
                cell(&[sym]),
                make_synth_cell(
                    &[' '],
                    1,
                    fg,
                    Some(dorat_vt::Rgb::new(80, 0, 0)),
                    dorat_vt::CellFlags::default()
                ),
            ],
            None,
            sym
        ),
        (GlyphKind::NerdSymbol, 1)
    );

    // Blocked: next cell selected while symbol unselected.
    let sel_flags = dorat_vt::CellFlags {
        selected: true,
        ..Default::default()
    };
    assert_eq!(
        eval_symbol(
            vec![cell(&[sym]), make_synth_cell(&[' '], 1, fg, None, sel_flags)],
            None,
            sym
        ),
        (GlyphKind::NerdSymbol, 1)
    );

    // Blocked: cursor on symbol cell or on next blank cell.
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&[' '])], Some(0), sym),
        (GlyphKind::NerdSymbol, 1)
    );
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&[' '])], Some(1), sym),
        (GlyphKind::NerdSymbol, 1)
    );

    // Blocked: next cell is non-space.
    assert_eq!(
        eval_symbol(vec![cell(&[sym]), cell(&['x'])], None, sym),
        (GlyphKind::NerdSymbol, 1)
    );

    // Blocked: previous cell is a non-graphics Nerd Font symbol.
    assert_eq!(
        eval_symbol(
            vec![cell(&[other_sym]), cell(&[sym]), cell(&[' '])],
            None,
            sym
        ),
        (GlyphKind::NerdSymbol, 1)
    );

    // Blocked: at end of row.
    assert_eq!(
        eval_symbol(vec![cell(&[sym])], None, sym),
        (GlyphKind::NerdSymbol, 1)
    );

    // Native double-width Nerd Font symbol (cell_span == 2) always stays 2.
    assert_eq!(
        eval_symbol(
            vec![
                make_synth_cell(&[sym], 2, fg, None, dorat_vt::CellFlags::default()),
                make_synth_cell(&[], 0, fg, None, dorat_vt::CellFlags::default()),
                cell(&['x']),
            ],
            Some(0),
            sym
        ),
        (GlyphKind::NerdSymbol, 2)
    );
}

#[cfg(unix)]
#[test]
fn test_new_tab_action_sends_source_tab_id_only_when_active_tab_in_workspace() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, english_config(), true, None);
    let mut tab1 = make_tab("tab1", "ws1", "Shell");
    tab1.cwd = Some("/tmp/ws1-proj".to_string());
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![
                    make_workspace("ws1", Some("Work"), &["tab1"]),
                    make_workspace("ws2", Some("Empty"), &[]),
                ],
                tabs: vec![tab1],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    // 1. Triggering New Tab when ws1 has active tab1 emits source_tab_id: Some("tab1").
    let eff1 = view.execute(WindowCommand::NewTab {
        source_tab_id: None,
        custom_title: None,
        initial_command: None,
    });
    assert!(eff1.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab {
            ref workspace_id,
            ref source_tab_id,
            ref cwd,
            ..
        }) if workspace_id == "ws1"
            && source_tab_id.as_deref() == Some("tab1")
            && cwd.as_deref() == Some("/tmp/ws1-proj")
    )));

    // 2. Switch to empty workspace ws2 (viewed_tab_id = None), then trigger New Tab -> source_tab_id: None, cwd: None.
    let _ = view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::SelectWorkspace(
        "ws2".to_string(),
    )));
    let eff2 = view.execute(WindowCommand::NewTab {
        source_tab_id: None,
        custom_title: None,
        initial_command: None,
    });
    assert!(eff2.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab {
            ref workspace_id,
            source_tab_id: None,
            cwd: None,
            ..
        }) if workspace_id == "ws2"
    )));
}

#[test]
fn test_state_snapshot_attach_omits_unmeasured_viewport_metrics_and_includes_measured_size() {
    let mut view =
        WindowSessionView::new(ClientKind::LocalDesktop, english_config(), false, None);

    let welcome = |instance_id: &str| {
        WireFrame::server_control(&ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: vt_build_id().to_string(),
            server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
            server_pid: 4100,
            server_instance_id: instance_id.to_string(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 1024 * 1024,
            continuation_max_bytes: 65536,
            is_local: true,
            conpty_fallback: false,
            client_id: 1,
            search_url_template: None,
            auto_attached_tab_id: None,
            server_os: None,
            max_attachment_bytes: None,
            theme: None,
        host_config: None,
        })
        .unwrap()
    };
    let snapshot = || {
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws-1", Some("Main"), &["t1"])],
            tabs: vec![make_tab("t1", "ws-1", "One")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap()
    };

    // 1. Before set_viewport_metrics: initial StateSnapshot emits AttachTab with None sizing
    //    (never the unmeasured 128x45 defaults).
    let _ = view.handle_server_frame(welcome("inst-unmeasured")).unwrap();
    let eff_before = view.handle_server_frame(snapshot()).unwrap();
    let attach_before = eff_before
        .outbound
        .iter()
        .find_map(|f| match f.parse_client_control().ok().flatten() {
            Some(c @ ClientControl::AttachTab { .. }) => Some(c),
            _ => None,
        })
        .expect("initial StateSnapshot must emit AttachTab");
    assert!(
        matches!(
            attach_before,
            ClientControl::AttachTab {
                ref tab_id,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                reason: None,
                ..
            } if tab_id == "t1"
        ),
        "unmeasured viewport must omit AttachTab size and reason, got {attach_before:?}"
    );

    // 2. After set_viewport_metrics: reconnect/resync StateSnapshot attaches with measured grid
    //    (960x600 / 8x16 -> 120x37) and ResizeReason::DesktopFocus.
    view.set_viewport_metrics((960.0, 600.0), (8.0, 16.0));
    view.on_disconnected();
    let _ = view.handle_server_frame(welcome("inst-unmeasured")).unwrap();
    let eff_after = view.handle_server_frame(snapshot()).unwrap();
    let attach_after = eff_after
        .outbound
        .iter()
        .find_map(|f| match f.parse_client_control().ok().flatten() {
            Some(c @ ClientControl::AttachTab { .. }) => Some(c),
            _ => None,
        })
        .expect("reconnect StateSnapshot must emit AttachTab");
    assert!(
        matches!(
            attach_after,
            ClientControl::AttachTab {
                ref tab_id,
                cols: Some(120),
                rows: Some(37),
                cell_w_px: Some(8),
                cell_h_px: Some(16),
                reason: Some(ResizeReason::DesktopFocus),
                ..
            } if tab_id == "t1"
        ),
        "measured viewport must attach with 120x37 DesktopFocus, got {attach_after:?}"
    );
}

#[test]
fn test_cross_screen_shift_click_selection_extend_shrink_and_autocopy() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("w1", Some("Workspace"), &["t1"])],
                tabs: vec![make_tab("t1", "w1", "Main")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("w1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    let mut payload = String::new();
    for i in 0..25 {
        if i > 0 {
            payload.push_str("\r\n");
        }
        payload.push_str(&format!("row-{i:02}"));
    }
    let _ = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 40,
            rows: 5,
            data: Bytes::from(payload),
        })
        .unwrap();

    let view_px = (320.0, 80.0);
    let cell_px = (8.0, 16.0);
    let mouse = |action: MouseAction,
                 button: Option<MouseButton>,
                 mods: Mods,
                 col: u16,
                 row: u16,
                 down: bool| MouseInput {
        action,
        button,
        mods,
        x_px: f32::from(col) * cell_px.0 + 4.0,
        y_px: f32::from(row) * cell_px.1 + 8.0,
        screen_w_px: view_px.0 as u32,
        screen_h_px: view_px.1 as u32,
        cell_w_px: cell_px.0 as u32,
        cell_h_px: cell_px.1 as u32,
        any_button_pressed: down,
    };
    let copied_texts = |effects: &dorat_client::ViewEffects| -> Vec<String> {
        effects
            .actions
            .iter()
            .filter_map(|a| match a {
                ClientAction::CopyClipboard(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    };

    // 1. Bottom viewport shows row-20..row-24. Drag-select row-21 (cols 0..=5).
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 0, 1, true),
        view_px,
        cell_px,
    );
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Motion, Some(MouseButton::Left), Mods::default(), 5, 1, true),
        view_px,
        cell_px,
    );
    let rel1 = view.encode_mouse_with_effects(
        mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 5, 1, false),
        view_px,
        cell_px,
    );
    assert_eq!(copied_texts(&rel1), vec!["row-21".to_string()]);
    assert_eq!(view.copy_selection().as_deref(), Some("row-21"));

    // 2. Scroll UP 15 rows -> viewport shows row-05..row-09. Existing selection survives off-screen.
    assert!(view.on_scroll(-15));
    assert_eq!(view.copy_selection().as_deref(), Some("row-21"));

    // 3. Shift+LeftClick (no drag!) at row-07 (viewport row 2, col 0) -> extends upward to row-07..row-21
    //    and auto-copies on Left Release (even if Shift is released before mouse-up).
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            0,
            2,
            true,
        ),
        view_px,
        cell_px,
    );
    let rel2 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods::default(),
            0,
            2,
            false,
        ),
        view_px,
        cell_px,
    );
    let copied2 = copied_texts(&rel2);
    assert_eq!(copied2.len(), 1);
    let lines2: Vec<&str> = copied2[0].lines().collect();
    assert_eq!(lines2.first().copied(), Some("row-07"));
    assert_eq!(lines2.last().copied(), Some("row-21"));
    assert_eq!(lines2.len(), 15);

    // 4. Scroll DOWN 5 rows -> viewport shows row-10..row-14.
    //    Shift+LeftClick at row-10 (closer to top row-07) -> shrinks top edge to row-10..row-21.
    assert!(view.on_scroll(5));
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            0,
            0,
            true,
        ),
        view_px,
        cell_px,
    );
    let rel3 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            0,
            0,
            false,
        ),
        view_px,
        cell_px,
    );
    let copied3 = copied_texts(&rel3);
    let lines3: Vec<&str> = copied3[0].lines().collect();
    assert_eq!(lines3.first().copied(), Some("row-10"));
    assert_eq!(lines3.last().copied(), Some("row-21"));
    assert_eq!(lines3.len(), 12);

    // 5. Scroll DOWN 5 rows -> viewport shows row-15..row-19.
    //    Shift+LeftClick at row-18 (closer to bottom row-21) -> shrinks bottom edge to row-10..row-18.
    assert!(view.on_scroll(5));
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            3,
            true,
        ),
        view_px,
        cell_px,
    );
    let rel4 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            3,
            false,
        ),
        view_px,
        cell_px,
    );
    let copied4 = copied_texts(&rel4);
    let lines4: Vec<&str> = copied4[0].lines().collect();
    assert_eq!(lines4.first().copied(), Some("row-10"));
    assert_eq!(lines4.last().copied(), Some("row-18"));
    assert_eq!(lines4.len(), 9);

    // 6. Shift+LeftPress then Drag (releasing Shift mid-drag) moves the chosen endpoint smoothly.
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            1, // row-16
            true,
        ),
        view_px,
        cell_px,
    );
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Motion,
            Some(MouseButton::Left),
            Mods::default(),
            5,
            2, // row-17
            true,
        ),
        view_px,
        cell_px,
    );
    let rel5 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods::default(),
            5,
            2,
            false,
        ),
        view_px,
        cell_px,
    );
    let copied5 = copied_texts(&rel5);
    let lines5: Vec<&str> = copied5[0].lines().collect();
    assert_eq!(lines5.first().copied(), Some("row-10"));
    assert_eq!(lines5.last().copied(), Some("row-17"));
    assert_eq!(lines5.len(), 8);

    // 7. Mid-drag scrolling: LeftPress at row-17 (col 5, row 2), scroll UP 10 rows (viewport row-05..row-09,
    //    pointer stays at col 5, row 2 => '7' on row-07), then drag to col 0 on row-07 and release.
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 5, 2, true),
        view_px,
        cell_px,
    );
    assert!(view.on_scroll(-10));
    let mid_scroll = view
        .copy_selection()
        .expect("on_scroll during drag must update selection live");
    let mid_lines: Vec<&str> = mid_scroll.lines().collect();
    assert_eq!(mid_lines.first().copied(), Some("7"));
    assert_eq!(mid_lines.last().copied(), Some("row-17"));
    assert_eq!(mid_lines.len(), 11);
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Motion, Some(MouseButton::Left), Mods::default(), 0, 2, true),
        view_px,
        cell_px,
    );
    let rel6 = view.encode_mouse_with_effects(
        mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 0, 2, false),
        view_px,
        cell_px,
    );
    let copied6 = copied_texts(&rel6);
    let lines6: Vec<&str> = copied6[0].lines().collect();
    assert_eq!(lines6.first().copied(), Some("row-07"));
    assert_eq!(lines6.last().copied(), Some("row-17"));
    assert_eq!(lines6.len(), 11);

    // 8. Plain click (no drag, clears selection & does NOT copy) -> scroll down -> Shift+Click selects span.
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 0, 1, true), // row-06
        view_px,
        cell_px,
    );
    let plain_rel = view.encode_mouse_with_effects(
        mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 0, 1, false),
        view_px,
        cell_px,
    );
    assert!(copied_texts(&plain_rel).is_empty());
    assert!(view.copy_selection().is_none());
    assert!(view.on_scroll(5)); // row-10..row-14
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            2, // row-12
            true,
        ),
        view_px,
        cell_px,
    );
    let rel7 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            2,
            false,
        ),
        view_px,
        cell_px,
    );
    let copied7 = copied_texts(&rel7);
    let lines7: Vec<&str> = copied7[0].lines().collect();
    assert_eq!(lines7.first().copied(), Some("row-06"));
    assert_eq!(lines7.last().copied(), Some("row-12"));
    assert_eq!(lines7.len(), 7);

    // 9. Plain click -> typing a key clears the invisible plain-click anchor so a later Shift+Click
    //    does not jump back to pre-typing lines.
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 0, 0, true),
        view_px,
        cell_px,
    );
    let _ = view.encode_mouse_with_effects(
        mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 0, 0, false),
        view_px,
        cell_px,
    );
    let _ = view.encode_key(KeyInput {
        action: KeyAction::Press,
        key: 20, // GHOSTTY_KEY_A
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        utf8: "a".to_string(),
        unshifted_codepoint: 'a' as u32,
        composing: false,
    });
    assert!(view.on_scroll(-5));
    let _ = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            1,
            true,
        ),
        view_px,
        cell_px,
    );
    let rel8 = view.encode_mouse_with_effects(
        mouse(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            5,
            1,
            false,
        ),
        view_px,
        cell_px,
    );
    assert!(
        copied_texts(&rel8).is_empty(),
        "Shift+Click after typing with no active selection must not extend pre-typing anchor"
    );
    assert!(view.copy_selection().is_none());
}

#[test]
fn test_double_click_word_url_triple_click_line_and_drag_selection() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("w1", Some("Workspace"), &["t1"])],
                tabs: vec![make_tab("t1", "w1", "Main")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("w1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    // 40x6 viewport with 6 scrollback history rows above so we can test scroll-streak reset too.
    let mut payload = String::new();
    for i in 0..6 {
        payload.push_str(&format!("hist-{i:02} prev_word\r\n"));
    }
    // Visible rows on 40x6:
    // row 0: "alpha beta_42 x https://a.b/c:8080/p"
    // row 1..=2: soft-wrapped 45-char line
    // row 3: "one two three"
    // row 4: "" (blank)
    // row 5: "end_line"
    let wrapped_line = format!("softwrap_{}", "w".repeat(36));
    payload.push_str(&format!(
        "alpha beta_42 x https://a.b/c:8080/p\r\n\
         {wrapped_line}\r\n\
         one two three\r\n\
         \r\n\
         end_line"
    ));
    let _ = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 40,
            rows: 6,
            data: Bytes::from(payload),
        })
        .unwrap();

    let view_px = (320.0, 96.0);
    let cell_px = (8.0, 16.0);
    let mk = |action: MouseAction,
              button: Option<MouseButton>,
              mods: Mods,
              col: u16,
              row: u16,
              down: bool| MouseInput {
        action,
        button,
        mods,
        x_px: f32::from(col) * cell_px.0 + 4.0,
        y_px: f32::from(row) * cell_px.1 + 8.0,
        screen_w_px: view_px.0 as u32,
        screen_h_px: view_px.1 as u32,
        cell_w_px: cell_px.0 as u32,
        cell_h_px: cell_px.1 as u32,
        any_button_pressed: down,
    };
    let copied_texts = |effects: &dorat_client::ViewEffects| -> Vec<String> {
        effects
            .actions
            .iter()
            .filter_map(|a| match a {
                ClientAction::CopyClipboard(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    };

    let t0 = Instant::now();
    // 1. Double-click "beta_42" (row 0, col 8) within 500ms -> selects & auto-copies word, keeps highlight.
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 8, 0, true),
        view_px,
        cell_px,
        t0,
    );
    let rel1 = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 8, 0, false),
        view_px,
        cell_px,
        t0 + Duration::from_millis(40),
    );
    assert!(copied_texts(&rel1).is_empty());
    assert!(view.copy_selection().is_none());

    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 8, 0, true),
        view_px,
        cell_px,
        t0 + Duration::from_millis(160),
    );
    let rel2 = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 8, 0, false),
        view_px,
        cell_px,
        t0 + Duration::from_millis(200),
    );
    assert_eq!(copied_texts(&rel2), vec!["beta_42".to_string()]);
    assert_eq!(view.copy_selection().as_deref(), Some("beta_42"));

    // 2. Triple-click (3rd fast click on same spot) -> selects whole line; 4th fast click resets & clears.
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 8, 0, true),
        view_px,
        cell_px,
        t0 + Duration::from_millis(320),
    );
    let rel3 = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 8, 0, false),
        view_px,
        cell_px,
        t0 + Duration::from_millis(360),
    );
    assert_eq!(
        copied_texts(&rel3),
        vec!["alpha beta_42 x https://a.b/c:8080/p".to_string()]
    );
    assert_eq!(
        view.copy_selection().as_deref(),
        Some("alpha beta_42 x https://a.b/c:8080/p")
    );

    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 8, 0, true),
        view_px,
        cell_px,
        t0 + Duration::from_millis(450),
    );
    let rel4 = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 8, 0, false),
        view_px,
        cell_px,
        t0 + Duration::from_millis(480),
    );
    assert!(copied_texts(&rel4).is_empty());
    assert!(view.copy_selection().is_none());

    // 3. Slow clicks (> 500ms apart) must NOT select a word.
    let t_slow = t0 + Duration::from_secs(2);
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 1, 0, true),
        view_px,
        cell_px,
        t_slow,
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 1, 0, false),
        view_px,
        cell_px,
        t_slow + Duration::from_millis(30),
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 1, 0, true),
        view_px,
        cell_px,
        t_slow + Duration::from_millis(650),
    );
    let rel_slow = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 1, 0, false),
        view_px,
        cell_px,
        t_slow + Duration::from_millis(680),
    );
    assert!(copied_texts(&rel_slow).is_empty());
    assert!(view.copy_selection().is_none());

    // 4. Single-character word ("x" at row 0, col 14) must survive Left Release and auto-copy.
    let t_one = t_slow + Duration::from_secs(2);
    for offset_ms in [0u64, 150] {
        let _ = view.encode_mouse_with_effects_at(
            mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 14, 0, true),
            view_px,
            cell_px,
            t_one + Duration::from_millis(offset_ms),
        );
        let rel = view.encode_mouse_with_effects_at(
            mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 14, 0, false),
            view_px,
            cell_px,
            t_one + Duration::from_millis(offset_ms + 30),
        );
        if offset_ms == 150 {
            assert_eq!(copied_texts(&rel), vec!["x".to_string()]);
        }
    }
    assert_eq!(view.copy_selection().as_deref(), Some("x"));

    // 5. Double-click on a plain URL selects & copies the entire URL (across ':') without opening it.
    let t_url = t_one + Duration::from_secs(2);
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 25, 0, true),
        view_px,
        cell_px,
        t_url,
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 25, 0, false),
        view_px,
        cell_px,
        t_url + Duration::from_millis(30),
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 25, 0, true),
        view_px,
        cell_px,
        t_url + Duration::from_millis(150),
    );
    let rel_url = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 25, 0, false),
        view_px,
        cell_px,
        t_url + Duration::from_millis(180),
    );
    assert_eq!(
        copied_texts(&rel_url),
        vec!["https://a.b/c:8080/p".to_string()]
    );
    assert!(
        !rel_url
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::OpenExternalUrl(_))),
        "double-clicking a URL must select/copy rather than open externally"
    );

    // 6. Double-click + drag word-by-word on row 3 ("one two three"): anchor on "two", drag to "three".
    let t_drag = t_url + Duration::from_secs(2);
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 5, 3, true),
        view_px,
        cell_px,
        t_drag,
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 5, 3, false),
        view_px,
        cell_px,
        t_drag + Duration::from_millis(30),
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 5, 3, true),
        view_px,
        cell_px,
        t_drag + Duration::from_millis(150),
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Motion, Some(MouseButton::Left), Mods::default(), 10, 3, true),
        view_px,
        cell_px,
        t_drag + Duration::from_millis(190),
    );
    let rel_wdrag = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 10, 3, false),
        view_px,
        cell_px,
        t_drag + Duration::from_millis(220),
    );
    assert_eq!(copied_texts(&rel_wdrag), vec!["two three".to_string()]);
    assert_eq!(view.copy_selection().as_deref(), Some("two three"));

    // 7. Triple-click soft-wrapped line (rows 1..=2) selects full unwrapped line.
    let t_wrap = t_drag + Duration::from_secs(2);
    for (idx, offset_ms) in [0u64, 120, 240].into_iter().enumerate() {
        let _ = view.encode_mouse_with_effects_at(
            mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 2, 2, true),
            view_px,
            cell_px,
            t_wrap + Duration::from_millis(offset_ms),
        );
        let rel = view.encode_mouse_with_effects_at(
            mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 2, 2, false),
            view_px,
            cell_px,
            t_wrap + Duration::from_millis(offset_ms + 30),
        );
        if idx == 2 {
            assert_eq!(copied_texts(&rel), vec![wrapped_line.clone()]);
        }
    }

    // 8. Scrolling between two fast clicks at identical coords must reset streak (no word select).
    let t_scroll = t_wrap + Duration::from_secs(2);
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 1, 0, true),
        view_px,
        cell_px,
        t_scroll,
    );
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 1, 0, false),
        view_px,
        cell_px,
        t_scroll + Duration::from_millis(30),
    );
    assert!(view.on_scroll(-2));
    let _ = view.encode_mouse_with_effects_at(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 1, 0, true),
        view_px,
        cell_px,
        t_scroll + Duration::from_millis(120),
    );
    let rel_after_scroll = view.encode_mouse_with_effects_at(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 1, 0, false),
        view_px,
        cell_px,
        t_scroll + Duration::from_millis(150),
    );
    assert!(copied_texts(&rel_after_scroll).is_empty());
    assert!(view.copy_selection().is_none());

    // 9. Double-click on unwritten empty area selects nothing and copies nothing.
    assert!(view.on_scroll(2)); // back to bottom
    let t_empty = t_scroll + Duration::from_secs(2);
    for offset_ms in [0u64, 120] {
        let _ = view.encode_mouse_with_effects_at(
            mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 35, 3, true),
            view_px,
            cell_px,
            t_empty + Duration::from_millis(offset_ms),
        );
        let rel = view.encode_mouse_with_effects_at(
            mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 35, 3, false),
            view_px,
            cell_px,
            t_empty + Duration::from_millis(offset_ms + 30),
        );
        assert!(copied_texts(&rel).is_empty());
    }
    assert!(view.copy_selection().is_none());

    // 10. Under TUI mouse tracking (?1000h + ?1006h), Shift+DoubleClick selects the word locally
    //     without emitting PTY mouse reports.
    let _ = view
        .handle_server_frame(WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\x1b[?1000h\x1b[?1006h"),
        })
        .unwrap();
    let t_tui = t_empty + Duration::from_secs(2);
    let p1 = view.encode_mouse_with_effects_at(
        mk(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            1,
            0,
            true,
        ),
        view_px,
        cell_px,
        t_tui,
    );
    assert!(p1.outbound.is_empty());
    let _ = view.encode_mouse_with_effects_at(
        mk(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            1,
            0,
            false,
        ),
        view_px,
        cell_px,
        t_tui + Duration::from_millis(30),
    );
    let p2 = view.encode_mouse_with_effects_at(
        mk(
            MouseAction::Press,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            1,
            0,
            true,
        ),
        view_px,
        cell_px,
        t_tui + Duration::from_millis(140),
    );
    assert!(p2.outbound.is_empty());
    let r2 = view.encode_mouse_with_effects_at(
        mk(
            MouseAction::Release,
            Some(MouseButton::Left),
            Mods(Mods::SHIFT),
            1,
            0,
            false,
        ),
        view_px,
        cell_px,
        t_tui + Duration::from_millis(170),
    );
    assert!(r2.outbound.is_empty());
    assert_eq!(copied_texts(&r2), vec!["alpha".to_string()]);
    assert_eq!(view.copy_selection().as_deref(), Some("alpha"));
}

// ===========================================================================
// Wave 2 Unified Tests (Tracks 1, 2, 4/#23, 6, 7)
// ===========================================================================

#[test]
fn new_tab_long_press_state_machine_and_zero_idle_timers() {
    use dorat_client::{NEW_TAB_LONG_PRESS_DELAY, PopoverKind};
    use dorat_core::config::SshHostConfig;

    let cfg = Config {
        ssh_hosts: vec![SshHostConfig {
            title: "Prod".to_string(),
            command: "ssh prod".to_string(),
        }],
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let t0 = Instant::now();

    // 1. Short press arms timer, cancels cleanly when dragged away before 350ms.
    assert!(view.begin_new_tab_press_at(t0));
    assert_eq!(
        view.next_modal_timer_delay_ms_at(t0),
        Some(NEW_TAB_LONG_PRESS_DELAY.as_millis() as u64 + 1)
    );
    assert!(view.update_new_tab_press_hover(Some(HitTarget::WindowDrag)));
    assert!(view.new_tab_press().is_none());
    assert_eq!(view.next_modal_timer_delay_ms_at(t0), None);
    let _ = view.tick_modal_timers_at(t0 + Duration::from_millis(400));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .popover
            .is_none()
    );

    // 2. Hold past 350ms opens SshHosts popover and clears modal timer to None (zero idle).
    assert!(view.begin_new_tab_press_at(t0));
    let eff = view.tick_modal_timers_at(t0 + NEW_TAB_LONG_PRESS_DELAY);
    assert!(eff.actions.contains(&ClientAction::Redraw));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .popover
            .is_some_and(|p| p.kind == PopoverKind::SshHosts)
    );
    assert!(view.new_tab_press().as_ref().unwrap().triggered_long_press);
    assert_eq!(view.next_modal_timer_delay_ms_at(t0 + NEW_TAB_LONG_PRESS_DELAY), None);

    // 3. Clicking `+` while SshHosts popover is already open closes it without arming timer.
    assert!(!view.begin_new_tab_press_at(t0 + Duration::from_secs(1)));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .popover
            .is_none()
    );
    assert!(view.new_tab_press().is_none());

    // 4. Focus loss cancels active press cleanly.
    assert!(view.begin_new_tab_press_at(t0));
    assert!(view.cancel_new_tab_press());
    assert!(!view.cancel_new_tab_press());
    assert!(view.new_tab_press().is_none());
}

#[test]
fn test_notification_slot_tracked_and_withdrawn_on_focus_tab_switch_status_clear_and_policy_off() {
    use dorat_core::config::NotificationPolicy;
    use dorat_core::workspace::{PaneRuntimeStatus, TaskState};

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "codex"), make_tab("t2", "ws1", "build")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // 1. Deliver agent + task notification slots for t2.
    let eff1 = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::DesktopNotification {
                tab_id: "t2".to_string(),
                title: "Codex needs input".to_string(),
                body: "Approve?".to_string(),
                subtitle: Some("build".to_string()),
                slot_id: Some("dorat-agent-t2".to_string()),
                category: Some("agent".to_string()),
            })
            .unwrap(),
        )
        .unwrap();
    assert!(eff1.actions.contains(&ClientAction::Notify {
        tab_id: "t2".to_string(),
        title: "Codex needs input".to_string(),
        subtitle: Some("build".to_string()),
        body: "Approve?".to_string(),
        slot_id: Some("dorat-agent-t2".to_string()),
    }));

    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::DesktopNotification {
                tab_id: "t2".to_string(),
                title: "Build done".to_string(),
                body: "cargo test".to_string(),
                subtitle: None,
                slot_id: Some("dorat-task-t2".to_string()),
                category: Some("task".to_string()),
            })
            .unwrap(),
        )
        .unwrap();

    // 2. TabStatus clearing agent status withdraws only agent slot, keeping task slot.
    let eff_clear_agent = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::TabStatus {
                tab_id: "t2".to_string(),
                status: TabAgentStatus::Working,
                runtime_status: PaneRuntimeStatus {
                    task_state: TaskState::Done,
                    ..PaneRuntimeStatus::default()
                },
            })
            .unwrap(),
        )
        .unwrap();
    assert!(eff_clear_agent.actions.contains(&ClientAction::WithdrawNotifications(vec![
        "dorat-agent-t2".to_string()
    ])));

    // 3. Switching to t2 withdraws remaining task slot via pending_actions.
    let _ = view.select_tab("t2".to_string());
    let pending = view.drain_pending_actions();
    assert!(pending.contains(&ClientAction::WithdrawNotifications(vec![
        "dorat-task-t2".to_string()
    ])));

    // 4. Focusing window withdraws viewed tab slot; turning agent_policy Off withdraws all agent slots.
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::DesktopNotification {
                tab_id: "t2".to_string(),
                title: "Waiting".to_string(),
                body: "Press y".to_string(),
                subtitle: None,
                slot_id: Some("dorat-agent-t2".to_string()),
                category: Some("agent".to_string()),
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view.on_focus_change(true, (800.0, 600.0), (8.0, 16.0));
    let focus_pending = view.drain_pending_actions();
    assert!(focus_pending.contains(&ClientAction::WithdrawNotifications(vec![
        "dorat-agent-t2".to_string()
    ])));

    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::DesktopNotification {
                tab_id: "t1".to_string(),
                title: "Agent".to_string(),
                body: "Done".to_string(),
                subtitle: None,
                slot_id: Some("dorat-agent-t1".to_string()),
                category: Some("agent".to_string()),
            })
            .unwrap(),
        )
        .unwrap();
    let mut cfg = view.local_config.clone();
    cfg.notifications.agent_policy = NotificationPolicy::Off;
    view.update_local_config(cfg);
    let cfg_pending = view.drain_pending_actions();
    assert!(cfg_pending.contains(&ClientAction::WithdrawNotifications(vec![
        "dorat-agent-t1".to_string()
    ])));
}

#[test]
fn test_state_snapshot_tracks_closed_tab_count_and_tab_reopened_switches_requester_only() {
    let mut requester =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let mut other_win =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);

    let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
        tabs: vec![make_tab("t1", "ws1", "shell")],
        tab_sizes: BTreeMap::new(),
        active_workspace_id: Some("ws1".to_string()),
        closed_tab_count: 2,
    })
    .unwrap();
    let _ = requester.handle_server_frame(snap.clone()).unwrap();
    let _ = other_win.handle_server_frame(snap).unwrap();
    assert_eq!(requester.closed_tab_count, 2);
    assert_eq!(other_win.closed_tab_count, 2);

    // Server broadcasts updated snapshot with restored tab t2, then unicasts TabReopened ONLY to requester.
    let snap2 = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
        tabs: vec![make_tab("t1", "ws1", "shell"), make_tab("t2", "ws1", "restored")],
        tab_sizes: BTreeMap::new(),
        active_workspace_id: Some("ws1".to_string()),
        closed_tab_count: 1,
    })
    .unwrap();
    let _ = requester.handle_server_frame(snap2.clone()).unwrap();
    let _ = other_win.handle_server_frame(snap2).unwrap();

    let eff = requester
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::TabReopened {
                workspace_id: "ws1".to_string(),
                tab_id: "t2".to_string(),
                closed_tab_count: 1,
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(requester.viewed_tab_id.as_deref(), Some("t2"));
    assert_eq!(requester.closed_tab_count, 1);
    assert!(eff.outbound.iter().any(|f| matches!(
        f.parse_client_control(),
        Ok(Some(ClientControl::AttachTab { tab_id, .. })) if tab_id == "t2"
    )));
    // Non-requester window keeps focus on t1!
    assert_eq!(other_win.viewed_tab_id.as_deref(), Some("t1"));
}

#[test]
fn test_confirm_close_tab_structured_rows_and_auto_dismiss_when_tab_vanishes() {
    use dorat_client::ModalAction;
    use dorat_core::config::ConfirmCloseTabMode;
    use dorat_core::workspace::{PaneRuntimeStatus, ShellState, tab_close_guard_info};

    let mut tab = make_tab("t1", "ws1", "claude");
    tab.cwd = Some("/Users/dev/project".to_string());
    tab.agent_status = TabAgentStatus::Working;
    tab.runtime_status = PaneRuntimeStatus {
        shell_state: ShellState::Running,
        foreground_process: Some("cargo".to_string()),
        foreground_is_child: true,
        active_agent_name: Some("Claude Code".to_string()),
        ..PaneRuntimeStatus::default()
    };

    let guard = tab_close_guard_info(&tab, ConfirmCloseTabMode::RunningProcess)
        .expect("working agent + child process must trigger guard");
    assert_eq!(
        guard.active_agent,
        Some(("Claude Code".to_string(), TabAgentStatus::Working))
    );
    assert_eq!(guard.program_name.as_deref(), Some("cargo"));
    assert_eq!(guard.cwd.as_deref(), Some("/Users/dev/project"));

    let cfg = Config {
        language: dorat_core::i18n::LanguagePreference::Fixed(dorat_core::i18n::Language::En),
        confirm_close_tab: ConfirmCloseTabMode::RunningProcess,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![tab.clone()],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let _ = view.execute(WindowCommand::CloseTab(Some("t1".to_string())));
    let layout = view
        .build_scene(PlatformChrome::MacOs, 800.0, 600.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .expect("ConfirmCloseTab layout");

    let all_text: String = layout
        .static_labels
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Claude Code"), "expected Coding Agent row: {all_text}");
    assert!(all_text.contains("cargo"), "expected Program row: {all_text}");
    assert!(
        all_text.contains("/Users/dev/project"),
        "expected Directory row: {all_text}"
    );
    assert!(layout
        .static_buttons
        .iter()
        .any(|b| b.target == ModalAction::CloseTabConfirm("t1".to_string()) && b.danger));
    assert!(layout
        .static_buttons
        .iter()
        .any(|b| b.target == ModalAction::CloseTabCancel));

    // When a subsequent StateSnapshot omits `t1`, the modal auto-dismisses cleanly.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![tab.clone()],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.execute(WindowCommand::CloseTab(Some("t1".to_string())));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some()
    );
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &[])],
            tabs: vec![],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 1,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_none()
    );
}

#[test]
fn cursor_breathing_alpha_saver_downgrade_and_zero_idle_timers() {
    use dorat_client::{cursor_alpha_at, effective_cursor_step_ms};
    use dorat_core::config::CursorBlinkMode;
    use dorat_core::power::PowerTier;

    // 1. Pure alpha & step math.
    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 0) - 1.0).abs() < 1e-4);
    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 800) - 0.20).abs() < 1e-4);
    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 1600) - 1.0).abs() < 1e-4);
    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 0) - 1.0).abs() < 1e-4);
    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 600) - 0.0).abs() < 1e-4);
    assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Full), Some(33));
    assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Reduced), Some(50));
    assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Saver), Some(600));
    assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Off, PowerTier::Full), None);

    // 2. Zero idle timers when Off, unfocused, modal open, popover open (P2-2), or DECTCEM hidden.
    let cfg = Config {
        cursor_blink: CursorBlinkMode::Off,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let now = Instant::now();
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"hello"),
    })
    .unwrap();

    // Off => zero timers
    assert_eq!(view.next_animation_delay_ms_at(now), None);
    assert_eq!(view.status_anim_signature_at(now), 0);

    // Enable Breathing while focused => active timer & non-zero signature
    let mut cfg2 = view.local_config.clone();
    cfg2.cursor_blink = CursorBlinkMode::Breathing;
    view.update_local_config(cfg2);
    assert!(view.next_animation_delay_ms_at(now).is_some());
    assert_ne!(view.status_anim_signature_at(now), 0);

    // Unfocused => zero timers, static hollow block cursor
    view.focused = false;
    assert_eq!(view.next_animation_delay_ms_at(now), None);
    assert_eq!(view.status_anim_signature_at(now), 0);
    let unfocused_scene = view
        .build_scene_at(PlatformChrome::MacOs, 800.0, 600.0, 8.0, 16.0, None, now)
        .unwrap();
    assert_eq!(unfocused_scene.terminal_overlay_quads.len(), 4);

    // Popover open (P2-2) => pauses blink
    view.focused = true;
    let _ = view.execute(WindowCommand::ToggleSshPopover);
    assert_eq!(view.next_animation_delay_ms_at(now), None);
    assert_eq!(view.status_anim_signature_at(now), 0);

    // Modal open => pauses blink (mutual exclusion automatically closes popover)
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert_eq!(view.next_animation_delay_ms_at(now), None);
    assert_eq!(view.status_anim_signature_at(now), 0);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::Close));

    // DECTCEM hidden cursor (\x1b[?25l) => pauses blink
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[?25l"),
    })
    .unwrap();
    assert_eq!(view.next_animation_delay_ms_at(now), None);
    assert_eq!(view.status_anim_signature_at(now), 0);
}

#[test]
fn power_tier_saver_doubles_status_anim_interval() {
    use dorat_core::power::PowerTier;

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let mut tab = make_tab("t1", "ws1", "codex");
    tab.agent_status = TabAgentStatus::Working;
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![tab],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(view.active_animation_interval_ms(), Some(125));
    assert!(view.set_power_tier(PowerTier::Saver));
    assert_eq!(view.active_animation_interval_ms(), Some(250));
}

#[test]
fn smooth_scroll_overscan_clip_dirty_threshold_and_hard_clamp() {
    let cfg = Config {
        smooth_scroll: true,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // Populate 40 lines into a 25-row terminal so scrollback has 15+ lines.
    let mut lines = String::new();
    for i in 0..40 {
        lines.push_str(&format!("line-{i:02}\r\n"));
    }
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from(lines),
    })
    .unwrap();

    // 1. Sub-threshold 0.20px does not bump dirty_gen; +0.10px crosses 0.25px and bumps.
    let gen0 = view.dirty_gen();
    assert!(!view.on_scroll_px(0.20, 16.0));
    assert_eq!(view.dirty_gen(), gen0);
    assert!(view.on_scroll_px(0.10, 16.0));
    assert!(view.dirty_gen() > gen0);

    // 2. Scroll to +8.0px (half row): terminal_clip_rect set and grid.scroll_offset_px == 8.0.
    assert!(view.on_scroll_px(7.70, 16.0));
    let scene = view
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            800.0,
            600.0,
            1.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    assert_eq!(scene.terminal_clip_rect, Some(scene.chrome.terminal_viewport));
    assert!((scene.terminal_snapped_grid.scroll_offset_px - 8.0).abs() < 1e-4);

    // 3. Full row (+8.0px more -> 16.0px): steps VT viewport up 1 row and wraps remainder to 0.0.
    assert!(view.on_scroll_px(8.0, 16.0));
    assert!((view.active_scroll_offset_px()).abs() < 1e-4);

    // 4. Key input snaps back to bottom and clears sub-row offset.
    assert!(view.on_scroll_px(6.0, 16.0));
    assert!((view.active_scroll_offset_px() - 6.0).abs() < 1e-4);
    let _ = view.encode_key_at(
        KeyInput {
            action: KeyAction::Press,
            key: 20, // GHOSTTY_KEY_A
            mods: Mods::default(),
            consumed_mods: Mods::default(),
            composing: false,
            utf8: "a".to_string(),
            unshifted_codepoint: 'a' as u32,
        },
        Instant::now(),
    );
    assert!((view.active_scroll_offset_px()).abs() < 1e-4);

    // 5. At bottom, scrolling down (-10px) hard-clamps to 0.0.
    assert!(!view.on_scroll_px(-10.0, 16.0));
    assert!((view.active_scroll_offset_px()).abs() < 1e-4);

    // 6. Entering alt-screen disables smooth scroll and zeroes offset.
    assert!(view.on_scroll_px(6.0, 16.0));
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[?1049h"),
    })
    .unwrap();
    assert!((view.active_scroll_offset_px()).abs() < 1e-4);
    assert!(view.is_active_mouse_or_alt_screen());
    assert!(!view.on_scroll_px(6.0, 16.0));
}

#[test]
fn render_key_tracks_scroll_offset_quarter_pixel_buckets() {
    use dorat_client::RenderKey;

    let k0 = RenderKey::new(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        2.0,
        8.0,
        16.0,
        7.5,
        15.5,
        0,
        None,
        1,
        0,
        0.0,
    );
    let k_tiny = RenderKey::new(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        2.0,
        8.0,
        16.0,
        7.5,
        15.5,
        0,
        None,
        1,
        0,
        0.10,
    );
    let k_step = RenderKey::new(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        2.0,
        8.0,
        16.0,
        7.5,
        15.5,
        0,
        None,
        1,
        0,
        0.30,
    );
    assert_eq!(k0, k_tiny, "0.10px delta stays in same 0.25px bucket");
    assert_ne!(k0, k_step, "0.30px delta advances scroll_offset_q bucket");
}

#[test]
fn test_render_scene_hover_bg_double_underline_and_wide_selection_guard() {
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let default_fg = dorat_vt::Rgb::new(220, 220, 220);
    let default_bg = dorat_vt::Rgb::new(24, 24, 32);

    // Row 0: SGR-underlined filename "a.rs" (cols 0..4) + wide CJK char "中" at cols 4..6
    // with ONLY the wide head cell marked selected=true (tail selected=false) to test guard!
    let ul_flags = dorat_vt::CellFlags {
        underline: dorat_vt::UnderlineStyle::Single,
        ..dorat_vt::CellFlags::default()
    };
    let head_sel_flags = dorat_vt::CellFlags {
        selected: true,
        ..dorat_vt::CellFlags::default()
    };
    let tail_unsel_flags = dorat_vt::CellFlags::default();

    let cells = vec![
        make_synth_cell(&['a'], 1, default_fg, None, ul_flags),
        make_synth_cell(&['.'], 1, default_fg, None, ul_flags),
        make_synth_cell(&['r'], 1, default_fg, None, ul_flags),
        make_synth_cell(&['s'], 1, default_fg, None, ul_flags),
        make_synth_cell(&['中'], 2, default_fg, None, head_sel_flags),
        make_synth_cell(&[], 0, default_fg, None, tail_unsel_flags),
    ];
    let frame = make_synth_frame(
        6,
        vec![dorat_vt::RenderRow {
            y: 0,
            dirty: true,
            cells,
        }],
        hidden_cursor(),
        default_fg,
        default_bg,
    );

    let mut chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        Config::default().ui_font_size,
    );
    chrome.hovered_url_spans = vec![CellSpan {
        row: 0,
        col_start: 0,
        col_end: 4,
    }];
    chrome.hovered_url_clickable = true;

    let scene = build_scene_with_opts(
        Some(&frame),
        chrome,
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        true,
        None,
        0,
        SceneRenderOpts::default(),
    );

    // 1. Wide-char selection guard: BOTH head (col 4) and tail spacer (col 5) must emit full-cell
    //    selection bg quads (filter by cell height `20.0` to exclude 1px SGR underline quads on cols 0..4).
    let opaque_bgs: Vec<_> = scene
        .bg_quads
        .iter()
        .filter(|q| (q.color[3] - 1.0).abs() < 1e-4 && (q.h - 20.0).abs() < 1e-4)
        .collect();
    assert_eq!(
        opaque_bgs.len(),
        2,
        "defensive wide-char guard must emit selection bg for BOTH head and spacer_tail"
    );
    assert!((opaque_bgs[0].x + opaque_bgs[0].w - opaque_bgs[1].x).abs() < 1e-4);

    // 2. Layer 1 hover highlight: translucent accent pill quad in bg_quads covering cols 0..4.
    let pill = scene
        .bg_quads
        .iter()
        .find(|q| q.color[3] < 0.5 && q.color[3] > 0.1)
        .expect("hover translucent bg pill");
    assert!((pill.w - 40.0).abs() < 1e-4);

    // 3. Layer 2 hover foreground boost: hovered glyph color shifted away from plain default_fg.
    let a_glyph = scene
        .glyphs
        .iter()
        .find(|g| g.grapheme.as_slice() == ['a'])
        .expect("hovered 'a' glyph");
    assert_ne!(
        a_glyph.color,
        Rgb::new(220, 220, 220).to_f32_rgba(1.0),
        "hovered link foreground should be boosted toward accent"
    );

    // 4. Layer 3 double-line accent underline upgrade for already SGR-underlined span!
    assert_eq!(
        scene.terminal_overlay_quads.len(),
        2,
        "hovering an already SGR-underlined span must emit a 2-line double accent underline"
    );
    assert!((scene.terminal_overlay_quads[0].w - 40.0).abs() < 1e-4);
    assert!((scene.terminal_overlay_quads[1].w - 40.0).abs() < 1e-4);
    assert!(
        scene.terminal_overlay_quads[1].y < scene.terminal_overlay_quads[0].y,
        "second underline must sit above the primary underline"
    );
}

#[test]
fn test_subrow_smooth_scroll_aligns_url_hover_and_selection_hit_test() {
    let cfg = Config {
        smooth_scroll: true,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // Populate 35 lines into a 25-row terminal so scrollback exists; put a URL comfortably inside
    // the visible viewport (around row 4, well away from row 0).
    let mut lines = String::new();
    for i in 0..35 {
        if i == 15 {
            lines.push_str("https://dorat.example/subrow-hit\r\n");
        } else {
            lines.push_str(&format!("plain-row-{i:02}\r\n"));
        }
    }
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from(lines),
    })
    .unwrap();

    let is_target_url = |m: Option<&dorat_client::ContentMatch>| {
        matches!(
            m.map(|cm| &cm.action),
            Some(dorat_client::ContentAction::OpenUrl { url, .. })
                if url == "https://dorat.example/subrow-hit"
        )
    };
    let make_motion = |x_px: f32, y_px: f32| MouseInput {
        action: MouseAction::Motion,
        button: None,
        mods: Mods::default(),
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: false,
    };

    // Find which viewport row holds the URL before smooth scroll (cell_h = 16px).
    let mut url_row = None;
    for r in 0..25u16 {
        let _ = view.encode_mouse_with_effects(
            make_motion(20.0, f32::from(r) * 16.0 + 4.0),
            (640.0, 400.0),
            (8.0, 16.0),
        );
        if is_target_url(view.hovered_url()) {
            url_row = Some(r);
            break;
        }
    }
    let url_row = url_row.expect("URL must be visible on a viewport row");
    assert!(
        url_row >= 1,
        "URL should sit on row >= 1 for clean sub-row shift test"
    );

    // Shift rendered rows DOWN by +10px via smooth scroll (row `url_row` now renders at
    // `[url_row*16 + 10, url_row*16 + 26)`). Pointing at `url_row*16 + 22` (which without the
    // sub-row correction would land in `url_row + 1`!) must STILL hit the URL on `url_row`.
    assert!(view.on_scroll_px(10.0, 16.0));
    let _ = view.encode_mouse_with_effects(
        make_motion(20.0, f32::from(url_row) * 16.0 + 22.0),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        is_target_url(view.hovered_url()),
        "hover hit-test must compensate for +10px sub-row smooth scroll shift"
    );

    // Pointing at `url_row*16 + 4` (above the shifted row, visually over `url_row - 1`) must NOT
    // hit the URL!
    let _ = view.encode_mouse_with_effects(
        make_motion(20.0, f32::from(url_row) * 16.0 + 4.0),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        view.hovered_url().is_none(),
        "hovering above the shifted URL row must hit the visually adjacent row instead"
    );
}

#[test]
fn test_subrow_overscan_strip_does_not_hit_clamped_row0_url_and_decomposed_grapheme_path() {
    // 1. P3-02: URL on row 0 shifted DOWN by +10px renders at y=[10, 26). Hovering the top
    //    overscan strip y=[0, 10) (where row -1 is visually drawn) must NOT falsely hit row 0!
    let cfg = Config {
        smooth_scroll: true,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let mut lines = String::new();
    for i in 0..30 {
        if i == 6 {
            lines.push_str("https://dorat.example/row0-edge\r\n");
        } else {
            lines.push_str(&format!("filler-{i:02}\r\n"));
        }
    }
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from(lines),
    })
    .unwrap();

    let make_motion = |x_px: f32, y_px: f32| MouseInput {
        action: MouseAction::Motion,
        button: None,
        mods: Mods::default(),
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: false,
    };

    // Confirm URL sits on viewport row 0 before smooth scroll.
    let _ = view.encode_mouse_with_effects(make_motion(20.0, 4.0), (640.0, 400.0), (8.0, 16.0));
    assert!(matches!(
        view.hovered_url().map(|m| &m.action),
        Some(dorat_client::ContentAction::OpenUrl { url, .. })
            if url == "https://dorat.example/row0-edge"
    ));

    // Shift down +10px: y=4.0 is now inside the top overscan strip (adjusted_y = -6.0 < 0).
    assert!(view.on_scroll_px(10.0, 16.0));
    let _ = view.encode_mouse_with_effects(make_motion(20.0, 4.0), (640.0, 400.0), (8.0, 16.0));
    assert!(
        view.hovered_url().is_none(),
        "P3-02: hovering top overscan strip must NOT falsely hit clamped main-viewport row 0 URL"
    );

    // Hovering y=14.0 (adjusted_y = 4.0 -> row 0) MUST still hit row 0's URL cleanly!
    let _ = view.encode_mouse_with_effects(make_motion(20.0, 14.0), (640.0, 400.0), (8.0, 16.0));
    assert!(matches!(
        view.hovered_url().map(|m| &m.action),
        Some(dorat_client::ContentAction::OpenUrl { url, .. })
            if url == "https://dorat.example/row0-edge"
    ));

    // 2. P3-01: Decomposed combining-mark grapheme in an underlined relative filename (`cafe\u{0301}.rs`)
    //    must preserve the combining acute accent through `viewport_row_cells` -> `content_processor`.
    let tmp = std::env::temp_dir().join(format!(
        "dorat-p3-01-grapheme-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let decomposed_name = "cafe\u{0301}.rs";
    let expected_path = tmp.join(decomposed_name);
    std::fs::write(&expected_path, b"fn main() {}\n").unwrap();

    let mut term = dorat_vt::Terminal::new(
        dorat_vt::TerminalConfig {
            cols: 80,
            rows: 5,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    term.vt_write(format!("\x1b[4m{decomposed_name}\x1b[0m").as_bytes());
    let row_cells = term.viewport_row_cells(0);
    assert!(
        row_cells.iter().any(|c| c.grapheme.as_deref() == Some("e\u{0301}")),
        "P3-01: viewport_row_cells must extract combining grapheme via ghostty_grid_ref_graphemes"
    );

    let mut cache = dorat_client::LogicalLineCache::default();
    let cwd_str = tmp.to_string_lossy().into_owned();
    let m = dorat_client::match_at_with_context(
        &term,
        &mut cache,
        "t1",
        1,
        1,
        0,
        dorat_client::LocalFileContext {
            cwd: Some(&cwd_str),
            allow_local_files: true,
        },
    );
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        matches!(
            m.as_ref().map(|cm| &cm.action),
            Some(dorat_client::ContentAction::OpenLocalFile { path, .. })
                if path.file_name().and_then(|n| n.to_str()) == Some(decomposed_name)
        ),
        "P3-01: decomposed Unicode filename must resolve intact; got: {m:?}"
    );
}

#[test]
fn smooth_scroll_tab_switch_pty_clear_and_discrete_wheel_never_leave_bottom_gap() {
    let cfg = Config {
        smooth_scroll: true,
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let mut t2 = make_tab("t2", "ws1", "exited");
    t2.exit_state = TabExitState::ExitedAbnormal {
        code: 1,
        signal: None,
    };
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "agy"), t2],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(!view.tab_has_exit_banner("t1"));
    assert!(view.tab_has_exit_banner("t2"));

    let mut lines = String::new();
    for i in 0..60 {
        lines.push_str(&format!("agy-line-{i:02}\r\n"));
    }
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from(lines),
    })
    .unwrap();

    // 1. Discrete mouse-wheel scroll UP then DOWN by 3 rows must settle cleanly at 0.0px
    //    (previously tail <0.5px was dropped, leaving scroll_offset_px stuck near -cell_h_px).
    let cell_h_px = 31.0;
    let mut now = Instant::now();
    assert!(view.on_scroll_wheel_smooth(3.0 * cell_h_px, cell_h_px, now));
    for _ in 0..40 {
        now += Duration::from_millis(16);
        let _ = view.tick_smooth_scroll_at(now);
    }
    assert!(
        view.active_scroll_offset_px().abs() < 1e-4,
        "wheel up easing must settle on integer row; got {}",
        view.active_scroll_offset_px()
    );
    assert!(view.on_scroll_wheel_smooth(-3.0 * cell_h_px, cell_h_px, now));
    for _ in 0..40 {
        now += Duration::from_millis(16);
        let _ = view.tick_smooth_scroll_at(now);
    }
    assert!(
        view.active_scroll_offset_px().abs() < 1e-4,
        "wheel down easing to bottom must settle at 0.0px; got {}",
        view.active_scroll_offset_px()
    );

    // 2. Scroll up 1 row, scroll partially down (-20px), then clear scrollback via CSI 3 J
    //    (e.g. coding agent TUI redraw): scroll_offset_px must immediately clamp to 0.0px so
    //    the viewport is never shifted upward leaving a bottom blank gap.
    assert!(view.on_scroll_px(cell_h_px, cell_h_px));
    assert!(view.on_scroll_px(-20.0, cell_h_px));
    assert!((view.active_scroll_offset_px() + 20.0).abs() < 1e-4);
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[3J"),
    })
    .unwrap();
    assert!(
        view.active_scroll_offset_px().abs() < 1e-4,
        "CSI 3 J must clear negative scroll_offset_px; got {}",
        view.active_scroll_offset_px()
    );
    let scene = view
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            960.0,
            600.0,
            2.0,
            8.0,
            15.5,
            None,
            now,
        )
        .unwrap();
    assert_eq!(scene.terminal_snapped_grid.scroll_offset_px, 0.0);

    // 3. Re-populate scrollback, leave an active wheel impulse mid-flight, switch to t2 and back
    //    to t1: tab switch must clear stale sub-row offset and frozen easing timers cleanly.
    let mut more = String::new();
    for i in 0..50 {
        more.push_str(&format!("agy-more-{i:02}\r\n"));
    }
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 3,
        data: Bytes::from(more),
    })
    .unwrap();
    assert!(view.on_scroll_px(cell_h_px, cell_h_px));
    assert!(view.on_scroll_wheel_smooth(-20.0, cell_h_px, now));
    assert!(view.active_scroll_offset_px() < 0.0);
    let _ = view.select_tab("t2".to_string());
    let _ = view.select_tab("t1".to_string());
    assert!(
        view.active_scroll_offset_px().abs() < 1e-4,
        "switching tabs must clear residual scroll_offset_px; got {}",
        view.active_scroll_offset_px()
    );
    now += Duration::from_secs(60);
    assert!(
        !view.tick_smooth_scroll_at(now),
        "returning to a tab must not jump from a stale frozen wheel easing timer"
    );
}

#[test]
fn test_viewport_geometry_dpi_matrix_inverse_of_min_window_size() {
    let metrics = TopBarMetrics::for_ui_font_size(13.0, false);
    for &dpi_scale in &[1.0_f32, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
        for &(cell_w_pt, cell_h_pt) in &[(8.0_f32, 16.0_f32), (8.5, 17.5), (10.0, 21.0)] {
            for &has_exit_banner in &[false, true] {
                let (min_w_pt, min_h_pt) =
                    min_desktop_window_size(metrics, cell_w_pt, cell_h_pt, has_exit_banner);
                let exact = ViewportGeometry {
                    window_size_pt: (min_w_pt, min_h_pt),
                    cell_size_pt: (cell_w_pt, cell_h_pt),
                    dpi_scale,
                };
                assert_eq!(
                    exact.terminal_viewport_pt(metrics, has_exit_banner),
                    (80.0 * cell_w_pt, 25.0 * cell_h_pt),
                    "terminal_viewport_pt must invert min_desktop_window_size at {dpi_scale}x"
                );
                assert_eq!(
                    exact.desktop_grid_size(metrics, has_exit_banner),
                    (80, 25),
                    "desktop_grid_size must invert min_desktop_window_size at {dpi_scale}x"
                );

                // Smaller-than-minimum windows still clamp to the 80x25 unscaled floor.
                let undersized = ViewportGeometry {
                    window_size_pt: (min_w_pt - cell_w_pt * 3.0, min_h_pt - cell_h_pt * 2.0),
                    cell_size_pt: (cell_w_pt, cell_h_pt),
                    dpi_scale,
                };
                assert_eq!(
                    undersized.desktop_grid_size(metrics, has_exit_banner),
                    (80, 25),
                    "80x25 floor must hold below min window size at {dpi_scale}x"
                );

                // Windows physical-px ceil-rounded minimum also yields exactly 80x25.
                let win_min_w_pt = (min_w_pt * dpi_scale).ceil() / dpi_scale;
                let win_min_h_pt = (min_h_pt * dpi_scale).ceil() / dpi_scale;
                let rounded = ViewportGeometry {
                    window_size_pt: (win_min_w_pt, win_min_h_pt),
                    cell_size_pt: (cell_w_pt, cell_h_pt),
                    dpi_scale,
                };
                assert_eq!(
                    rounded.desktop_grid_size(metrics, has_exit_banner),
                    (80, 25),
                    "DPI-rounded minimum must yield 80x25 at {dpi_scale}x"
                );
            }
        }
    }
}

#[test]
fn test_viewport_geometry_exit_banner_transition_matrix_without_row_wobble() {
    for &(platform, dpi_scale) in &[
        (PlatformChrome::MacOs, 1.0_f32),
        (PlatformChrome::Windows, 1.5_f32),
    ] {
        let cfg = Config {
            ui_font_size: 13.0,
            ..Config::default()
        };
        let is_macos = platform == PlatformChrome::MacOs;
        let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, is_macos, None);
        let mut exited = make_tab("t_exited", "ws1", "exited");
        exited.exit_state = TabExitState::ExitedAbnormal {
            code: 1,
            signal: None,
        };
        let live = make_tab("t_live", "ws1", "agy");
        let ws2_live = make_tab("t_ws2", "ws2", "ws2-agy");
        let mut ws2_exited = make_tab("t_ws2_exited", "ws2", "ws2-exited");
        ws2_exited.exit_state = TabExitState::ExitedAbnormal {
            code: 2,
            signal: None,
        };
        let mut ws2 = make_workspace("ws2", Some("Other"), &["t_ws2", "t_ws2_exited"]);
        ws2.last_active_tab_id = Some("t_ws2_exited".to_string());

        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Work"), &["t_live", "t_exited"]), ws2.clone()],
                tabs: vec![live.clone(), exited.clone(), ws2_live.clone(), ws2_exited.clone()],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 1,
            })
            .unwrap(),
        )
        .unwrap();

        let metrics = TopBarMetrics::for_ui_font_size(13.0, is_macos);
        let cell_pt = (13.0_f32, 29.5_f32);
        let vp_h_full = 30.0 * cell_pt.1 + 5.0;
        let win_h_pt = vp_h_full
            + metrics.height_pt
            + TERMINAL_TOP_PADDING_PT
            + TERMINAL_BOTTOM_PADDING_PT;
        let geom = ViewportGeometry {
            window_size_pt: (1650.0 + TERMINAL_SIDE_PADDING_PT * 2.0, win_h_pt),
            cell_size_pt: cell_pt,
            dpi_scale,
        };
        assert_eq!(geom.desktop_grid_size(metrics, false), (126, 30));
        assert_eq!(geom.desktop_grid_size(metrics, true), (126, 29));
        let expected_cw = (cell_pt.0 * dpi_scale).round().max(1.0) as u32;
        let expected_ch = (cell_pt.1 * dpi_scale).round().max(1.0) as u32;

        view.set_viewport_geometry(geom);
        let full_vp_px = (1650.0 * dpi_scale, vp_h_full * dpi_scale);
        let cell_px = (cell_pt.0 * dpi_scale, cell_pt.1 * dpi_scale);
        let _ = view.on_focus_change(true, full_vp_px, cell_px);

        let attach_info = |frames: &[WireFrame], target: &str| {
            frames.iter().find_map(|f| match f.parse_client_control().ok()? {
                Some(ClientControl::AttachTab {
                    tab_id,
                    rows,
                    cell_w_px,
                    cell_h_px,
                    ..
                }) if tab_id == target => Some((rows, cell_w_px, cell_h_px)),
                _ => None,
            })
        };

        // tab: live -> exited (29) -> live (30)
        assert_eq!(
            attach_info(&view.select_tab("t_exited".to_string()), "t_exited"),
            Some((Some(29), Some(expected_cw), Some(expected_ch)))
        );
        assert!(view.active_tab_has_exit_banner());
        assert_eq!(
            attach_info(&view.select_tab("t_live".to_string()), "t_live"),
            Some((Some(30), Some(expected_cw), Some(expected_ch)))
        );
        assert!(!view.active_tab_has_exit_banner());

        // workspace: ws1(live, 30) -> ws2(target exited, 29) -> ws1(live, 30)
        assert_eq!(
            attach_info(&view.select_workspace("ws2".to_string()), "t_ws2_exited"),
            Some((Some(29), Some(expected_cw), Some(expected_ch)))
        );
        assert_eq!(
            attach_info(&view.select_workspace("ws1".to_string()), "t_live"),
            Some((Some(30), Some(expected_cw), Some(expected_ch)))
        );

        // reopen from exited tab (29) -> fresh live tab attaches at 30 rows
        let _ = view.select_tab("t_exited".to_string());
        let reopened = make_tab("t_reopened", "ws1", "reopened");
        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![
                    make_workspace("ws1", Some("Work"), &["t_live", "t_exited", "t_reopened"]),
                    ws2.clone(),
                ],
                tabs: vec![live.clone(), exited.clone(), reopened, ws2_live.clone(), ws2_exited.clone()],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
        let reopen_eff = view
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::TabReopened {
                    workspace_id: "ws1".to_string(),
                    tab_id: "t_reopened".to_string(),
                    closed_tab_count: 0,
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            attach_info(&reopen_eff.outbound, "t_reopened"),
            Some((Some(30), Some(expected_cw), Some(expected_ch)))
        );

        // exit + restart via StateSnapshot transitions: live (30) -> exited (29) -> restarted (30)
        let mut exited_live = live.clone();
        exited_live.exit_state = TabExitState::ExitedAbnormal {
            code: 9,
            signal: None,
        };
        let _ = view.select_tab("t_live".to_string());
        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Work"), &["t_live", "t_exited"]), ws2.clone()],
                tabs: vec![exited_live, exited.clone(), ws2_live.clone(), ws2_exited.clone()],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(view.active_tab_has_exit_banner());
        let fit_exited = view.manual_fit();
        let exited_fit_rows = fit_exited.iter().find_map(|f| match f.parse_client_control().ok()? {
            Some(ClientControl::ResizeTab { rows, .. }) => Some(rows),
            _ => None,
        });
        assert_eq!(exited_fit_rows, Some(29));
        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Work"), &["t_live", "t_exited"]), ws2],
                tabs: vec![live.clone(), exited.clone(), ws2_live, ws2_exited],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(!view.active_tab_has_exit_banner());
        let fit_restarted = view.manual_fit();
        let restarted_fit_rows = fit_restarted.iter().find_map(|f| match f.parse_client_control().ok()? {
            Some(ClientControl::ResizeTab { rows, .. }) => Some(rows),
            _ => None,
        });
        assert_eq!(restarted_fit_rows, Some(30));

        // close exited tab fallback -> live tab attaches at 30 rows
        let _ = view.select_tab("t_exited".to_string());
        let close_eff = view
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::StateSnapshot {
                    workspaces: vec![make_workspace("ws1", Some("Work"), &["t_live"])],
                    tabs: vec![live],
                    tab_sizes: BTreeMap::new(),
                    active_workspace_id: Some("ws1".to_string()),
                    closed_tab_count: 1,
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            attach_info(&close_eff.outbound, "t_live"),
            Some((Some(30), Some(expected_cw), Some(expected_ch)))
        );

        // build_scene_at_scaled never clobbers viewport_geometry
        let before_geom = view.viewport_geometry();
        let _ = view
            .build_scene_at_scaled(platform, 1200.0, 800.0, 2.0, 8.0, 16.0, None, Instant::now())
            .unwrap();
        assert_eq!(view.viewport_geometry(), before_geom);
    }
}

fn exited_banner_view(config: Config, geom: ViewportGeometry) -> WindowSessionView {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, config, false, None);
    let mut exited = make_tab("t_exited", "ws1", "exited");
    exited.exit_state = TabExitState::ExitedAbnormal {
        code: 1,
        signal: None,
    };
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Work"), &["t_exited"])],
                tabs: vec![exited],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    assert!(view.active_tab_has_exit_banner());
    view.set_viewport_geometry(geom);
    view
}

fn banner_test_geometry(dpi_scale: f32) -> ViewportGeometry {
    let metrics = TopBarMetrics::for_ui_font_size(13.0, false);
    let cell_pt = (13.0_f32, 29.5_f32);
    let vp_h_full = 30.0 * cell_pt.1 + 5.0;
    let geom = ViewportGeometry {
        window_size_pt: (
            1650.0 + TERMINAL_SIDE_PADDING_PT * 2.0,
            vp_h_full + metrics.height_pt + TERMINAL_TOP_PADDING_PT + TERMINAL_BOTTOM_PADDING_PT,
        ),
        cell_size_pt: cell_pt,
        dpi_scale,
    };
    assert_eq!(geom.desktop_grid_size(metrics, false).1, 30);
    assert_eq!(geom.desktop_grid_size(metrics, true).1, 29);
    geom
}

#[test]
fn regression_stale_banner_windows_plus_button_creates_unbannered_grid() {
    let mut view = exited_banner_view(Config::default(), banner_test_geometry(1.5));
    assert!(view.begin_new_tab_press_at(Instant::now()));
    let (handled, eff) = view.end_new_tab_press(HitTarget::NewTabButton);
    assert!(handled);
    assert!(eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab { rows: Some(30), .. })
    )));
}

#[test]
fn regression_stale_banner_tab_context_menu_new_creates_unbannered_grid() {
    let mut view = exited_banner_view(Config::default(), banner_test_geometry(1.5));
    assert!(view.open_tab_context_menu("t_exited", 100.0, 20.0));
    let eff = view.handle_hit_target(HitTarget::ContextMenuItem(
        dorat_client::ContextMenuAction::TabNew,
    ));
    assert!(eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab { rows: Some(30), .. })
    )));
}

#[test]
fn regression_stale_banner_ssh_quick_connect_creates_unbannered_grid() {
    let mut cfg = Config::default();
    cfg.ssh_hosts.push(dorat_core::config::SshHostConfig {
        title: "Prod".to_string(),
        command: "ssh prod".to_string(),
    });
    let mut view = exited_banner_view(cfg, banner_test_geometry(1.5));
    let eff = view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::ConnectSshHost(0)));
    assert!(eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab {
            rows: Some(30),
            initial_command: Some(ref cmd),
            ..
        }) if cmd == "ssh prod"
    )));
}

#[test]
fn regression_stale_banner_programmatic_create_tab_and_workspace_unbannered_grid() {
    let mut view = exited_banner_view(Config::default(), banner_test_geometry(1.5));
    let tab_eff = view.execute(WindowCommand::NewTab {
        source_tab_id: None,
        custom_title: None,
        initial_command: None,
    });
    let ws_eff = view.execute(WindowCommand::CreateWorkspace);
    assert!(tab_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateTab { rows: Some(30), .. })
    )));
    assert!(ws_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CreateWorkspace { rows: Some(30), .. })
    )));
}

#[test]
fn regression_stale_banner_windows_hidpi_modal_page_scroll_uses_logical_center() {
    let mut view = exited_banner_view(
        Config::default(),
        ViewportGeometry {
            window_size_pt: (900.0, 560.0),
            cell_size_pt: (8.0, 16.0),
            dpi_scale: 2.0,
        },
    );
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    let before = view
        .build_scene_at_scaled(
            PlatformChrome::Windows,
            900.0,
            560.0,
            2.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    let scroll_before = before.chrome.modal.as_ref().map(|m| m.scroll_y).unwrap_or(0.0);
    let (outcome, _) = view.handle_key_down(KeyDownInput {
        mods: dorat_core::keybindings::KeyMods::NONE,
        key: Some(dorat_core::keybindings::KeyCode::PageDown),
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(outcome, KeyOutcome::Consumed);
    let after = view
        .build_scene_at_scaled(
            PlatformChrome::Windows,
            900.0,
            560.0,
            2.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    let scroll_after = after.chrome.modal.as_ref().map(|m| m.scroll_y).unwrap_or(0.0);
    assert!(
        scroll_after > scroll_before,
        "Windows 2.0x HiDPI PageDown must scroll centered modal (before={scroll_before}, after={scroll_after})"
    );
}

#[test]
fn test_settings_save_emits_commit_config_without_config_changed_until_commit_succeeds() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, english_config(), true, None);
    let initial_size = view.local_config.font_size;
    let eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FontSizeIncrease));
    assert!(
        !eff.actions
            .iter()
            .any(|a| matches!(a, ClientAction::ConfigChanged(_))),
        "save must not emit ConfigChanged before off-lock disk commit completes"
    );
    assert_eq!(view.local_config.font_size, initial_size);
    let commit = eff
        .runtime_ops
        .into_iter()
        .find_map(|op| match op {
            RuntimeOp::CommitConfig(c) => Some(*c),
            _ => None,
        })
        .expect("save must emit RuntimeOp::CommitConfig");

    // Failed write leaves config untouched and never emits ConfigChanged.
    let fail_eff = view.complete_config_commit(
        commit.clone(),
        Err(dorat_core::config::ConfigWriteError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "read-only disk",
        ))),
    );
    assert!(
        !fail_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::ConfigChanged(_)))
    );
    assert_eq!(view.local_config.font_size, initial_size);
    assert!(
        view.status_message
            .as_deref()
            .is_some_and(|m| m.contains("read-only disk"))
    );

    // Succeeded write applies patches and emits ConfigChanged.
    let ok_eff = view.complete_config_commit(commit, Ok(()));
    assert!(
        (view.local_config.font_size - (initial_size + 1.0)).abs() < 0.01
    );
    assert!(ok_eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(c) if (c.font_size - (initial_size + 1.0)).abs() < 0.01
    )));
}

#[test]
fn test_copy_fixed_url_and_remembered_remote_url_emit_runtime_ops_off_lock() {
    let mut cfg = english_config();
    cfg.remote.password = "a-strong-password-123".to_string();
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);

    // CopyFixedUrl emits RuntimeOp::CopyFixedUrl and reconciles via apply_fixed_url_result.
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyFixedUrl));
    assert!(
        eff.runtime_ops
            .iter()
            .any(|op| matches!(op, RuntimeOp::CopyFixedUrl { .. }))
    );
    let ok_eff =
        view.apply_fixed_url_result(FixedUrlResult::Ok("https://fixed.example/#k".to_string()));
    assert!(ok_eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::CopyClipboard(s) if s == "https://fixed.example/#k"
    )));

    // Opening RemoteLogin without a draft emits LoadRememberedRemoteUrl and fills on reply.
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    let open_eff =
        view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenRemoteLoginFromSettings));
    assert!(
        open_eff
            .runtime_ops
            .iter()
            .any(|op| matches!(op, RuntimeOp::LoadRememberedRemoteUrl))
    );
    let _ = view.apply_remembered_remote_url(Some("https://saved.example/#token=abc".to_string()));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.as_ref().unwrap();
    assert!(
        modal
            .static_fields
            .iter()
            .chain(modal.scroll_fields.iter())
            .any(|f| f.field.text == "https://saved.example/#token=abc"),
        "expected remembered URL in RemoteLogin field, got static={:?} scroll={:?}",
        modal.static_fields.iter().map(|f| &f.field.text).collect::<Vec<_>>(),
        modal.scroll_fields.iter().map(|f| &f.field.text).collect::<Vec<_>>(),
    );
}

#[test]
fn test_window_command_parity_across_input_surfaces() {
    let make_view = || {
        let mut cfg = english_config();
        cfg.keybindings = dorat_core::keybindings::KeybindingsConfig::platform_defaults(true);
        let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
        v.is_macos = true;
        let _ = v
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::StateSnapshot {
                    workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
                    tabs: vec![make_tab("t1", "ws1", "Shell")],
                    tab_sizes: BTreeMap::new(),
                    active_workspace_id: Some("ws1".to_string()),
                    closed_tab_count: 0,
                })
                .unwrap(),
            )
            .unwrap();
        v
    };

    // FontSizeIncrease: execute == popover == modal == keybinding
    let mut v1 = make_view();
    let mut v2 = make_view();
    let mut v3 = make_view();
    let mut v4 = make_view();
    let e1 = v1.execute(WindowCommand::FontSizeIncrease);
    let e2 = v2.handle_hit_target(HitTarget::PopoverItem(PopoverAction::FontSizeIncrease));
    let e3 = v3.handle_hit_target(HitTarget::ModalItem(ModalAction::FontSizeIncrease));
    let (o4, e4) = v4.handle_key_down(KeyDownInput {
        mods: dorat_core::keybindings::KeyMods::SUPER,
        key: Some(dorat_core::keybindings::KeyCode::Char('=')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(o4, KeyOutcome::Consumed);
    for e in [&e1, &e2, &e3, &e4] {
        assert_eq!(e.runtime_ops.len(), 1);
        assert!(matches!(e.runtime_ops[0], RuntimeOp::CommitConfig(_)));
    }

    // NewTab: execute == HitTarget::NewTabButton == keybinding (Cmd+T)
    let mut n1 = make_view();
    let mut n2 = make_view();
    let mut n3 = make_view();
    let ne1 = n1.execute(WindowCommand::NewTab {
        source_tab_id: None,
        custom_title: None,
        initial_command: None,
    });
    let ne2 = n2.handle_hit_target(HitTarget::NewTabButton);
    let (no3, ne3) = n3.handle_key_down(KeyDownInput {
        mods: dorat_core::keybindings::KeyMods::SUPER,
        key: Some(dorat_core::keybindings::KeyCode::Char('t')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(no3, KeyOutcome::Consumed);
    let extract_create = |eff: &dorat_client::ViewEffects| {
        eff.outbound
            .iter()
            .filter_map(|f| f.parse_client_control().ok().flatten())
            .collect::<Vec<_>>()
    };
    assert_eq!(extract_create(&ne1), extract_create(&ne2));
    assert_eq!(extract_create(&ne1), extract_create(&ne3));
}

#[test]
fn test_ticket03_scroll_actions_tab_wrap_reorder_close_other_and_reload_toast() {
    use dorat_core::config::ConfirmCloseTabMode;
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};
    use std::time::{Duration, Instant};

    let make_multi_ws_view = |confirm_mode: ConfirmCloseTabMode| {
        let cfg = Config {
            confirm_close_tab: confirm_mode,
            keybindings: KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        };
        let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
        let mut t2 = make_tab("t2", "ws1", "Two");
        t2.runtime_status.foreground_is_child = true;
        let _ = v
            .handle_server_frame(
                WireFrame::server_control(&ServerControl::StateSnapshot {
                    workspaces: vec![
                        make_workspace("ws1", Some("One"), &["t1", "t2", "t3"]),
                        make_workspace("ws2", Some("Two"), &["other-1"]),
                    ],
                    tabs: vec![
                        make_tab("t1", "ws1", "One"),
                        t2,
                        make_tab("t3", "ws1", "Three"),
                        make_tab("other-1", "ws2", "Other"),
                    ],
                    tab_sizes: BTreeMap::new(),
                    active_workspace_id: Some("ws1".to_string()),
                    closed_tab_count: 0,
                })
                .unwrap(),
            )
            .unwrap();
        let (_server, snap) = make_server_snapshot_terminal("t1");
        let _ = v.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 1,
            phase: SnapshotPhase::Ready,
            data: Bytes::copy_from_slice(snap.ready_bytes()),
        });
        for range in &snap.history_ranges {
            let _ = v.handle_server_frame(WireFrame::SnapshotChunk {
                tab_id: "t1".to_string(),
                sync_id: 1,
                snapshot_seq: 1,
                phase: SnapshotPhase::HistoryRecord,
                data: Bytes::copy_from_slice(&snap.raw[range.clone()]),
            });
        }
        let _ = v.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 1,
            phase: SnapshotPhase::Finish,
            data: Bytes::new(),
        });
        v
    };

    // 1. All 6 scroll actions via new macOS defaults.
    let mut v = make_multi_ws_view(ConfirmCloseTabMode::RunningProcess);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Home),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let top_off = v.viewed_tab_scroll_offset();
    assert!(top_off > 0, "ScrollToTop must move into scrollback");

    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::End),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.viewed_tab_scroll_offset(), 0);

    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(false, true, false, true),
        key: Some(KeyCode::PageUp),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.viewed_tab_scroll_offset(), 1);

    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::PageUp),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.viewed_tab_scroll_offset() > 1);

    let after_pgup = v.viewed_tab_scroll_offset();
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(false, true, false, true),
        key: Some(KeyCode::PageDown),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.viewed_tab_scroll_offset(), after_pgup - 1);

    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::PageDown),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.viewed_tab_scroll_offset(), 0);

    // 2. PrevTab / NextTab wrap strictly within active workspace (t1 <-> t3 <-> t2).
    assert_eq!(v.viewed_tab_id.as_deref(), Some("t1"));
    let _ = v.execute(WindowCommand::PrevTab);
    assert_eq!(v.viewed_tab_id.as_deref(), Some("t3"));
    let _ = v.execute(WindowCommand::NextTab);
    assert_eq!(v.viewed_tab_id.as_deref(), Some("t1"));

    // 3. MoveTabLeft / MoveTabRight clamp at ends and emit ReorderTab inside bounds.
    let left_edge = v.execute(WindowCommand::MoveTabLeft);
    assert!(left_edge.outbound.is_empty());
    let right_eff = v.execute(WindowCommand::MoveTabRight);
    assert!(right_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::ReorderTab { ref workspace_id, ref tab_id, new_index: 1 })
            if workspace_id == "ws1" && tab_id == "t1"
    )));
    let _ = v.execute(WindowCommand::SelectTab("t3".to_string()));
    let right_edge = v.execute(WindowCommand::MoveTabRight);
    assert!(right_edge.outbound.is_empty());

    // 4. CloseOtherTabs with confirm_close_tab = never STILL confirms when >= 2 other tabs exist!
    let mut vn = make_multi_ws_view(ConfirmCloseTabMode::Never);
    let open_eff = vn.execute(WindowCommand::CloseOtherTabs);
    assert!(open_eff.outbound.is_empty());
    let scene = vn
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.as_ref().expect("confirm modal must open");
    assert!(
        modal
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::CloseOtherTabsConfirm)
    );
    let confirm_eff = vn.handle_hit_target(HitTarget::ModalItem(ModalAction::CloseOtherTabsConfirm));
    let closed: Vec<String> = confirm_eff
        .outbound
        .iter()
        .filter_map(|f| match f.parse_client_control().ok().flatten() {
            Some(ClientControl::CloseTab { tab_id }) => Some(tab_id),
            _ => None,
        })
        .collect();
    assert_eq!(closed, vec!["t2".to_string(), "t3".to_string()]);
    assert!(!closed.contains(&"other-1".to_string()));

    // 5. ReloadConfig emits RuntimeOp::ReloadConfig (no remote host config write), shows 2s toast.
    let mut vr = make_multi_ws_view(ConfirmCloseTabMode::RunningProcess);
    let rel_eff = vr.execute(WindowCommand::ReloadConfig);
    assert!(
        rel_eff
            .runtime_ops
            .iter()
            .any(|op| matches!(op, RuntimeOp::ReloadConfig))
    );
    assert!(rel_eff.outbound.is_empty());
    let t0 = Instant::now();
    let unchanged_cfg = vr.local_config.clone();
    let _ = vr.apply_reload_config_result(Ok(unchanged_cfg), t0);
    assert!(vr.reload_toast.as_ref().is_some_and(|t| !t.is_error));
    let _ = vr.tick_modal_timers_at(t0 + Duration::from_millis(1999));
    assert!(vr.reload_toast.is_some());
    let _ = vr.tick_modal_timers_at(t0 + Duration::from_millis(2000));
    assert!(vr.reload_toast.is_none());

    let mut bad_cfg = vr.local_config.clone();
    bad_cfg.font_size = 99.0;
    let _ = vr.apply_reload_config_result(Err("bad toml".to_string()), t0);
    assert!(vr.reload_toast.as_ref().is_some_and(|t| t.is_error));
    assert_ne!(vr.local_config.font_size, 99.0);
    let _ = vr.tick_modal_timers_at(t0 + Duration::from_secs(2));
    assert!(vr.reload_toast.is_none());
}

#[test]
fn test_ticket06_paste_escaped_dispatch_and_host_paste_action() {
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};

    let mut v = WindowSessionView::new(
        ClientKind::LocalDesktop,
        Config {
            keybindings: KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        },
        true,
        None,
    );
    let _ = v.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("One"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "One")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );

    // Cmd+Ctrl+V dispatches RequestPaste with escaped = true.
    let (out, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(true, false, false, true),
        key: Some(KeyCode::Char('v')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(
        out,
        KeyOutcome::RequestPaste {
            escaped: true,
        }
    );

    // Cmd+V dispatches RequestPaste with escaped = false.
    let (out_plain, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('v')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(
        out_plain,
        KeyOutcome::RequestPaste {
            escaped: false,
        }
    );

    // Command execution path (used by Command Palette) emits ClientAction::RequestPaste.
    let eff_esc = v.execute(WindowCommand::PasteEscaped);
    assert!(
        eff_esc
            .actions
            .contains(&ClientAction::RequestPaste { escaped: true })
    );
    let eff_plain = v.execute(WindowCommand::Paste);
    assert!(
        eff_plain
            .actions
            .contains(&ClientAction::RequestPaste { escaped: false })
    );
}

#[test]
fn test_ticket07_select_all_selection_mode_freeze_and_kitty_exclusivity() {
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};
    use dorat_vt::{KeyAction, KeyInput, Mods};

    let make_sel_view = |content: &[u8]| {
        let mut v = WindowSessionView::new(
            ClientKind::LocalDesktop,
            Config {
                keybindings: KeybindingsConfig::platform_defaults(true),
                ..Config::default()
            },
            true,
            None,
        );
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
                tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let _ = v.handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 20,
            rows: 5,
            data: Bytes::copy_from_slice(content),
        });
        v
    };

    // 1. SelectAll selects primary scrollback + active content.
    let mut v = make_sel_view(b"L0 alpha beta\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6\r\nL7 last");
    let _ = v.execute(WindowCommand::SelectAll);
    let all = v.copy_selection().expect("select all text");
    assert!(all.contains("L0 alpha beta") && all.contains("L7 last"));

    // 2. Enter Selection Mode clears selection, handles nav/selection/copy/exit.
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    assert_eq!(v.copy_selection(), None);

    // Jump to top ('g'), start char selection ('v'), jump word end ('e'), copy ('y') -> exits.
    for (mods, key) in [
        (KeyMods::NONE, KeyCode::Char('g')),
        (KeyMods::NONE, KeyCode::Char('v')),
        (KeyMods::NONE, KeyCode::Char('e')),
    ] {
        let (out, _) = v.handle_key_down(KeyDownInput {
            mods,
            key: Some(key),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None });
        assert_eq!(out, KeyOutcome::Consumed);
    }
    let (y_out, y_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('y')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(y_out, KeyOutcome::Consumed);
    assert!(!v.is_selection_mode_active());
    assert!(
        y_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(s) if s == "L0"))
    );

    // 3. Frozen viewport across live PtyOutput while Selection Mode is active.
    let _ = v.execute(WindowCommand::ScrollToTop);
    let frozen_off = v.viewed_tab_scroll_offset();
    assert!(frozen_off > 0);
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    let _ = v.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\r\nL8\r\nL9\r\nL10"),
    });
    // Live output increased scrollback; viewport stays pinned to same top row (offset grew by 3).
    assert!(v.viewed_tab_scroll_offset() >= frozen_off + 3);
    assert!(v.is_selection_mode_active());

    // 4. Unbound keys, Kitty report_events press/release, and text commit are blocked; Esc release suppressed!
    let _ = v.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 3,
        data: Bytes::from_static(b"\x1b[>3u"), // disambiguate + report_events
    });
    let (swallow, sw_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('z')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: Some(KeyInput {
            action: KeyAction::Press,
            key: 45,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "z".to_string(),
            unshifted_codepoint: 'z' as u32,
        }),
     option_meta: None });
    assert_eq!(swallow, KeyOutcome::Consumed);
    assert!(sw_eff.outbound.is_empty());
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 45,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "z".to_string(),
            unshifted_codepoint: 'z' as u32,
        })
        .outbound
        .is_empty()
    );
    assert!(v.handle_text_commit("abc"));

    // Exit with Esc -> suppresses matching Esc release right after!
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });
    assert!(!v.is_selection_mode_active());
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 120, // GHOSTTY_KEY_ESCAPE
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: String::new(),
            unshifted_codepoint: 0,
        })
        .outbound
        .is_empty(),
        "matching Esc keyUp immediately after exiting Selection Mode must be suppressed"
    );

    // 5. Other bound Shortcut Action exits preserving selection then executes; tab/alt/click exit.
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SHIFT,
        key: Some(KeyCode::ArrowRight),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.copy_selection().is_some());
    // Cmd+2 (SelectTab2) exits Selection Mode (preserving selection on t1) and switches to t2.
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('2')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_selection_mode_active());
    assert_eq!(v.viewed_tab_id.as_deref(), Some("t2"));
}

#[test]
fn test_ticket08_search_bar_regex_debounce_self_copy_focus_and_kitty_esc() {
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};
    use dorat_vt::{KeyAction, KeyInput, Mods};
    use std::time::{Duration, Instant};

    let mut v = WindowSessionView::new(
        ClientKind::LocalDesktop,
        Config {
            keybindings: KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        },
        true,
        None,
    );
    let _ = v.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("One"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "One")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let _ = v.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 12,
        rows: 5,
        data: Bytes::from_static(b"\x1b[>3uFooBar\r\nfoobar\r\nfoobarwrapped\r\nbaz"),
    });

    // 1. Open Search Bar (non-modal: no blocking overlay!).
    let _ = v.execute(WindowCommand::Find);
    assert!(v.is_search_bar_visible() && v.is_search_bar_focused());
    assert!(!view_has_blocking_overlay(&mut v));

    // 2. Type "foo" (default case-insensitive ASCII) -> 3 matches, wraps around.
    assert!(v.handle_text_commit("foo"));
    assert_eq!(v.search_match_status(), (Some(0), 3, false));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Enter),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.search_match_status(), (Some(1), 3, false));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SHIFT,
        key: Some(KeyCode::Enter),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.search_match_status(), (Some(0), 3, false));

    // 3. Toggle Aa (case sensitive) -> only 2 lowercase "foobar" matches.
    let _ = v.handle_hit_target(HitTarget::SearchBarToggleCase);
    assert_eq!(v.search_match_status(), (Some(0), 2, false));
    let _ = v.handle_hit_target(HitTarget::SearchBarToggleCase);
    assert_eq!(v.search_match_status(), (Some(0), 3, false));

    // 4. Regex mode: invalid regex -> error + 0/0; zero-width regex ignored -> 0/0.
    let _ = v.handle_hit_target(HitTarget::SearchBarToggleRegex);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.handle_text_commit("[bad"));
    assert_eq!(v.search_match_status(), (None, 0, true));

    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.handle_text_commit("^"));
    assert_eq!(v.search_match_status(), (None, 0, false));

    // Restore literal query "foobarwrapped" (crosses soft wrap!).
    let _ = v.handle_hit_target(HitTarget::SearchBarToggleRegex);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.handle_text_commit("foobarwrapped"));
    assert_eq!(v.search_match_status(), (Some(0), 1, false));

    // 5. Self-copy inside Search Bar copies query text, NOT terminal selection!
    let _ = v.execute(WindowCommand::SelectAll);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let (_, copy_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('c')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(
        copy_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(s) if s == "foobarwrapped"))
    );

    // 6. Kitty report_events release blocked while Search Bar focused.
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 20,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "a".to_string(),
            unshifted_codepoint: 'a' as u32,
        })
        .outbound
        .is_empty()
    );

    // 7. Debounced 200ms live output re-search preserving current match.
    let t0 = Instant::now();
    let _ = v.handle_server_frame_at(
        WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\r\nfoobarwrapped"),
        },
        t0,
    );
    assert_eq!(v.search_match_status(), (Some(0), 1, false));
    let _ = v.tick_modal_timers_at(t0 + Duration::from_millis(199));
    assert_eq!(v.search_match_status(), (Some(0), 1, false));
    let _ = v.tick_modal_timers_at(t0 + Duration::from_millis(200));
    assert_eq!(v.search_match_status(), (Some(0), 2, false));

    // 8. Activating Selection Mode unfocuses Search Bar while keeping highlights visible;
    //    first Esc exits Selection Mode, second Esc closes unfocused Search Bar & suppresses Esc release!
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    assert!(v.is_search_bar_visible() && !v.is_search_bar_focused());
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_selection_mode_active());
    assert!(v.is_search_bar_visible() && !v.is_search_bar_focused());

    // Unfocused Esc closes Search Bar and clears matches while remembering last query.
    let (esc_out, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });
    assert_eq!(esc_out, KeyOutcome::Consumed);
    assert!(!v.is_search_bar_visible());
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 120,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: String::new(),
            unshifted_codepoint: 0,
        })
        .outbound
        .is_empty()
    );

    // 9. Closed FindNext reopens with last query and jumps!
    let _ = v.execute(WindowCommand::FindNext);
    assert!(v.is_search_bar_visible());
    assert_eq!(v.search_match_status(), (Some(1), 2, false));

    // 10. Foreground modal (OpenSettings) unfocuses Search Bar; Esc closes modal first.
    let _ = v.execute(WindowCommand::OpenSettings(None));
    assert!(v.is_search_bar_visible() && !v.is_search_bar_focused());
    assert!(view_has_blocking_overlay(&mut v));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!view_has_blocking_overlay(&mut v));
    assert!(v.is_search_bar_visible());
}

#[test]
fn test_ticket09_command_palette_ranking_close_before_exec_and_full_priority_stack() {
    use dorat_client::filter_command_palette_actions;
    use dorat_core::i18n::Language;
    use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods, KeybindingsConfig};

    // 1. All 50 actions listed in registry order when query is empty.
    let all = filter_command_palette_actions("", Language::En);
    assert_eq!(all.len(), 50);
    assert_eq!(all.as_slice(), &KeyActionId::ALL);

    // 2. Ranking: substring ahead of subsequence, ties broken by KeyActionId::ALL, matches label & English alias.
    let zh_find = filter_command_palette_actions("查找", Language::ZhCn);
    assert!(zh_find.contains(&KeyActionId::Find));
    assert!(zh_find.contains(&KeyActionId::FindNext));
    let en_alias = filter_command_palette_actions("palette", Language::ZhCn);
    assert_eq!(en_alias.first(), Some(&KeyActionId::CommandPalette));
    let sub_vs_seq = filter_command_palette_actions("tab", Language::En);
    let idx_new_tab = sub_vs_seq
        .iter()
        .position(|&a| a == KeyActionId::NewTab)
        .unwrap();
    let idx_close_tab = sub_vs_seq
        .iter()
        .position(|&a| a == KeyActionId::CloseTab)
        .unwrap();
    assert!(idx_new_tab < idx_close_tab, "ties preserve registry order");

    // "cp" is a substring of nothing in labels, but a subsequence of "Copy", "Command Palette", etc.
    let seq_match = filter_command_palette_actions("cp", Language::En);
    assert!(seq_match.contains(&KeyActionId::Copy));
    assert!(seq_match.contains(&KeyActionId::CommandPalette));

    // Substring "copy" ranks ahead of subsequence-only matches containing c..o..p..y.
    let copy_rank = filter_command_palette_actions("copy", Language::En);
    assert_eq!(copy_rank.first(), Some(&KeyActionId::Copy));

    let make_view = || {
        let mut v = WindowSessionView::new(
            ClientKind::LocalDesktop,
            Config {
                keybindings: KeybindingsConfig::platform_defaults(true),
                ..Config::default()
            },
            true,
            None,
        );
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
                tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let _ = v.handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 20,
            rows: 5,
            data: Bytes::from_static(b"hello palette world"),
        });
        v
    };

    // 3. Opening Command Palette unfocuses active Search Bar (never two focused layers).
    let mut v = make_view();
    let _ = v.execute(WindowCommand::Find);
    assert!(v.is_search_bar_visible() && v.is_search_bar_focused());
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(true, false, true, false),
        key: Some(KeyCode::Char('p')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.is_command_palette_open());
    assert!(v.is_search_bar_visible() && !v.is_search_bar_focused());

    // 4. Command Palette blocks unrelated global shortcuts (e.g. Cmd+T / Cmd+W).
    let (blk_out, blk_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('t')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(blk_out, KeyOutcome::Consumed);
    assert!(blk_eff.outbound.is_empty());

    // 5. Command Palette forwards QuitGui (and QuitStopServer).
    let (_, quit_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SUPER,
        key: Some(KeyCode::Char('q')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_command_palette_open());
    assert!(view_has_blocking_overlay(&mut v)); // ConfirmQuit modal opened!
    assert!(quit_eff.outbound.is_empty());

    // Dismiss ConfirmQuit, re-open Command Palette, filter "paste escaped", Enter executes host-paste after closing!
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.execute(WindowCommand::CommandPalette);
    assert!(v.is_command_palette_open());
    assert!(v.handle_text_commit("paste escaped"));
    let (_, paste_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Enter),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_command_palette_open());
    assert!(
        paste_eff
            .actions
            .contains(&ClientAction::RequestPaste { escaped: true })
    );

    // 6. Close-before-execute: running OpenSettings via Enter closes palette and leaves Settings open!
    let _ = v.execute(WindowCommand::CommandPalette);
    assert!(v.handle_text_commit("open settings"));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Enter),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_command_palette_open());
    assert!(view_has_blocking_overlay(&mut v));

    // Dismiss Settings -> Search Bar is STILL visible unfocused; next Esc closes Search Bar!
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.is_search_bar_visible() && !v.is_search_bar_focused());
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(!v.is_search_bar_visible());

    // 7. Click row executes Paste with escaped = false, and arrow navigation works.
    let _ = v.execute(WindowCommand::CommandPalette);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::ArrowDown),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::ArrowUp),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let row_eff = v.handle_hit_target(HitTarget::ModalItem(ModalAction::CommandPaletteExecute(
        KeyActionId::Paste,
    )));
    assert!(!v.is_command_palette_open());
    assert!(
        row_eff
            .actions
            .contains(&ClientAction::RequestPaste { escaped: false })
    );

    // 8. Shortcut Recorder beats Command Palette (Ctrl+Shift+P records binding instead of opening palette!).
    let _ = v.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Keybindings)));
    let _ = v.handle_hit_target(HitTarget::ModalItem(ModalAction::StartRecordKeybinding(
        KeyActionId::MinimizeWindow,
    )));
    let (rec_out, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(true, false, true, false),
        key: Some(KeyCode::Char('p')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(rec_out, KeyOutcome::Consumed);
    assert!(!v.is_command_palette_open());
}

#[test]
fn test_stage6_review_must_fixes_regressions() {
    use dorat_core::keybindings::{KeyActionId, KeyBinding, KeyCode, KeyMods, KeybindingsConfig};
    use dorat_vt::{KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput};

    let make_view = |content: &[u8]| {
        let mut v = WindowSessionView::new(
            ClientKind::LocalDesktop,
            Config {
                keybindings: KeybindingsConfig::platform_defaults(true),
                ..Config::default()
            },
            true,
            None,
        );
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
                tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let _ = v.handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 20,
            rows: 5,
            data: Bytes::copy_from_slice(content),
        });
        v
    };

    // Item 1: Command Palette row rects are in window coordinates, clickable, and wheel-scrollable.
    let mut v = make_view(b"hello world");
    let _ = v.execute(WindowCommand::CommandPalette);
    let cp_scene = v
        .build_scene(PlatformChrome::MacOs, 900.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    let cp_modal = cp_scene.chrome.modal.as_ref().unwrap();
    let vp = cp_modal.scroll_viewport.unwrap();
    let first_btn = &cp_modal.scroll_buttons[0];
    assert!(
        first_btn.rect.x >= vp.x && first_btn.rect.y >= vp.y,
        "Command Palette button must be in window coords inside viewport: btn={:?} vp={:?}",
        first_btn.rect,
        vp
    );
    let hit = cp_scene
        .chrome
        .hit_test(first_btn.rect.x + 8.0, first_btn.rect.y + 8.0);
    assert!(matches!(
        hit,
        HitTarget::ModalItem(ModalAction::CommandPaletteExecute(_))
    ));
    assert!(cp_modal.max_scroll() > 0.0);
    assert!(v.handle_modal_scroll(vp.x + 20.0, vp.y + 20.0, 60.0));
    let cp_scrolled = v
        .build_scene(PlatformChrome::MacOs, 900.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    assert!(cp_scrolled.chrome.modal.as_ref().unwrap().scroll_y > 0.0);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });

    // Item 2 & 3 & 13: Selection Mode wide-char right movement, Shift-extend non-sticky v,
    // v toggle, alt-screen exit, FormatterSync exit, StateSnapshot tab change exit, mouse-click exit,
    // and Kitty non-Esc exit keyUp suppression.
    let mut v = make_view("中ab".as_bytes());
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    // Move to col 0 (on wide glyph '中').
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Home),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.selection_mode_cursor_viewport().map(|p| p.0), Some(0));
    // Right arrow skips spacer tail -> lands on col 2 ('a').
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::ArrowRight),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.selection_mode_cursor_viewport().map(|p| p.0), Some(2));
    // Move back to col 0 and test 'l' skips spacer tail -> col 2.
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('0')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('l')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.selection_mode_cursor_viewport().map(|p| p.0), Some(2));
    // Shift+Right extends selection across 'a' -> 'b' (col 3), keeping granularity None (non-sticky).
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SHIFT,
        key: Some(KeyCode::ArrowRight),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.copy_selection().is_some());
    // Unshifted ArrowRight clears anchor AND VT selection (non-sticky Shift-extend).
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::ArrowRight),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(
        v.copy_selection().is_none(),
        "plain move after Shift+Right must clear VT selection"
    );
    // 'v' toggle keeps selection sticky across plain moves.
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('v')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('h')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert!(v.copy_selection().is_some());

    // Item 8: Inline tab rename exits Selection Mode and receives text commit.
    assert!(v.begin_inline_tab_rename("t1"));
    assert!(!v.is_selection_mode_active());
    assert!(v.handle_text_commit("Z"));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });

    // Kitty non-Esc exit keyUp suppression ('q' = 36, 'y' = 44, Enter = 58).
    let _ = v.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[>3u"),
    });
    for (kc, ghostty_code) in [
        (KeyCode::Char('q'), 36),
        (KeyCode::Char('y'), 44),
        (KeyCode::Enter, 58),
    ] {
        let _ = v.execute(WindowCommand::ToggleSelectionMode);
        assert!(v.is_selection_mode_active());
        let _ = v.handle_key_down(KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(kc),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: ghostty_code,
            key_input: None,
         option_meta: None });
        assert!(!v.is_selection_mode_active());
        assert!(
            v.handle_key_up(KeyInput {
                action: KeyAction::Release,
                key: ghostty_code as i32,
                mods: Mods(0),
                consumed_mods: Mods(0),
                composing: false,
                utf8: String::new(),
                unshifted_codepoint: 0,
            })
            .outbound
            .is_empty(),
            "release for exit key {ghostty_code} must be suppressed"
        );
    }

    // Alt-screen exit.
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    let _ = v.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 3,
        data: Bytes::from_static(b"\x1b[?1049h"),
    });
    assert!(!v.is_selection_mode_active());
    let _ = v.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 4,
        data: Bytes::from_static(b"\x1b[?1049l"),
    });

    // FormatterSync exit.
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    let _ = v.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 2,
        seq: 5,
        cols: 20,
        rows: 5,
        data: Bytes::from_static(b"fresh line"),
    });
    assert!(!v.is_selection_mode_active());

    // Mouse-click exit.
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    let _ = v.encode_mouse(
        MouseInput {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            mods: Mods(0),
            x_px: 16.0,
            y_px: 16.0,
            screen_w_px: 160,
            screen_h_px: 80,
            cell_w_px: 8,
            cell_h_px: 16,
            any_button_pressed: false,
        },
        (160.0, 80.0),
        (8.0, 16.0),
    );
    assert!(!v.is_selection_mode_active());

    // StateSnapshot tab switch exits Selection Mode and re-runs visible Search Bar.
    let _ = v.execute(WindowCommand::Find);
    assert!(v.handle_text_commit("fresh"));
    assert_eq!(v.search_match_status().1, 1);
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    let _ = v.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("One"), &["t2"])],
            tabs: vec![make_tab("t2", "ws1", "Two")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    assert!(!v.is_selection_mode_active());
    assert_eq!(v.search_match_status().1, 0);

    // Item 4 & 5 & 9: Search Bar focus exclusivity, invalid-regex error + clip_rect + Z-order,
    // FindSelection single-line sanitization, macOS bound Option shortcut, and resize re-search.
    let mut v = make_view(b"alpha beta alpha\r\nsecond line");
    let _ = v.execute(WindowCommand::Find);
    assert!(v.is_search_bar_focused());
    // ToggleWorkspacePopover, open_ssh_popover, open_tab_context_menu unfocus Search Bar.
    let _ = v.execute(WindowCommand::ToggleWorkspacePopover);
    assert!(!v.is_search_bar_focused());
    // Popover Z-order: Search Bar layer must precede popover layer.
    let z_scene = v
        .build_scene(PlatformChrome::MacOs, 900.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        z_scene.overlay_layers.len() >= 2,
        "expected Search Bar and popover overlay layers"
    );
    let sb_rect = z_scene.chrome.search_bar.as_ref().unwrap().rect;
    let sb_layer = z_scene
        .overlay_layers
        .iter()
        .position(|l| {
            l.clip_rect
                .is_some_and(|c| c.x <= sb_rect.x - 0.9 && c.right() >= sb_rect.right() + 0.9)
        })
        .expect("Search Bar layer must expand clip_rect by 1pt for border");
    assert_eq!(sb_layer, 0, "Search Bar layer must render before popover");

    let _ = v.execute(WindowCommand::Find);
    assert!(v.is_search_bar_focused());
    let _ = v.execute(WindowCommand::ToggleSshPopover);
    assert!(!v.is_search_bar_focused());

    let _ = v.execute(WindowCommand::Find);
    assert!(v.is_search_bar_focused());
    assert!(v.open_tab_context_menu("t1", 10.0, 10.0));
    assert!(!v.is_search_bar_focused());

    // Invalid regex sets field.error and clears on close.
    let _ = v.execute(WindowCommand::Find);
    let _ = v.handle_hit_target(HitTarget::SearchBarToggleRegex);
    assert!(v.handle_text_commit("[unclosed"));
    assert!(v.search_match_status().2);
    let err_scene = v
        .build_scene(PlatformChrome::MacOs, 900.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        err_scene
            .chrome
            .search_bar
            .as_ref()
            .unwrap()
            .field
            .error
            .is_some()
    );
    let _ = v.handle_hit_target(HitTarget::SearchBarClose);

    // FindSelection sanitizes multi-line text to single-line.
    let _ = v.execute(WindowCommand::SelectAll);
    let _ = v.execute(WindowCommand::FindSelection);
    let fs_scene = v
        .build_scene(PlatformChrome::MacOs, 900.0, 500.0, 8.0, 16.0, None)
        .unwrap();
    let q_text = &fs_scene.chrome.search_bar.as_ref().unwrap().field.text;
    assert!(!q_text.contains('\n') && !q_text.contains('\r'));

    // macOS focused Search Bar executes bound Option shortcut instead of returning TextInput.
    let mut cfg = Config {
        keybindings: KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    cfg.keybindings.bindings.insert(
        KeyActionId::NewTab,
        Some(KeyBinding::new(KeyMods::ALT, KeyCode::Char('n'))),
    );
    let _ = v.reload_local_config(cfg);
    let _ = v.execute(WindowCommand::Find);
    let (opt_outcome, opt_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::ALT,
        key: Some(KeyCode::Char('n')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(opt_outcome, KeyOutcome::Consumed);
    assert!(!opt_eff.outbound.is_empty());

    // Resize re-runs search.
    let _ = v.execute(WindowCommand::Find);
    assert!(v.handle_text_commit("alpha"));
    assert_eq!(v.search_match_status().1, 2);
    let _ = v.handle_server_frame(WireFrame::PtyResizeEvent {
        tab_id: "t1".to_string(),
        seq: 2,
        cols: 8,
        rows: 8,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    assert_eq!(v.search_match_status().1, 2);

    // Item 11: apply_reload_config_result rejects invalid/missing theme without mutating active config.
    let prev_theme = v.local_config.theme.clone();
    let mut bad_cfg = v.local_config.clone();
    bad_cfg.theme = "DefinitelyMissingThemeXYZ".to_string();
    let _ = v.apply_reload_config_result(Ok(bad_cfg), Instant::now());
    assert_eq!(v.local_config.theme, prev_theme);
    assert!(v.reload_toast.as_ref().is_some_and(|t| t.is_error));
}

#[test]
fn test_c1_static_focus_priority_key_equivalent_none_menu_and_kitty_release() {
    use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods, KeybindingsConfig};
    use dorat_vt::{KeyAction, KeyInput, Mods};

    let make_view = |is_macos: bool| {
        let mut v = WindowSessionView::new(
            ClientKind::LocalDesktop,
            Config {
                keybindings: KeybindingsConfig::platform_defaults(is_macos),
                ..Config::default()
            },
            is_macos,
            None,
        );
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
                tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let _ = v.handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 40,
            rows: 10,
            data: Bytes::from_static(b"\x1b[>3uhello world"),
        });
        v
    };

    let mut v = make_view(true);

    // 1. performKeyEquivalent bare/shift key passes through untouched when NOT recording,
    //    and does NOT push to suppressed_key_ups; when recording, it intercepts!
    let (pk_out, pk_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: true,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });
    assert_eq!(pk_out, KeyOutcome::PassThrough);
    assert!(pk_eff.outbound.is_empty());
    // Because Esc was NOT suppressed, terminal still receives Esc release.
    let rel_after_pk = v.handle_key_up(KeyInput {
        action: KeyAction::Release,
        key: 120,
        mods: Mods(0),
        consumed_mods: Mods(0),
        composing: false,
        utf8: String::new(),
        unshifted_codepoint: 0,
    });
    assert!(!rel_after_pk.outbound.is_empty());

    // Open ShortcutRecorder -> bare/shift performKeyEquivalent IS intercepted!
    let _ = v.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Keybindings)));
    let _ = v.handle_hit_target(HitTarget::ModalItem(ModalAction::StartRecordKeybinding(
        KeyActionId::MinimizeWindow,
    )));
    // execute_menu_command blocks QuitGui while ShortcutRecorder is active.
    assert!(v.execute_menu_command(WindowCommand::QuitGui).actions.is_empty());
    let (rec_pk, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::SHIFT,
        key: Some(KeyCode::PageUp),
        is_macos: true,
        is_key_equivalent: true,
        has_marked_text: false,
        physical_key: 121,
        key_input: None,
     option_meta: None });
    assert_eq!(rec_pk, KeyOutcome::Consumed);
    // Recording exited after capturing Shift+PageUp, leaving Settings open.

    // 2. execute_menu_command blocks OpenSettings/NewTab while modal open, allows QuitGui on Settings,
    //    blocks QuitGui on ConfirmQuit, and ignores QuitStopServer on remote.
    assert!(v.execute_menu_command(WindowCommand::NewTab {
        source_tab_id: None,
        custom_title: None,
        initial_command: None,
    }).outbound.is_empty());
    let _ = v.execute_menu_command(WindowCommand::QuitGui);
    assert!(view_has_blocking_overlay(&mut v));
    assert!(v.execute_menu_command(WindowCommand::QuitGui).actions.is_empty());
    v.is_remote = true;
    assert!(v.execute_menu_command(WindowCommand::QuitStopServer).actions.is_empty());
    v.is_remote = false;
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });

    // 3. key: None routing across SearchBar(focused), Windows AltGr, non-text modal, and terminal.
    let _ = v.execute(WindowCommand::Find);
    assert!(v.execute_menu_command(WindowCommand::OpenSettings(None)).outbound.is_empty());
    let (none_print, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: None,
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 99,
        key_input: None,
     option_meta: None });
    assert_eq!(none_print, KeyOutcome::TextInput);
    let (none_altgr, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::new(true, true, false, false),
        key: None,
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 99,
        key_input: None,
     option_meta: None });
    assert_eq!(none_altgr, KeyOutcome::TextInput);
    let (none_ctrl, _) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::CTRL,
        key: None,
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 99,
        key_input: None,
     option_meta: None });
    assert_eq!(none_ctrl, KeyOutcome::Consumed);

    // Non-text modal blocks key: None and never leaks to PTY.
    let _ = v.execute(WindowCommand::QuitGui);
    let (none_modal, none_modal_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: None,
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 99,
        key_input: Some(KeyInput {
            action: KeyAction::Press,
            key: 99,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "1".to_string(),
            unshifted_codepoint: '1' as u32,
        }),
     option_meta: None });
    assert_eq!(none_modal, KeyOutcome::Consumed);
    assert!(none_modal_eff.outbound.is_empty());
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });

    // Terminal state with key: None + key_input encodes directly and returns Consumed.
    let (none_term, none_term_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: None,
        is_macos: false,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 99,
        key_input: Some(KeyInput {
            action: KeyAction::Press,
            key: 99,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "1".to_string(),
            unshifted_codepoint: '1' as u32,
        }),
     option_meta: None });
    assert_eq!(none_term, KeyOutcome::Consumed);
    assert!(!none_term_eff.outbound.is_empty());

    // 4. Kitty report_events: Popover passthrough keeps Press+Release, Popover Esc suppresses Release,
    //    SelectionMode repeated 'y'/'q' suppresses single Release, on_focus_change(false) clears queue.
    let _ = v.execute(WindowCommand::ToggleSshPopover);
    let (pass_out, pass_eff) = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 20,
        key_input: Some(KeyInput {
            action: KeyAction::Press,
            key: 20,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "a".to_string(),
            unshifted_codepoint: 'a' as u32,
        }),
     option_meta: None });
    assert_eq!(pass_out, KeyOutcome::Consumed);
    assert!(!pass_eff.outbound.is_empty());
    let pass_rel = v.handle_key_up(KeyInput {
        action: KeyAction::Release,
        key: 20,
        mods: Mods(0),
        consumed_mods: Mods(0),
        composing: false,
        utf8: "a".to_string(),
        unshifted_codepoint: 'a' as u32,
    });
    assert!(!pass_rel.outbound.is_empty(), "Popover passthrough key must still emit Release");

    // Repeated ArrowDown on SshHosts Popover followed by Esc suppresses single Release cleanly.
    for _ in 0..2 {
        let _ = v.handle_key_down(KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::ArrowDown),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 112,
            key_input: None,
         option_meta: None });
    }
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 112,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: String::new(),
            unshifted_codepoint: 0,
        })
        .outbound
        .is_empty()
    );
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 120,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: String::new(),
            unshifted_codepoint: 0,
        })
        .outbound
        .is_empty()
    );

    // SelectionMode repeated 'q' then single Release -> suppressed; focus loss clears pending key!
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('j')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 33,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('j')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 33,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('q')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 36,
        key_input: None,
     option_meta: None });
    assert!(
        v.handle_key_up(KeyInput {
            action: KeyAction::Release,
            key: 36,
            mods: Mods(0),
            consumed_mods: Mods(0),
            composing: false,
            utf8: "q".to_string(),
            unshifted_codepoint: 'q' as u32,
        })
        .outbound
        .is_empty()
    );
    let _ = v.on_focus_change(false, (800.0, 600.0), (8.0, 16.0));
    let rel_after_blur = v.handle_key_up(KeyInput {
        action: KeyAction::Release,
        key: 33,
        mods: Mods(0),
        consumed_mods: Mods(0),
        composing: false,
        utf8: "j".to_string(),
        unshifted_codepoint: 'j' as u32,
    });
    assert!(
        !rel_after_blur.outbound.is_empty(),
        "on_focus_change(false) must clear suppressed_key_ups queue"
    );
}

#[test]
fn test_c2_selection_mode_eviction_resize_and_cross_tab_search_isolation() {
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};
    use std::time::{Duration, Instant};

    let mut cfg = Config {
        keybindings: KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    cfg.scrollback_max_bytes = 512;
    cfg.history.screen_max_lines = 0;
    let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = v.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let _ = v.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 20,
        rows: 5,
        data: Bytes::from_static(b"LINE0 alpha\r\nLINE1\r\nLINE2\r\nLINE3\r\nLINE4\r\nLINE5"),
    });
    // Switch to t2 briefly to hydrate it, then back to t1.
    let _ = v.select_tab("t2".to_string());
    let _ = v.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t2".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 20,
        rows: 5,
        data: Bytes::from_static(b"BETA one\r\nALPHA two\r\nALPHA three"),
    });
    let _ = v.select_tab("t1".to_string());

    // 1. Cross-tab search keeps query across tabs, refreshes t2 immediately, ignores bg output timer.
    let _ = v.execute(WindowCommand::Find);
    assert!(v.handle_text_commit("alpha"));
    assert_eq!(v.search_match_status(), (Some(0), 1, false));
    let t0 = Instant::now();
    // Background output on t2 while viewing t1 must NOT schedule a 200ms timer.
    let _ = v.handle_server_frame_at(
        WireFrame::PtyOutput {
            tab_id: "t2".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\r\nALPHA four"),
        },
        t0,
    );
    assert!(v.next_modal_timer_delay_ms_at(t0).is_none());
    assert_eq!(v.search_match_status(), (Some(0), 1, false));
    // Switching to t2 immediately refreshes count against t2's updated buffer (3 matches).
    let _ = v.select_tab("t2".to_string());
    assert!(v.is_search_bar_visible());
    assert_eq!(v.search_match_status(), (Some(0), 3, false));
    // Switching back to t1 preserves t1's count (1 match).
    let _ = v.select_tab("t1".to_string());
    assert_eq!(v.search_match_status(), (Some(0), 1, false));
    // FormatterSync replacement on active tab recomputes search cleanly.
    let _ = v.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 2,
        seq: 10,
        cols: 20,
        rows: 5,
        data: Bytes::from_static(b"alpha one\r\nalpha two"),
    });
    assert_eq!(v.search_match_status(), (Some(0), 2, false));
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Escape),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 120,
        key_input: None,
     option_meta: None });

    // 2. Selection Mode survives resize reflow and scrollback eviction (re-pins at (0,0)),
    //    and exits cleanly on alt-screen flip.
    let _ = v.execute(WindowCommand::ScrollToTop);
    let _ = v.execute(WindowCommand::ToggleSelectionMode);
    assert!(v.is_selection_mode_active());
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('g')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('v')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    let _ = v.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('e')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None });
    assert_eq!(v.copy_selection().as_deref(), Some("alpha"));

    // Resize narrows columns; Selection Mode remains active and tracks "alpha".
    let _ = v.handle_server_frame(WireFrame::PtyResizeEvent {
        tab_id: "t1".to_string(),
        seq: 11,
        cols: 12,
        rows: 5,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    assert!(v.is_selection_mode_active());
    assert_eq!(v.copy_selection().as_deref(), Some("alpha"));

    // Flood output beyond scrollback_max_bytes (512B) and Ghostty page size; evicted pins clamp to (0,0) without panic.
    let mut flood = String::new();
    for i in 0..5000 {
        flood.push_str(&format!("\r\nEVICT_{i:04}_PADDING_TEXT"));
    }
    let _ = v.handle_server_frame_at(
        WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 12,
            data: Bytes::from(flood),
        },
        t0 + Duration::from_millis(5),
    );
    assert!(v.is_selection_mode_active());
    assert_eq!(v.selection_mode_cursor_viewport(), Some((0, 0)));

    // Surviving-row eviction follow: keep selected line in retained window while top page evicts.
    let mut surv_cfg = Config {
        scrollback_max_bytes: 512 * 1024,
        ..Config::default()
    };
    surv_cfg.history.screen_max_lines = 0;
    let mut v_surv = WindowSessionView::new(ClientKind::LocalDesktop, surv_cfg, true, None);
    let _ = v_surv.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![
                make_workspace("ws1", Some("One"), &["t1"]),
                make_workspace("ws_empty", Some("Empty"), &[]),
            ],
            tabs: vec![make_tab("t1", "ws1", "One")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let mut seed = String::from("OLD_MARKER_000");
    for i in 1..260 {
        seed.push_str(&format!("\r\nPRE_{i:03}_PADDING_XY"));
    }
    seed.push_str("\r\nSURVIVOR_TAG\r\nTAIL_1");
    let _ = v_surv.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 200,
        rows: 5,
        data: Bytes::from(seed),
    });
    let _ = v_surv.execute(WindowCommand::Find);
    assert!(v_surv.handle_text_commit("OLD_MARKER_000"));
    assert_eq!(v_surv.search_match_status(), (Some(0), 1, false));
    // Verify focused SearchBar suppresses terminal IME preedit rendering (no ghost glyphs in terminal).
    let scene_no_ime = v_surv
        .build_scene_at_scaled(PlatformChrome::MacOs, 900.0, 560.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let scene_with_ime = v_surv
        .build_scene_at_scaled(PlatformChrome::MacOs, 900.0, 560.0, 1.0, 8.0, 16.0, Some("ZX"), t0)
        .unwrap();
    assert_eq!(scene_with_ime.glyphs, scene_no_ime.glyphs);
    assert_eq!(scene_with_ime.overlay_glyphs, scene_no_ime.overlay_glyphs);

    // Unfocus SearchBar via terminal click and jump back to bottom before entering Selection Mode.
    let term_vp = scene_no_ime.chrome.terminal_viewport;
    let _ = v_surv.pointer_down_at(
        PointerButtonEvent {
            x_pt: term_vp.x + term_vp.w * 0.5,
            y_pt: term_vp.y + term_vp.h * 0.5,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = v_surv.pointer_cancel_at(t0);
    let _ = v_surv.execute(WindowCommand::ScrollToBottom);
    let _ = v_surv.execute(WindowCommand::ToggleSelectionMode);
    for (mods, ch) in [
        (KeyMods::NONE, 'k'),
        (KeyMods::NONE, '0'),
        (KeyMods::NONE, 'v'),
        (KeyMods::NONE, 'e'),
    ] {
        let _ = v_surv.handle_key_down(KeyDownInput {
            mods,
            key: Some(KeyCode::Char(ch)),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None });
    }
    assert_eq!(v_surv.copy_selection().as_deref(), Some("SURVIVOR_TAG"));
    let vp_cursor_before = v_surv.selection_mode_cursor_viewport();
    assert!(vp_cursor_before.is_some());

    let mut top_evicted = false;
    let mut next_seq = 2u64;
    for b in 0..300u64 {
        let mut chunk = String::new();
        for j in 0..20 {
            chunk.push_str(&format!("\r\nAFTER_{b:03}_{j}_PADDING"));
        }
        let step_now = t0 + Duration::from_secs(b + 1);
        let _ = v_surv.handle_server_frame_at(
            WireFrame::PtyOutput {
                tab_id: "t1".to_string(),
                seq: next_seq,
                data: Bytes::from(chunk),
            },
            step_now,
        );
        next_seq += 1;
        let _ = v_surv.tick_modal_timers_at(step_now + Duration::from_millis(300));
        if v_surv.search_match_status().1 == 0 {
            top_evicted = true;
            break;
        }
    }
    assert!(top_evicted, "expected OLD_MARKER_000 to be evicted from top scrollback");
    assert_eq!(
        v_surv.copy_selection().as_deref(),
        Some("SURVIVOR_TAG"),
        "surviving selection text must not drift after top page eviction"
    );
    assert_eq!(v_surv.selection_mode_cursor_viewport(), vp_cursor_before);

    // Empty workspace switch clears Selection Mode and reconciles stale search on return to warm LRU tab.
    let _ = v_surv.select_workspace("ws_empty".to_string());
    assert_eq!(v_surv.viewed_tab_id, None);
    let _ = v_surv.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: next_seq,
        data: Bytes::from_static(b"\r\nOLD_MARKER_000"),
    });
    let _ = v_surv.select_workspace("ws1".to_string());
    assert!(!v_surv.is_selection_mode_active());
    assert_eq!(v_surv.search_match_status(), (Some(0), 1, false));

    // Alt-screen switch exits Selection Mode automatically.
    let _ = v.handle_server_frame_at(
        WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 13,
            data: Bytes::from_static(b"\x1b[?1049h"),
        },
        t0 + Duration::from_millis(10),
    );
    assert!(!v.is_selection_mode_active());
}

#[test]
fn test_c3_command_palette_32pt_scroll_reveal_and_layout_cache_invalidation() {
    use dorat_core::keybindings::{KeyCode, KeyMods, KeybindingsConfig};

    let cfg = Config {
        ui_font_size: 32.0,
        keybindings: KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = v.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("One"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "One")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let _ = v.build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None).unwrap();

    // 1. Open Command Palette at 32pt UI font size; walk ArrowDown all the way to bottom
    //    and ArrowUp all the way back to top, verifying active button sits strictly inside scroll_viewport.
    let _ = v.execute(WindowCommand::CommandPalette);
    let initial_modal = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .expect("palette modal");
    let total = initial_modal.scroll_buttons.len();
    assert!(total > 10, "expected full command palette list");
    assert!(initial_modal.max_scroll() > 0.0, "32pt palette must scroll vertically");

    // Repeated build_scene with same platform/size/dirty_gen preserves exact geometry.
    let cached_modal = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .expect("cached palette modal");
    assert_eq!(initial_modal.modal_rect, cached_modal.modal_rect);
    assert_eq!(initial_modal.scroll_y, cached_modal.scroll_y);

    // Switching PlatformChrome invalidates cached layout immediately.
    let win_chrome = v
        .build_scene(PlatformChrome::Windows, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    assert!(win_chrome.caption_close.is_some());
    let mac_chrome = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    assert!(mac_chrome.traffic_lights_rect.is_some());

    for step in 1..total {
        let _ = v.handle_key_down(KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::ArrowDown),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None });
        let modal = v
            .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .expect("palette modal down");
        let vp = modal.scroll_viewport.expect("scroll_viewport");
        let active_idx = modal
            .scroll_buttons
            .iter()
            .position(|b| b.active)
            .expect("active button");
        assert_eq!(active_idx, step);
        let btn = &modal.scroll_buttons[active_idx];
        assert!(
            btn.rect.y >= vp.y - 0.5 && btn.rect.bottom() <= vp.bottom() + 0.5,
            "ArrowDown step {step}: btn {:?} escaped viewport {:?}",
            btn.rect,
            vp
        );
    }

    for rev in (0..total - 1).rev() {
        let _ = v.handle_key_down(KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::ArrowUp),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None });
        let modal = v
            .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .expect("palette modal up");
        let vp = modal.scroll_viewport.expect("scroll_viewport");
        let active_idx = modal
            .scroll_buttons
            .iter()
            .position(|b| b.active)
            .expect("active button");
        assert_eq!(active_idx, rev);
        let btn = &modal.scroll_buttons[active_idx];
        assert!(
            btn.rect.y >= vp.y - 0.5 && btn.rect.bottom() <= vp.bottom() + 0.5,
            "ArrowUp step {rev}: btn {:?} escaped viewport {:?}",
            btn.rect,
            vp
        );
    }

    // 2. Wheel scroll clamps cleanly to [0, max_scroll] via cached layout.
    let m0 = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    let cx = m0.modal_rect.x + m0.modal_rect.w * 0.5;
    let cy = m0.modal_rect.y + m0.modal_rect.h * 0.5;
    assert!(v.handle_modal_scroll(cx, cy, 99999.0));
    let m_end = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!((m_end.scroll_y - m_end.max_scroll()).abs() < 0.5);
    assert!(v.handle_modal_scroll(cx, cy, -99999.0));
    let m_top = v
        .build_scene(PlatformChrome::MacOs, 900.0, 560.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .modal
        .unwrap();
    assert!(m_top.scroll_y.abs() < 0.5);

    // 3. ContextMenu workspace submenu wheel scroll clamps to [0, max_submenu_scroll].
    let mut cfg_sub = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    let mut workspaces = Vec::new();
    let mut tabs = Vec::new();
    for i in 0..18 {
        let ws_id = format!("ws{i:02}");
        if i == 0 {
            workspaces.push(make_workspace(&ws_id, Some(&format!("WS {i:02}")), &["t1"]));
            tabs.push(make_tab("t1", &ws_id, "One"));
        } else {
            workspaces.push(make_workspace(&ws_id, Some(&format!("WS {i:02}")), &[]));
        }
    }
    let mut v_sub = WindowSessionView::new(ClientKind::LocalDesktop, cfg_sub.clone(), true, None);
    v_sub.is_macos = true;
    let _ = v_sub.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces,
            tabs,
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws00".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let s_sub0 = v_sub
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap();
    let tab_r = s_sub0.chrome.tabs[0].rect;
    let _ = v_sub.open_tab_context_menu("t1", tab_r.x + tab_r.w * 0.5, tab_r.y + tab_r.h * 0.5);
    let s_cm = v_sub
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap();
    let cm = s_cm.chrome.context_menu.expect("context menu open");
    let mv_item = cm
        .items
        .iter()
        .find(|it| matches!(it.action, dorat_client::ContextMenuAction::TabMoveToSubmenu))
        .expect("TabMoveToSubmenu item");
    let _ = v_sub.pointer_move(
        mv_item.rect.x + mv_item.rect.w * 0.5,
        mv_item.rect.y + mv_item.rect.h * 0.5,
        Mods::default(),
    );
    let s_open = v_sub
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap();
    let cm_open = s_open.chrome.context_menu.expect("context menu with submenu");
    let sub_rect = cm_open.submenu_rect.expect("overflow submenu_rect");
    let max_sub = cm_open.max_submenu_scroll();
    assert!(max_sub > 0.5, "expected overflowing workspace submenu, got max={max_sub}");
    let sx = sub_rect.x + sub_rect.w * 0.5;
    let sy = sub_rect.y + sub_rect.h * 0.5;
    assert!(v_sub.handle_modal_scroll(sx, sy, 99999.0));
    let sub_end = v_sub
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .context_menu
        .unwrap();
    assert!((sub_end.submenu_scroll_y - max_sub).abs() < 0.5);
    assert!(v_sub.handle_modal_scroll(sx, sy, -99999.0));
    let sub_top = v_sub
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .context_menu
        .unwrap();
    assert!(sub_top.submenu_scroll_y.abs() < 0.5);

    // 4. SshHosts Popover wheel scroll clamps cleanly at [0, max_off].
    cfg_sub.ssh_hosts = (0..25)
        .map(|i| dorat_core::config::SshHostConfig {
            title: format!("Host {i:02}"),
            command: format!("ssh h{i:02}"),
        })
        .collect();
    let mut v_ssh = WindowSessionView::new(ClientKind::LocalDesktop, cfg_sub, true, None);
    v_ssh.is_macos = true;
    let _ = v_ssh.execute(WindowCommand::ToggleSshPopover);
    let pop = v_ssh
        .build_scene(PlatformChrome::MacOs, 900.0, 320.0, 8.0, 16.0, None)
        .unwrap()
        .chrome
        .popover
        .expect("SshHosts popover open");
    let px = pop.rect.x + pop.rect.w * 0.5;
    let py = pop.rect.y + pop.rect.h * 0.5;
    for _ in 0..40 {
        assert!(v_ssh.handle_modal_scroll(px, py, 100.0));
    }
    let max_off = v_ssh.ssh_popover_scroll_offset();
    assert!(max_off > 0, "expected overflowing SshHosts popover to scroll");
    assert!(v_ssh.handle_modal_scroll(px, py, 100.0));
    assert_eq!(v_ssh.ssh_popover_scroll_offset(), max_off);
    for _ in 0..40 {
        assert!(v_ssh.handle_modal_scroll(px, py, -100.0));
    }
    assert_eq!(v_ssh.ssh_popover_scroll_offset(), 0);
}

#[test]
fn test_c6_pointer_state_machine_drag_gestures_scroll_retina_and_cancel() {
    use dorat_client::{NEW_TAB_LONG_PRESS_DELAY, PopoverKind};
    use dorat_core::config::SshHostConfig;
    use dorat_core::keybindings::KeyMods;

    let make_view = |is_macos: bool| {
        let cfg = Config {
            language: LanguagePreference::Fixed(Language::En),
            ssh_hosts: vec![SshHostConfig {
                title: "Prod".to_string(),
                command: "ssh prod".to_string(),
            }],
            smooth_scroll: false,
            ..Config::default()
        };
        let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
        v.is_macos = is_macos;
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("One"), &["t1", "t2", "t3"])],
                tabs: vec![
                    make_tab("t1", "ws1", "One"),
                    make_tab("t2", "ws1", "Two"),
                    make_tab("t3", "ws1", "Three"),
                ],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let lines = (0..60)
            .map(|i| format!("line-{i:02} alpha\r\n"))
            .collect::<String>();
        let _ = v.handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 40,
            rows: 10,
            data: Bytes::from(lines),
        });
        v.set_viewport_geometry(ViewportGeometry {
            window_size_pt: (1024.0, 680.0),
            cell_size_pt: (8.0, 16.0),
            dpi_scale: 2.0,
        });
        v
    };

    let center = |r: RectF| (r.x + r.w * 0.5, r.y + r.h * 0.5);
    let reorder_events = |eff: &dorat_client::ViewEffects| -> Vec<(String, usize)> {
        eff.outbound
            .iter()
            .filter_map(|f| match f.parse_client_control().ok().flatten() {
                Some(ClientControl::ReorderTab {
                    tab_id, new_index, ..
                }) => Some((tab_id, new_index)),
                _ => None,
            })
            .collect()
    };
    let pty_inputs = |eff: &dorat_client::ViewEffects| -> Vec<String> {
        eff.outbound
            .iter()
            .filter_map(|f| match f {
                WireFrame::PtyInput { data, .. } => {
                    Some(String::from_utf8_lossy(data).into_owned())
                }
                _ => None,
            })
            .collect()
    };

    let t0 = Instant::now();

    // 1. Live tab drag reorder works identically on BOTH macOS and Windows while moving.
    for is_macos in [true, false] {
        let platform = if is_macos {
            PlatformChrome::MacOs
        } else {
            PlatformChrome::Windows
        };
        let mut v = make_view(is_macos);
        let s0 = v
            .build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap();
        let (x1, y1) = center(s0.chrome.tabs[0].rect);
        let (x2, y2) = center(s0.chrome.tabs[1].rect);
        let (x3, y3) = center(s0.chrome.tabs[2].rect);

        let (down_dir, _) = v.pointer_down_at(
            PointerButtonEvent {
                x_pt: x1,
                y_pt: y1,
                button: MouseButton::Left,
                mods: Mods::default(),
                click_count: 1,
             clipboard_has_content: None },
            t0,
        );
        assert_eq!(down_dir.capture, PointerCapture::Capture);

        let (_, m1_eff) = v.pointer_move_at(x2, y2, Mods::default(), t0);
        assert_eq!(reorder_events(&m1_eff), vec![("t1".to_string(), 1)]);
        let (_, m1_dup) = v.pointer_move_at(x2, y2, Mods::default(), t0);
        assert!(reorder_events(&m1_dup).is_empty(), "same slot must not re-emit");

        let (_, m2_eff) = v.pointer_move_at(x3, y3, Mods::default(), t0);
        assert_eq!(reorder_events(&m2_eff), vec![("t1".to_string(), 2)]);
        let s_after = v
            .build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap();
        let ids: Vec<&str> = s_after
            .chrome
            .tabs
            .iter()
            .map(|t| t.tab_id.as_str())
            .collect();
        assert_eq!(ids, vec!["t2", "t3", "t1"]);

        // Spec SMF-5: stale in-flight StateSnapshot echoing the earlier drag step (t2, t1, t3)
        // must NOT bounce the actively dragged tab back while the drag is still live.
        let mut stale_ws = v.workspaces.clone();
        stale_ws[0].tab_ids = vec!["t2".into(), "t1".into(), "t3".into()];
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: stale_ws,
                tabs: v.tabs.values().cloned().collect(),
                tab_sizes: v.tab_sizes.clone(),
                active_workspace_id: v.viewed_workspace_id.clone(),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let s_stale = v
            .build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap();
        let ids_after_stale: Vec<&str> = s_stale
            .chrome
            .tabs
            .iter()
            .map(|t| t.tab_id.as_str())
            .collect();
        assert_eq!(
            ids_after_stale,
            vec!["t2", "t3", "t1"],
            "stale snapshot during active drag must preserve dragged tab position"
        );

        let (up_dir, _) = v.pointer_up_at(
            PointerButtonEvent {
                x_pt: x3,
                y_pt: y3,
                button: MouseButton::Left,
                mods: Mods::default(),
                click_count: 1,
             clipboard_has_content: None },
            t0,
        );
        assert_eq!(up_dir.capture, PointerCapture::Release);
    }

    // 2. RightClick (both platforms), macOS Ctrl+LeftClick, double-click rename, and WindowDrag ops.
    for is_macos in [true, false] {
        let platform = if is_macos {
            PlatformChrome::MacOs
        } else {
            PlatformChrome::Windows
        };
        let mut v = make_view(is_macos);
        let s = v
            .build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap();
        let (tx, ty) = center(s.chrome.tabs[1].rect);
        let (dx, dy) = center(s.chrome.drag_gap_rect);

        let (r_dir, _) = v.pointer_down_at(
            PointerButtonEvent {
                x_pt: tx,
                y_pt: ty,
                button: MouseButton::Right,
                mods: Mods::default(),
                click_count: 1,
             clipboard_has_content: None },
            t0,
        );
        assert_eq!(r_dir.capture, PointerCapture::None);
        assert!(
            v.build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
                .unwrap()
                .chrome
                .context_menu
                .is_some()
        );

        let mut v2 = make_view(is_macos);
        let _ = v2.build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0);
        let (c_dir, _) = v2.pointer_down_at(
            PointerButtonEvent {
                x_pt: tx,
                y_pt: ty,
                button: MouseButton::Left,
                mods: Mods(Mods::CTRL),
                click_count: 1,
             clipboard_has_content: None },
            t0,
        );
        let has_menu = v2
            .build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .context_menu
            .is_some();
        assert_eq!(has_menu, is_macos);
        if is_macos {
            assert_eq!(c_dir.capture, PointerCapture::None);
        }

        let mut v3 = make_view(is_macos);
        let _ = v3.build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0);
        let (d_dir, _) = v3.pointer_down_at(
            PointerButtonEvent {
                x_pt: tx,
                y_pt: ty,
                button: MouseButton::Left,
                mods: Mods::default(),
                click_count: 2,
             clipboard_has_content: None },
            t0,
        );
        assert_eq!(d_dir.capture, PointerCapture::None);
        assert!(
            v3.build_scene_at_scaled(platform, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
                .unwrap()
                .chrome
                .inline_tab_rename
                .is_some()
        );

        let (wd1, _) = v3.pointer_down_at(
            PointerButtonEvent {
                x_pt: dx,
                y_pt: dy,
                button: MouseButton::Left,
                mods: Mods::default(),
                click_count: 1,
             clipboard_has_content: None },
            t0,
        );
        let (wd2, _) = v3.pointer_down_at(
            PointerButtonEvent {
                x_pt: dx,
                y_pt: dy,
                button: MouseButton::Left,
                mods: Mods::default(),
                click_count: 2,
             clipboard_has_content: None },
            t0,
        );
        if is_macos {
            assert_eq!(wd1.window_op, Some(PointerWindowOp::BeginWindowDrag));
            assert_eq!(wd2.window_op, Some(PointerWindowOp::ZoomWindow));
        } else {
            assert_eq!(wd1.window_op, None);
            assert_eq!(wd2.window_op, None);
        }
    }

    // 3. `+` button short press creates tab, >=350ms opens SshHosts, drag-out cancels.
    let mut vp = make_view(true);
    let sp = vp
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    let (nx, ny) = center(sp.chrome.new_tab_button.rect);
    let (dx, dy) = center(sp.chrome.drag_gap_rect);
    let (nt_down, _) = vp.pointer_down_at(
        PointerButtonEvent {
            x_pt: nx,
            y_pt: ny,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert_eq!(nt_down.capture, PointerCapture::Capture);
    assert!(nt_down.wake_animation);
    let (nt_up, nt_eff) = vp.pointer_up_at(
        PointerButtonEvent {
            x_pt: nx,
            y_pt: ny,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(120),
    );
    assert_eq!(nt_up.capture, PointerCapture::Release);
    assert!(
        nt_eff
            .outbound
            .iter()
            .any(|f| matches!(f.parse_client_control().ok().flatten(), Some(ClientControl::CreateTab { .. })))
    );

    let _ = vp.pointer_down_at(
        PointerButtonEvent {
            x_pt: nx,
            y_pt: ny,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = vp.pointer_move_at(dx, dy, Mods::default(), t0 + Duration::from_millis(50));
    let _ = vp.tick_modal_timers_at(t0 + Duration::from_millis(400));
    assert!(
        vp.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .popover
            .is_none()
    );
    let _ = vp.pointer_up_at(
        PointerButtonEvent {
            x_pt: dx,
            y_pt: dy,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(410),
    );

    let _ = vp.pointer_down_at(
        PointerButtonEvent {
            x_pt: nx,
            y_pt: ny,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = vp.tick_modal_timers_at(t0 + NEW_TAB_LONG_PRESS_DELAY);
    assert!(
        vp.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .popover
            .is_some_and(|p| p.kind == PopoverKind::SshHosts)
    );
    // Clicking terminal dismisses popover and unfocuses search bar while keeping highlights.
    let _ = vp.pointer_up_at(
        PointerButtonEvent {
            x_pt: nx,
            y_pt: ny,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + NEW_TAB_LONG_PRESS_DELAY,
    );
    let (term_x, term_y) = center(sp.chrome.terminal_viewport);
    let _ = vp.pointer_down_at(
        PointerButtonEvent {
            x_pt: term_x,
            y_pt: term_y,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = vp.pointer_up_at(
        PointerButtonEvent {
            x_pt: term_x,
            y_pt: term_y,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(
        vp.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .popover
            .is_none()
    );
    let _ = vp.execute(WindowCommand::Find);
    assert!(vp.handle_text_commit("alpha"));
    assert!(vp.is_search_bar_focused());
    assert!(vp.search_match_status().1 > 0);
    let _ = vp.pointer_down_at(
        PointerButtonEvent {
            x_pt: term_x,
            y_pt: term_y,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(!vp.is_search_bar_focused());
    assert!(vp.is_search_bar_visible());
    assert!(vp.search_match_status().1 > 0);
    let _ = vp.pointer_cancel_at(t0);

    // 4. Retina 2x: build_scene_at_scaled + mouse encoding never mutate viewport_geometry or 2x-offset.
    let mut vr = make_view(true);
    let geom_before = vr.viewport_geometry();
    let sr = vr
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    assert_eq!(vr.viewport_geometry(), geom_before);
    let origin_pt = sr.terminal_snapped_grid.origin_pt();
    let cell_w_pt = sr.terminal_snapped_grid.cell_w_px / 2.0;
    let cell_h_pt = sr.terminal_snapped_grid.cell_h_px / 2.0;
    let _ = vr.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[?1000h\x1b[?1006h"),
    });
    let click_x = origin_pt.0 + 3.5 * cell_w_pt;
    let click_y = origin_pt.1 + 2.5 * cell_h_pt;
    let (r_dir, r_eff) = vr.pointer_down_at(
        PointerButtonEvent {
            x_pt: click_x,
            y_pt: click_y,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert_eq!(r_dir.capture, PointerCapture::Capture);
    assert_eq!(pty_inputs(&r_eff), vec!["\x1b[<0;4;3M".to_string()]);
    assert_eq!(vr.viewport_geometry(), geom_before);

    // 4b. Retina 2x right-click on active selection anchors ContextMenu at logical pt (not 2x px!).
    let mut v_sel = make_view(true);
    let s_sel = v_sel
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    let _ = v_sel.execute(WindowCommand::SelectAll);
    let sel_origin = s_sel.terminal_snapped_grid.origin_pt();
    let sel_x = sel_origin.0 + 4.5 * (s_sel.terminal_snapped_grid.cell_w_px / 2.0);
    let sel_y = sel_origin.1 + 3.5 * (s_sel.terminal_snapped_grid.cell_h_px / 2.0);
    let _ = v_sel.pointer_down_at(
        PointerButtonEvent {
            x_pt: sel_x,
            y_pt: sel_y,
            button: MouseButton::Right,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let cm_sel = v_sel
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap()
        .chrome
        .context_menu
        .expect("selection context menu open");
    assert!(
        (cm_sel.rect.x - sel_x).abs() <= 4.0 && (cm_sel.rect.y - sel_y).abs() <= 4.0,
        "Retina 2x selection context menu drifted from logical ({sel_x}, {sel_y}) to {:?}",
        cm_sel.rect
    );

    // 5. Discrete wheel: exact 1 notch -> 1 WheelUp event in mouse-tracking mode; pointer_cancel releases.
    let (_, w_part) = vr.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.5,
            lines_per_notch: 3,
        },
        t0,
    );
    assert!(pty_inputs(&w_part).is_empty());
    let (_, w_full) = vr.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.5,
            lines_per_notch: 3,
        },
        t0,
    );
    assert_eq!(pty_inputs(&w_full), vec!["\x1b[<64;4;3M".to_string()]);
    let (cancel_dir, cancel_eff) = vr.pointer_cancel_at(t0);
    assert_eq!(cancel_dir.capture, PointerCapture::Release);
    assert!(
        pty_inputs(&cancel_eff)
            .iter()
            .any(|s| s.starts_with("\x1b[<0;") && s.ends_with('m')),
        "pointer_cancel while terminal captured must emit release: {:?}",
        pty_inputs(&cancel_eff)
    );

    // 5b. Right-button TUI press + pointer_cancel emits Right release (button 2), never Left (0);
    //     dragging outside the viewport and releasing still emits paired TUI release.
    let (_, r_down) = vr.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Right,
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert_eq!(pty_inputs(&r_down), vec!["\x1b[<2;4;3M".to_string()]);
    let (_, r_cancel) = vr.pointer_cancel_at(t0);
    assert_eq!(
        pty_inputs(&r_cancel),
        vec!["\x1b[<2;4;3m".to_string()],
        "cancelling Right press must emit Right release, not Left"
    );

    let (_, oob_down) = vr.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Middle,
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert_eq!(pty_inputs(&oob_down), vec!["\x1b[<1;4;3M".to_string()]);
    let (_, oob_up) = vr.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Middle,
            x_pt: -50.0,
            y_pt: -50.0,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(
        pty_inputs(&oob_up)
            .iter()
            .any(|s| s.starts_with("\x1b[<1;") && s.ends_with('m')),
        "out-of-bounds release must still pair with TUI Middle press: {:?}",
        pty_inputs(&oob_up)
    );

    // 5c. Pressing an explicit URL and cancelling via pointer_cancel_at must NEVER open the URL.
    let mut vu = make_view(true);
    let _ = vu.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".into(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[2J\x1b[H\x1b]8;;https://example.com/cancel\x1b\\CLICKME\x1b]8;;\x1b\\\r\n"),
    });
    let su = vu
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    let uvp = su.chrome.terminal_viewport;
    let url_x = uvp.x + 2.0 * 8.0 + 4.0;
    let url_y = uvp.y + 4.0 + 8.0;
    let _ = vu.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: url_x,
            y_pt: url_y,
            mods: Mods(Mods::SUPER),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let (_, url_cancel_eff) = vu.pointer_cancel_at(t0);
    assert!(
        !url_cancel_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::OpenExternalUrl(_) | ClientAction::OpenLocalPath(_))),
        "pointer_cancel must not open a pending URL click: {:?}",
        url_cancel_eff.actions
    );

    // 5d. Async attachment paste into PTY is blocked while Search Bar is focused or Selection Mode is active.
    let _ = vu.execute(WindowCommand::Find);
    assert!(
        vu.encode_paste_for_tab("t1", "/tmp/a.png").is_none(),
        "focused Search Bar must block async attachment paste to PTY"
    );
    let mut vsel = make_view(true);
    let _ = vsel.execute(WindowCommand::ToggleSelectionMode);
    assert!(
        vsel.encode_paste_for_tab("t1", "/tmp/a.png").is_none(),
        "Selection Mode must block async attachment paste to PTY"
    );
    let _ = vsel.execute(WindowCommand::ToggleSelectionMode);
    assert!(
        vsel.encode_paste_for_tab("t1", "/tmp/a.png").is_some(),
        "exiting Selection Mode re-enables attachment paste to PTY"
    );

    // 5e. Spec SMF-1: idle pointer_cancel (Win32 WM_CAPTURECHANGED after normal ReleaseCapture)
    //     must NOT wipe left_click_tracker, so double-click word selection still works.
    let mut vdbl = make_view(false);
    let _ = vdbl.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".into(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[2J\x1b[Hhello world\r\n"),
    });
    let sdbl = vdbl
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    let dvp = sdbl.chrome.terminal_viewport;
    let hx = dvp.x + 1.0 * 8.0 + 4.0;
    let hy = dvp.y + 4.0 + 8.0;
    let _ = vdbl.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: hx,
            y_pt: hy,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let (up1_dir, _) = vdbl.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: hx,
            y_pt: hy,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(20),
    );
    assert_eq!(up1_dir.capture, PointerCapture::Release);
    // Simulate synchronous Win32 WM_CAPTURECHANGED triggered by ReleaseCapture().
    let _ = vdbl.pointer_cancel_at(t0 + Duration::from_millis(20));
    let _ = vdbl.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: hx,
            y_pt: hy,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(120),
    );
    let _ = vdbl.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: hx,
            y_pt: hy,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(140),
    );
    assert_eq!(
        vdbl.copy_selection().as_deref(),
        Some("hello"),
        "double-click across Win32 ReleaseCapture->WM_CAPTURECHANGED must select word"
    );

    // 5f. Spec SMF-3 & SMF-7: `+` press closing existing Popover invalidates dirty_gen,
    //     and releasing at >= 350ms before timer tick opens SshHosts instead of CreateTab.
    let mut vplus = make_view(false);
    let sp0 = vplus
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let (ws_x, ws_y) = center(sp0.chrome.workspace_button.rect);
    let (plus_x, plus_y) = center(sp0.chrome.new_tab_button.rect);
    let _ = vplus.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: ws_x,
            y_pt: ws_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = vplus
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let gen_before_plus = vplus.dirty_gen();
    let _ = vplus.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: plus_x,
            y_pt: plus_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(
        vplus.dirty_gen() > gen_before_plus,
        "`+` press closing open Workspace popover must bump dirty_gen"
    );
    let sp_after = vplus
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    assert!(sp_after.chrome.popover.is_none());
    // Release at +351ms without ticking timers first: must open SshHosts, NOT CreateTab.
    let (_, late_up_eff) = vplus.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: plus_x,
            y_pt: plus_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0 + Duration::from_millis(351),
    );
    assert!(
        late_up_eff.outbound.is_empty(),
        "releasing `+` at >=350ms must not emit CreateTab"
    );
    assert!(
        vplus
            .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .popover
            .is_some_and(|p| p.kind == PopoverKind::SshHosts),
        "releasing `+` at >=350ms before timer tick must open SshHosts popover"
    );

    // 5g. Spec SMF-4: clicking modal backdrop over a mouse-tracking TUI must NOT leak Release.
    let _ = vr.execute(WindowCommand::CommandPalette);
    let (_, bd_down) = vr.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let (_, bd_up) = vr.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: click_x,
            y_pt: click_y,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(pty_inputs(&bd_down).is_empty());
    assert!(
        pty_inputs(&bd_up).is_empty(),
        "mouse-up after dismissing modal backdrop must not leak Release to TUI: {:?}",
        pty_inputs(&bd_up)
    );

    // 5h. Spec SMF-6: TextInput in focused Search Bar suppresses Kitty Release even if
    //     focus moves to terminal before physical keyUp.
    let mut vk = make_view(true);
    let _ = vk.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".into(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[>3u"),
    });
    let sk = vk
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, t0)
        .unwrap();
    let (kx, ky) = center(sk.chrome.terminal_viewport);
    let _ = vk.execute(WindowCommand::Find);
    let (ti_out, _) = vk.handle_key_down_at(
        KeyDownInput {
            key: Some(dorat_core::keybindings::KeyCode::Char('a')),
            mods: KeyMods::NONE,
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 65,
            key_input: Some(KeyInput {
                action: KeyAction::Press,
                key: 65,
                mods: Mods(0),
                consumed_mods: Mods(0),
                composing: false,
                utf8: "a".to_string(),
                unshifted_codepoint: 'a' as u32,
            }),
         option_meta: None },
        t0,
    );
    assert_eq!(ti_out, KeyOutcome::TextInput);
    assert!(vk.handle_text_commit("a"));
    // Click terminal (unfocus Search Bar) before physical key-up.
    let _ = vk.pointer_down_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: kx,
            y_pt: ky,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let _ = vk.pointer_up_at(
        PointerButtonEvent {
            button: MouseButton::Left,
            x_pt: kx,
            y_pt: ky,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    let keyup_eff = vk.handle_key_up(KeyInput {
        action: KeyAction::Release,
        key: 65,
        mods: Mods(0),
        consumed_mods: Mods(0),
        composing: false,
        utf8: String::new(),
        unshifted_codepoint: 'a' as u32,
    });
    assert!(
        pty_inputs(&keyup_eff).is_empty(),
        "KeyUp for SearchBar TextInput after focus change must not leak Kitty Release: {:?}",
        pty_inputs(&keyup_eff)
    );

    // 5i. Spec SMF-8: editing Search Bar with no viewed tab still bumps dirty_gen.
    let mut vempty = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = vempty.execute(WindowCommand::Find);
    let empty_gen_before = vempty.dirty_gen();
    assert!(vempty.handle_text_commit("abc"));
    assert!(
        vempty.dirty_gen() > empty_gen_before,
        "Search Bar edit with no viewed replica must still bump dirty_gen"
    );

    // 6. Scroll priority: non-terminal clears accum, non-mouse fallback scrolls 3 lines, smooth sets wake_animation, modal intercepts first.
    let mut vs = make_view(false);
    let ss = vs
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let (tx, ty) = center(ss.chrome.terminal_viewport);
    let (bar_x, bar_y) = center(ss.chrome.drag_gap_rect);
    let _ = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: tx,
            y_pt: ty,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.6,
            lines_per_notch: 3,
        },
        t0,
    );
    // Moving wheel onto top bar clears accumulator.
    let _ = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: bar_x,
            y_pt: bar_y,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.0,
            lines_per_notch: 3,
        },
        t0,
    );
    let _ = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: tx,
            y_pt: ty,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.5,
            lines_per_notch: 3,
        },
        t0,
    );
    assert_eq!(vs.viewed_tab_scroll_offset(), 0);
    let _ = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: tx,
            y_pt: ty,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: None,
            discrete_notches_delta: 0.5,
            lines_per_notch: 3,
        },
        t0,
    );
    assert_eq!(vs.viewed_tab_scroll_offset(), 3);

    // Smooth scroll wakes animation.
    let mut cfg_smooth = vs.local_config.clone();
    cfg_smooth.smooth_scroll = true;
    vs.update_local_config(cfg_smooth);
    let (sm_dir, _) = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: tx,
            y_pt: ty,
            mods: Mods::default(),
            modal_delta_y_pt: 0.0,
            smooth_delta_px: Some((-32.0, false)),
            discrete_notches_delta: 0.0,
            lines_per_notch: 3,
        },
        t0,
    );
    assert!(sm_dir.wake_animation);

    // Command Palette modal intercepts scroll before terminal.
    let _ = vs.execute(WindowCommand::CommandPalette);
    let off_before_modal = vs.viewed_tab_scroll_offset();
    let sm = vs
        .build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let (mx, my) = center(sm.chrome.modal.as_ref().unwrap().modal_rect);
    let _ = vs.pointer_scroll_at(
        PointerScrollEvent {
            x_pt: mx,
            y_pt: my,
            mods: Mods::default(),
            modal_delta_y_pt: 120.0,
            smooth_delta_px: Some((64.0, true)),
            discrete_notches_delta: 2.0,
            lines_per_notch: 3,
        },
        t0,
    );
    assert_eq!(vs.viewed_tab_scroll_offset(), off_before_modal);
    assert!(
        vs.build_scene_at_scaled(PlatformChrome::Windows, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .modal
            .unwrap()
            .scroll_y
            > 0.0
    );
    let _ = KeyMods::NONE;
}

#[test]
fn test_c4_option_as_alt_gating_modes_capture_modal_and_suppressed_key_ups() {
    use dorat_client::MacosOptionMeta;
    use dorat_core::config::MacosOptionAsAlt;
    use dorat_core::keybindings::KeyMods;

    let make_view = |mode: MacosOptionAsAlt| {
        let mut cfg = Config {
            macos_option_as_alt: mode,
            ..Config::default()
        };
        cfg.keybindings.bindings.clear();
        let mut v = WindowSessionView::new(ClientKind::LocalDesktop, cfg, false, None);
        let ws = make_workspace("ws1", Some("Work"), &["t1"]);
        let tabs = vec![make_tab("t1", "ws1", "Tab 1")];
        let _ = v.handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![ws],
                tabs,
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        );
        let (_srv, snap) = make_server_snapshot_terminal("c4");
        let _ = v.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 1,
            phase: SnapshotPhase::Ready,
            data: Bytes::copy_from_slice(snap.ready_bytes()),
        });
        let _ = v.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 1,
            phase: SnapshotPhase::Finish,
            data: Bytes::new(),
        });
        let _ = v.handle_server_frame(WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\x1b[>3u"),
        });
        let _ = v.build_scene_at_scaled(
            PlatformChrome::MacOs,
            800.0,
            600.0,
            1.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        );
        v
    };
    let meta_key = |left: bool, right: bool| {
        Some(MacosOptionMeta {
            left,
            right,
            key_input: KeyInput {
                action: KeyAction::Press,
                key: 32, // 'f'
                mods: Mods(0x0004), // alt
                consumed_mods: Mods(0),
                composing: false,
                utf8: "f".to_string(),
                unshifted_codepoint: 'f' as u32,
            },
        })
    };
    let send_opt = |v: &mut WindowSessionView, left: bool, right: bool, marked: bool| {
        v.handle_key_down(KeyDownInput {
            mods: KeyMods::ALT,
            key: None,
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: marked,
            physical_key: 0,
            key_input: None,
            option_meta: meta_key(left, right),
        })
    };

    // False never promotes.
    let mut v = make_view(MacosOptionAsAlt::False);
    let (out, eff) = send_opt(&mut v, true, false, false);
    assert_eq!(out, KeyOutcome::PassThrough);
    assert!(eff.outbound.is_empty());

    // True promotes regardless of side.
    let mut v = make_view(MacosOptionAsAlt::True);
    let (out, eff) = send_opt(&mut v, true, false, false);
    assert_eq!(out, KeyOutcome::Consumed);
    assert!(!eff.outbound.is_empty());

    // Left promotes only left Option.
    let mut v = make_view(MacosOptionAsAlt::Left);
    let (out, eff) = send_opt(&mut v, false, true, false);
    assert_eq!(out, KeyOutcome::PassThrough);
    assert!(eff.outbound.is_empty());
    let (out, eff) = send_opt(&mut v, true, false, false);
    assert_eq!(out, KeyOutcome::Consumed);
    assert!(!eff.outbound.is_empty());

    // Right promotes only right Option when left is NOT pressed.
    let mut v = make_view(MacosOptionAsAlt::Right);
    let (out, eff) = send_opt(&mut v, true, true, false);
    assert_eq!(out, KeyOutcome::PassThrough);
    assert!(eff.outbound.is_empty());
    let (out, eff) = send_opt(&mut v, false, true, false);
    assert_eq!(out, KeyOutcome::Consumed);
    assert!(!eff.outbound.is_empty());

    // Focused search bar (text capture) blocks promotion.
    let mut v = make_view(MacosOptionAsAlt::True);
    let _ = v.execute(WindowCommand::Find);
    let (out, eff) = send_opt(&mut v, true, false, false);
    assert_eq!(out, KeyOutcome::TextInput);
    assert!(eff.outbound.is_empty());

    // Open modal blocks promotion.
    let mut v = make_view(MacosOptionAsAlt::True);
    let _ = v.execute(WindowCommand::OpenSettings(None));
    let (out, eff) = send_opt(&mut v, true, false, false);
    assert_eq!(out, KeyOutcome::Consumed);
    assert!(eff.outbound.is_empty());

    // Promotion happens BEFORE eff_key so suppressed_key_ups captures meta.key_input.key (32).
    let mut v = make_view(MacosOptionAsAlt::True);
    let scene = v
        .build_scene_at_scaled(
            PlatformChrome::MacOs,
            800.0,
            600.0,
            1.0,
            8.0,
            16.0,
            None,
            Instant::now(),
        )
        .unwrap();
    let (ox, oy) = scene.terminal_snapped_grid.origin_pt();
    let _ = v.pointer_down_at(
        PointerButtonEvent {
            x_pt: ox + 16.0,
            y_pt: oy + 16.0,
            button: MouseButton::Right,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        Instant::now(),
    );
    assert_eq!(send_opt(&mut v, true, false, true).0, KeyOutcome::TextInput);
    let rel = v.handle_key_up(KeyInput {
        action: KeyAction::Release,
        key: 32,
        mods: Mods(0),
        consumed_mods: Mods(0),
        composing: false,
        utf8: "f".to_string(),
        unshifted_codepoint: 'f' as u32,
    });
    assert!(
        rel.outbound.is_empty(),
        "promoted Option key_input must populate suppressed_key_ups before eff_key"
    );
}
