use std::collections::HashSet;

use dorat_client::{
    ChromeLayout, EXIT_BANNER_HEIGHT, HitTarget, IconAtlasKind, ModalAction, PlatformChrome,
    PopoverAction, PopoverKind, RectF, SettingsCategory, SnappedGrid, TERMINAL_BOTTOM_PADDING_PT,
    TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TopBarMetrics, WindowCommand,
    WindowSessionView, build_scene_with_status_anim, min_desktop_window_size, snap_terminal_grid,
};
use dorat_core::config::{Config, SshHostConfig};
use dorat_core::grid::{MIN_COLS, MIN_ROWS, ViewportTransform};
use dorat_core::history_format::WindowGeometry;
use dorat_core::icons::{
    STATUS_ICON_FRAME_COUNT, UI_ICON_COUNT, WORKSPACE_ICON_COUNT, status_icon_frame_index,
};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods, KeybindingsConfig};
use dorat_core::power::SystemPowerSnapshot;
use dorat_core::protocol::{ClientKind, ServerControl, WireFrame};
use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabMeta, Workspace};
use dorat_gui::icons_atlas::{
    APP_ICON_ICO, ICON_ATLAS_BYTE_LEN, ICON_ATLAS_DIM, ICON_TILE_PX, STATUS_ICON_ATLAS_BYTE_LEN,
    STATUS_ICON_ATLAS_DIM, STATUS_ICON_TILE_PX, UI_ICON_ATLAS_BYTE_LEN, UI_ICON_ATLAS_DIM,
    UI_ICON_TILE_PX, app_icon_png_for_workspace, resolve_workspace_app_icon_index,
    status_icon_atlas_bgra, status_icon_uv_px, ui_icon_atlas_bgra, ui_icon_uv_px,
    workspace_icon_atlas_bgra, workspace_icon_png_128, workspace_icon_uv_px,
};
use dorat_gui::win_chrome::{
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON,
    HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, SHADERS_HLSL, WINDOWS_TOAST_GROUP,
    WinRect, WinWheelScrollAction, build_toast_xml, clamp_scissor_win_rect, classify_nc_hit_test,
    classify_win_wheel_scroll, compute_cleartype_gamma_ratios, compute_maximize_client_rect,
    escape_toast_xml, snapshot_from_win32_status, vk_to_ghostty_key, win32_vk_to_key_code,
    windows_toast_tag,
};
use dorat_gui::window_state::{
    MonitorWorkArea, WINDOW_CASCADE_STEP, clamp_geometry_to_monitors, validate_external_url,
};
#[cfg(target_os = "windows")]
use dorat_gui::windows::d3d11::snap_quad_edges_px;

#[cfg(not(target_os = "windows"))]
fn snap_quad_edges_px(x: f32, y: f32, w: f32, h: f32, scale: f32) -> ([f32; 2], [f32; 2]) {
    let x0 = (x * scale).round();
    let y0 = (y * scale).round();
    let x1 = ((x + w) * scale).round();
    let y1 = ((y + h) * scale).round();
    ([x0, y0], [(x1 - x0).max(0.0), (y1 - y0).max(0.0)])
}

fn center(r: RectF) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn sample_windows_chrome(win_w: f32, win_h: f32, popover: PopoverKind) -> ChromeLayout {
    let ws = Workspace {
        id: "ws-1".to_string(),
        name: Some("Work".to_string()),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: vec!["tab-1".to_string(), "tab-2".to_string()],
        last_active_tab_id: Some("tab-1".to_string()),
    };
    let tabs = vec![
        TabMeta {
            id: "tab-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "claude".to_string(),
            initial_title: None,
            custom_title: None,
            cwd: None,
            shell: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
            runtime_status: Default::default(),
        },
        TabMeta {
            id: "tab-2".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "server".to_string(),
            initial_title: None,
            custom_title: None,
            cwd: None,
            shell: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
            runtime_status: Default::default(),
        },
    ];
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![ws],
            tabs,
            tab_sizes: std::collections::BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    match popover {
        PopoverKind::Settings => {
            let _ = view.handle_hit_target(HitTarget::SettingsButton);
        }
        PopoverKind::Workspace => {
            let _ = view.execute(WindowCommand::ToggleWorkspacePopover);
        }
        PopoverKind::SshHosts => {
            let _ = view.execute(WindowCommand::ToggleSshPopover);
        }
        PopoverKind::None => {}
    }
    view.build_scene(PlatformChrome::Windows, win_w, win_h, 8.0, 16.0, None)
        .unwrap()
        .chrome
}

#[test]
fn test_win32_hit_test_constants_match_winuser_h() {
    assert_eq!(HTCLIENT, 1);
    assert_eq!(HTCAPTION, 2);
    assert_eq!(HTMINBUTTON, 8);
    assert_eq!(HTMAXBUTTON, 9);
    assert_eq!(HTLEFT, 10);
    assert_eq!(HTRIGHT, 11);
    assert_eq!(HTTOP, 12);
    assert_eq!(HTTOPLEFT, 13);
    assert_eq!(HTTOPRIGHT, 14);
    assert_eq!(HTBOTTOM, 15);
    assert_eq!(HTBOTTOMLEFT, 16);
    assert_eq!(HTBOTTOMRIGHT, 17);
    assert_eq!(HTCLOSE, 20);
}

#[test]
fn test_maximize_client_rect_primary_monitor_and_taskbar_clamp() {
    // 1920x1080 display with 40px bottom taskbar -> work_area height 1040.
    // Windows proposes an 8px invisible frame overhang on every side at 100% DPI (4 + 4).
    let work = WinRect::new(0, 0, 1920, 1040);
    let proposed = WinRect::new(-8, -8, 1928, 1048);
    let got = compute_maximize_client_rect(proposed, work, 4, 4, 4);
    assert_eq!(got, work);

    // If Windows proposes a rect overhanging the taskbar (bottom = 1088), clamp strictly to work area.
    let proposed_over_taskbar = WinRect::new(-8, -8, 1928, 1088);
    let got_clamped = compute_maximize_client_rect(proposed_over_taskbar, work, 4, 4, 4);
    assert_eq!(got_clamped, work);
    assert_eq!(got_clamped.bottom, 1040);
}

#[test]
fn test_maximize_client_rect_multi_monitor_and_hidpi_boundaries() {
    // Right secondary monitor (1920..3840) at 150% DPI (frame=6, padded=6 -> inset=12).
    let work_right = WinRect::new(1920, 0, 3840, 1020);
    let proposed_right = WinRect::new(1908, -12, 3852, 1032);
    assert_eq!(
        compute_maximize_client_rect(proposed_right, work_right, 6, 6, 6),
        work_right
    );

    // Left secondary monitor with negative X coordinates (-2560..0) and extra overshoot:
    // must never bleed across X=0 onto the primary display.
    let work_left = WinRect::new(-2560, 0, 0, 1400);
    let proposed_left = WinRect::new(-2576, -16, 16, 1416);
    let got_left = compute_maximize_client_rect(proposed_left, work_left, 4, 4, 4);
    assert_eq!(got_left, work_left);

    // Empty/unavailable monitor work area fallback still applies frame + padded border inset.
    let fallback = compute_maximize_client_rect(
        WinRect::new(-8, -8, 1288, 728),
        WinRect::default(),
        4,
        4,
        4,
    );
    assert_eq!(fallback, WinRect::new(0, 0, 1280, 720));

    // Degenerate negative inputs must never yield inverted rects.
    let tiny = compute_maximize_client_rect(
        WinRect::new(10, 10, 12, 12),
        WinRect::default(),
        20,
        20,
        10,
    );
    assert!(tiny.right >= tiny.left);
    assert!(tiny.bottom >= tiny.top);
}

#[test]
fn test_nc_hit_test_restored_eight_way_resize_borders() {
    let win_w = 1040.0;
    let win_h = 680.0;
    let border = 6.0;
    let chrome = sample_windows_chrome(win_w, win_h, PopoverKind::None);

    // 4 corners
    assert_eq!(
        classify_nc_hit_test(1.0, 1.0, win_w, win_h, false, border, &chrome),
        HTTOPLEFT
    );
    assert_eq!(
        classify_nc_hit_test(win_w - 1.0, 1.0, win_w, win_h, false, border, &chrome),
        HTTOPRIGHT
    );
    assert_eq!(
        classify_nc_hit_test(1.0, win_h - 1.0, win_w, win_h, false, border, &chrome),
        HTBOTTOMLEFT
    );
    assert_eq!(
        classify_nc_hit_test(
            win_w - 1.0,
            win_h - 1.0,
            win_w,
            win_h,
            false,
            border,
            &chrome
        ),
        HTBOTTOMRIGHT
    );

    // 4 edges
    assert_eq!(
        classify_nc_hit_test(win_w * 0.5, 2.0, win_w, win_h, false, border, &chrome),
        HTTOP
    );
    assert_eq!(
        classify_nc_hit_test(win_w * 0.5, win_h - 2.0, win_w, win_h, false, border, &chrome),
        HTBOTTOM
    );
    assert_eq!(
        classify_nc_hit_test(2.0, win_h * 0.5, win_w, win_h, false, border, &chrome),
        HTLEFT
    );
    assert_eq!(
        classify_nc_hit_test(win_w - 2.0, win_h * 0.5, win_w, win_h, false, border, &chrome),
        HTRIGHT
    );
}

#[test]
fn test_nc_hit_test_chrome_controls_and_win11_snap_layouts_htmaxbutton() {
    let win_w = 1040.0;
    let win_h = 680.0;
    let border = 6.0;
    let chrome = sample_windows_chrome(win_w, win_h, PopoverKind::None);

    // Caption buttons: Minimize, Maximize (HTMAXBUTTON for Win11 Snap Layouts!), Close
    let c_min = chrome.caption_min.as_ref().expect("windows caption_min");
    let c_max = chrome.caption_max.as_ref().expect("windows caption_max");
    let c_close = chrome.caption_close.as_ref().expect("windows caption_close");

    let (mx, my) = center(c_min.rect);
    assert_eq!(
        classify_nc_hit_test(mx, my, win_w, win_h, false, border, &chrome),
        HTMINBUTTON
    );

    let (maxx, maxy) = center(c_max.rect);
    assert_eq!(
        classify_nc_hit_test(maxx, maxy, win_w, win_h, false, border, &chrome),
        HTMAXBUTTON
    );
    assert_eq!(
        classify_nc_hit_test(maxx, maxy, win_w, win_h, true, border, &chrome),
        HTMAXBUTTON
    );

    let (cx, cy) = center(c_close.rect);
    assert_eq!(
        classify_nc_hit_test(cx, cy, win_w, win_h, false, border, &chrome),
        HTCLOSE
    );

    // When maximized, Fitts's Law holds: top-right corner pixel (y = 0) hits HTCLOSE, not HTTOPRIGHT.
    assert_eq!(
        classify_nc_hit_test(win_w - 1.0, 0.0, win_w, win_h, true, border, &chrome),
        HTCLOSE
    );
    assert_eq!(
        classify_nc_hit_test(maxx, 0.0, win_w, win_h, true, border, &chrome),
        HTMAXBUTTON
    );

    // Empty top-bar drag gap -> HTCAPTION (native drag / Aero Snap / double-click maximize)
    assert!(chrome.drag_gap_rect.w > 10.0);
    let (dx, dy) = center(chrome.drag_gap_rect);
    assert_eq!(
        classify_nc_hit_test(dx, dy, win_w, win_h, false, border, &chrome),
        HTCAPTION
    );
    assert_eq!(
        classify_nc_hit_test(dx, dy, win_w, win_h, true, border, &chrome),
        HTCAPTION
    );

    // Interactive client controls in the fused top bar must all map to HTCLIENT.
    for rect in [
        chrome.workspace_button.rect,
        chrome.settings_button.rect,
        chrome.tabs[0].rect,
        chrome.tabs[0].close_rect,
        chrome.tabs[1].rect,
        chrome.new_tab_button.rect,
        chrome.terminal_viewport,
    ] {
        let (x, y) = center(rect);
        assert_eq!(
            classify_nc_hit_test(x, y, win_w, win_h, false, border, &chrome),
            HTCLIENT,
            "expected HTCLIENT at ({x}, {y}) for rect {rect:?}"
        );
    }

    // Maximized window bottom/left/right edges map to HTCLIENT (no resize frame).
    assert_eq!(
        classify_nc_hit_test(1.0, win_h - 1.0, win_w, win_h, true, border, &chrome),
        HTCLIENT
    );
    assert_eq!(
        classify_nc_hit_test(win_w - 1.0, win_h - 1.0, win_w, win_h, true, border, &chrome),
        HTCLIENT
    );
}

#[test]
fn test_nc_hit_test_open_popover_and_non_finite_guards() {
    let win_w = 1040.0;
    let win_h = 680.0;
    let chrome = sample_windows_chrome(win_w, win_h, PopoverKind::Workspace);
    let pop = chrome.popover.as_ref().expect("settings popover");
    let (px, py) = center(pop.rect);
    assert_eq!(
        classify_nc_hit_test(px, py, win_w, win_h, false, 6.0, &chrome),
        HTCLIENT
    );

    // Open Settings modal & backdrop must classify strictly as HTCLIENT.
    let mut modal_view =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    let _ = modal_view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Appearance)));
    let modal_chrome = modal_view
        .build_scene(PlatformChrome::Windows, win_w, win_h, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let modal_layout = modal_chrome.modal.as_ref().expect("settings modal layout");
    let (mx, my) = center(modal_layout.modal_rect);
    assert_eq!(
        classify_nc_hit_test(mx, my, win_w, win_h, false, 6.0, &modal_chrome),
        HTCLIENT
    );
    assert_eq!(
        classify_nc_hit_test(20.0, 20.0, win_w, win_h, false, 6.0, &modal_chrome),
        HTCLIENT
    );

    // Non-finite or empty window sizes fall back safely to HTCLIENT.
    assert_eq!(
        classify_nc_hit_test(f32::NAN, 10.0, win_w, win_h, false, 6.0, &chrome),
        HTCLIENT
    );
    assert_eq!(
        classify_nc_hit_test(10.0, 10.0, 0.0, 0.0, false, 6.0, &chrome),
        HTCLIENT
    );
}

#[test]
fn test_embedded_hlsl_shaders_integrity() {
    assert!(!SHADERS_HLSL.trim().is_empty());

    // Required shader entrypoints for D3DCompile
    for entrypoint in [
        "vs_quad",
        "ps_quad",
        "vs_glyph",
        "ps_glyph_cleartype",
        "ps_glyph_color",
        "ps_glyph_alpha",
    ] {
        assert!(
            SHADERS_HLSL.contains(entrypoint),
            "shaders.hlsl missing required entrypoint `{entrypoint}`"
        );
    }

    // Dual-source ClearType outputs and texture/constant buffer bindings
    for token in [
        "cbuffer FrameConstants",
        "SV_Target0",
        "SV_Target1",
        "atlas_tex",
        "atlas_sampler",
        "gamma_ratios",
    ] {
        assert!(
            SHADERS_HLSL.contains(token),
            "shaders.hlsl missing required token `{token}`"
        );
    }
}

#[test]
fn test_cleartype_gamma_ratios_and_vk_mapping() {
    let ratios = compute_cleartype_gamma_ratios(1.8);
    assert!(ratios.iter().all(|v| v.is_finite()));
    let ratios_nan = compute_cleartype_gamma_ratios(f32::NAN);
    assert_eq!(ratios, ratios_nan);

    // Verify exact upstream libghostty-vt GhosttyKey constants
    assert_eq!(vk_to_ghostty_key(0x41, false), 20); // 'A' -> GHOSTTY_KEY_A
    assert_eq!(vk_to_ghostty_key(0x5A, false), 45); // 'Z' -> GHOSTTY_KEY_Z
    assert_eq!(vk_to_ghostty_key(0x30, false), 6); // '0' -> GHOSTTY_KEY_DIGIT_0
    assert_eq!(vk_to_ghostty_key(0x08, false), 53); // VK_BACK -> BACKSPACE
    assert_eq!(vk_to_ghostty_key(0x0D, false), 58); // VK_RETURN -> ENTER
    assert_eq!(vk_to_ghostty_key(0x0D, true), 97); // extended VK_RETURN -> NUMPAD_ENTER
    assert_eq!(vk_to_ghostty_key(0x20, false), 63); // VK_SPACE -> SPACE
    assert_eq!(vk_to_ghostty_key(0x09, false), 64); // VK_TAB -> TAB
    assert_eq!(vk_to_ghostty_key(0x26, true), 78); // VK_UP -> ARROW_UP
    assert_eq!(vk_to_ghostty_key(0x28, true), 75); // VK_DOWN -> ARROW_DOWN
    assert_eq!(vk_to_ghostty_key(0x25, true), 76); // VK_LEFT -> ARROW_LEFT
    assert_eq!(vk_to_ghostty_key(0x27, true), 77); // VK_RIGHT -> ARROW_RIGHT
    assert_eq!(vk_to_ghostty_key(0x1B, false), 120); // VK_ESCAPE -> ESCAPE
    assert_eq!(vk_to_ghostty_key(0x70, false), 121); // VK_F1 -> F1
    assert_eq!(vk_to_ghostty_key(0x7B, false), 132); // VK_F12 -> F12
}

#[test]
fn test_min_desktop_window_size_80x25_and_dpi_track_scaling() {
    let metrics = TopBarMetrics::default();
    let cell_w = 8.5_f32;
    let cell_h = 17.0_f32;

    let (min_w, min_h) = min_desktop_window_size(metrics, cell_w, cell_h, false);
    let (min_w_banner, min_h_banner) = min_desktop_window_size(metrics, cell_w, cell_h, true);

    assert!((min_w - (f32::from(MIN_COLS) * cell_w + TERMINAL_SIDE_PADDING_PT * 2.0)).abs() < 1e-3);
    assert!(
        (min_h
            - (metrics.height_pt
                + TERMINAL_TOP_PADDING_PT
                + f32::from(MIN_ROWS) * cell_h
                + TERMINAL_BOTTOM_PADDING_PT))
            .abs()
            < 1e-3
    );
    assert!((min_w_banner - min_w).abs() < 1e-3);
    assert!((min_h_banner - (min_h + EXIT_BANNER_HEIGHT)).abs() < 1e-3);

    // At the exact minimum window size, Windows ChromeLayout must still fit 80x25 unscaled cells.
    let chrome = sample_windows_chrome(min_w, min_h, PopoverKind::None);
    assert!(
        chrome.terminal_viewport.w + 1e-3 >= f32::from(MIN_COLS) * cell_w,
        "viewport width {} must fit 80 cells ({})",
        chrome.terminal_viewport.w,
        f32::from(MIN_COLS) * cell_w
    );
    assert!(
        chrome.terminal_viewport.h + 1e-3 >= f32::from(MIN_ROWS) * cell_h,
        "viewport height {} must fit 25 cells ({})",
        chrome.terminal_viewport.h,
        f32::from(MIN_ROWS) * cell_h
    );

    // With an abnormal-exit banner, using min_h_banner must still fit 80x25 unscaled cells.
    let mut banner_view =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    let _ = banner_view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![Workspace {
                id: "ws-1".to_string(),
                name: Some("Work".to_string()),
                color: "#89b4fa".to_string(),
                icon: "terminal".to_string(),
                tab_ids: vec!["tab-1".to_string()],
                last_active_tab_id: Some("tab-1".to_string()),
            }],
            tabs: vec![TabMeta {
                id: "tab-1".to_string(),
                workspace_id: "ws-1".to_string(),
                title: "cmd".to_string(),
                initial_title: None,
                custom_title: None,
                cwd: None,
                shell: None,
                cols: 80,
                rows: 25,
                exit_state: TabExitState::ExitedAbnormal {
                    code: 1,
                    signal: None,
                },
                attention: false,
                agent_status: TabAgentStatus::None,
                runtime_status: Default::default(),
            }],
            tab_sizes: std::collections::BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let chrome_banner = banner_view
        .build_scene(PlatformChrome::Windows, min_w_banner, min_h_banner, cell_w, cell_h, None)
        .unwrap()
        .chrome;
    assert!(chrome_banner.exit_banner.is_some());
    assert!(chrome_banner.terminal_viewport.h + 1e-3 >= f32::from(MIN_ROWS) * cell_h);

    // Physical track size conversion across DPI scales stays >= logical min and monotonic.
    let mut prev_px = (0, 0);
    for dpi_scale in [1.0_f32, 1.25, 1.5, 2.0] {
        let px_w = ((min_w * dpi_scale).ceil() as i32).max(100);
        let px_h = ((min_h * dpi_scale).ceil() as i32).max(100);
        assert!(px_w as f32 / dpi_scale + 1e-3 >= min_w);
        assert!(px_h as f32 / dpi_scale + 1e-3 >= min_h);
        assert!(px_w > prev_px.0 && px_h > prev_px.1);
        prev_px = (px_w, px_h);
    }

    // Larger font size increases the 80x25 minimum window track size strictly.
    let (bigger_w, bigger_h) = min_desktop_window_size(metrics, cell_w * 1.25, cell_h * 1.25, false);
    assert!(bigger_w > min_w && bigger_h > min_h);
}

#[test]
fn test_embedded_icon_atlas_and_windows_app_ico_integrity() {
    assert_eq!(ICON_ATLAS_DIM, 512);
    assert_eq!(ICON_TILE_PX, 64);

    let bgra = workspace_icon_atlas_bgra();
    assert_eq!(bgra.len(), ICON_ATLAS_BYTE_LEN);

    let mut seen_origins = HashSet::new();
    for idx in 0..WORKSPACE_ICON_COUNT {
        let (ux, uy) = workspace_icon_uv_px(idx as u8);
        let ux_u = ux as u32;
        let uy_u = uy as u32;
        assert!(ux_u + ICON_TILE_PX <= ICON_ATLAS_DIM);
        assert!(uy_u + ICON_TILE_PX <= ICON_ATLAS_DIM);
        assert!(
            seen_origins.insert((ux_u, uy_u)),
            "duplicate UV tile for icon index {idx}"
        );

        let mut has_visible_alpha = false;
        for y in uy_u..(uy_u + ICON_TILE_PX) {
            for x in ux_u..(ux_u + ICON_TILE_PX) {
                if bgra[((y * ICON_ATLAS_DIM + x) * 4 + 3) as usize] > 0 {
                    has_visible_alpha = true;
                    break;
                }
            }
            if has_visible_alpha {
                break;
            }
        }
        assert!(has_visible_alpha, "workspace icon tile {idx} is completely transparent");
    }

    // Out-of-range icon index safely falls back to tile 0.
    assert_eq!(workspace_icon_uv_px(255), (0.0, 0.0));

    // Embedded Windows .ico header & directory entries must be valid and include 16px & 32px.
    assert!(APP_ICON_ICO.len() >= 6);
    let reserved = u16::from_le_bytes([APP_ICON_ICO[0], APP_ICON_ICO[1]]);
    let ico_type = u16::from_le_bytes([APP_ICON_ICO[2], APP_ICON_ICO[3]]);
    let count = usize::from(u16::from_le_bytes([APP_ICON_ICO[4], APP_ICON_ICO[5]]));
    assert_eq!(reserved, 0);
    assert_eq!(ico_type, 1);
    assert!(count >= 2);
    assert!(APP_ICON_ICO.len() >= 6 + count * 16);

    let mut sizes = Vec::with_capacity(count);
    for i in 0..count {
        let off = 6 + i * 16;
        let w = if APP_ICON_ICO[off] == 0 {
            256
        } else {
            u32::from(APP_ICON_ICO[off])
        };
        let h = if APP_ICON_ICO[off + 1] == 0 {
            256
        } else {
            u32::from(APP_ICON_ICO[off + 1])
        };
        let bytes_in_res = u32::from_le_bytes([
            APP_ICON_ICO[off + 8],
            APP_ICON_ICO[off + 9],
            APP_ICON_ICO[off + 10],
            APP_ICON_ICO[off + 11],
        ]) as usize;
        let img_offset = u32::from_le_bytes([
            APP_ICON_ICO[off + 12],
            APP_ICON_ICO[off + 13],
            APP_ICON_ICO[off + 14],
            APP_ICON_ICO[off + 15],
        ]) as usize;
        assert!(bytes_in_res > 0);
        assert!(img_offset.checked_add(bytes_in_res).is_some_and(|end| end <= APP_ICON_ICO.len()));
        sizes.push((w, h));
    }
    assert!(sizes.contains(&(16, 16)), "dorat.ico missing 16x16 entry: {sizes:?}");
    assert!(sizes.contains(&(32, 32)), "dorat.ico missing 32x32 entry: {sizes:?}");
}

#[test]
fn test_windows_chrome_icon_only_workspace_and_64_icon_picker_hit_test() {
    let win_w = 1040.0;
    let win_h = 680.0;
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![Workspace {
                id: "ws-1".to_string(),
                name: Some("Work".to_string()),
                color: "#89b4fa".to_string(),
                icon: "terminal".to_string(),
                tab_ids: vec!["tab-1".to_string()],
                last_active_tab_id: Some("tab-1".to_string()),
            }],
            tabs: vec![TabMeta {
                id: "tab-1".to_string(),
                workspace_id: "ws-1".to_string(),
                title: "shell".to_string(),
                initial_title: None,
                custom_title: None,
                cwd: None,
                shell: None,
                cols: 80,
                rows: 25,
                exit_state: TabExitState::Running,
                attention: false,
                agent_status: TabAgentStatus::None,
                runtime_status: Default::default(),
            }],
            tab_sizes: std::collections::BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let _ = view.execute(WindowCommand::ToggleWorkspacePopover);
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::ToggleWorkspaceIconPicker("ws-1".to_string()),
    ));
    let chrome = view
        .build_scene(PlatformChrome::Windows, win_w, win_h, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    assert!(chrome.workspace_button.label.is_empty());
    assert_eq!(chrome.workspace_button.icon_index, Some(0));

    let modal_ref = chrome.modal.as_ref().expect("foreground icon picker modal");
    assert_eq!(modal_ref.scroll_icon_tiles.len(), WORKSPACE_ICON_COUNT);

    for tile in &modal_ref.scroll_icon_tiles {
        let (tx, ty) = center(tile.rect);
        assert!(matches!(
            chrome.hit_test(tx, ty),
            HitTarget::ModalItem(ModalAction::WorkspaceIconPickerSelect(ref wid, _)) if wid == "ws-1"
        ));
        assert_eq!(
            classify_nc_hit_test(tx, ty, win_w, win_h, false, 6.0, &chrome),
            HTCLIENT,
            "64-icon picker modal tile must classify as HTCLIENT at ({tx}, {ty})"
        );
    }
}

#[test]
fn test_ui_icon_atlas_bgra_and_uv_bounds() {
    assert_eq!(UI_ICON_ATLAS_DIM, 256);
    assert_eq!(UI_ICON_TILE_PX, 64);
    assert_eq!(UI_ICON_ATLAS_BYTE_LEN, 256 * 256 * 4);

    let bgra = ui_icon_atlas_bgra();
    assert_eq!(bgra.len(), UI_ICON_ATLAS_BYTE_LEN);

    let mut seen_origins = HashSet::new();
    for idx in 0..UI_ICON_COUNT {
        let (ux, uy) = ui_icon_uv_px(idx as u8);
        let ux_u = ux as u32;
        let uy_u = uy as u32;
        assert!(
            ux_u + UI_ICON_TILE_PX <= UI_ICON_ATLAS_DIM,
            "UI icon {idx} X origin {ux_u} overflows 256px atlas"
        );
        assert!(
            uy_u + UI_ICON_TILE_PX <= UI_ICON_ATLAS_DIM,
            "UI icon {idx} Y origin {uy_u} overflows 256px atlas"
        );
        assert!(
            seen_origins.insert((ux_u, uy_u)),
            "duplicate UV origin for UI icon index {idx}"
        );

        let mut has_visible_alpha = false;
        for y in uy_u..(uy_u + UI_ICON_TILE_PX) {
            for x in ux_u..(ux_u + UI_ICON_TILE_PX) {
                if bgra[((y * UI_ICON_ATLAS_DIM + x) * 4 + 3) as usize] > 0 {
                    has_visible_alpha = true;
                    break;
                }
            }
            if has_visible_alpha {
                break;
            }
        }
        assert!(has_visible_alpha, "UI icon tile {idx} is completely transparent");
    }

    assert_eq!(ui_icon_uv_px(0), (0.0, 0.0));
    assert_eq!(ui_icon_uv_px(15), (192.0, 192.0));
    assert_eq!(ui_icon_uv_px(UI_ICON_COUNT as u8), (0.0, 0.0));
    assert_eq!(ui_icon_uv_px(255), (0.0, 0.0));
}

#[test]
fn test_status_icon_atlas_bgra_uv_bounds_and_scene_batching() {
    assert_eq!(STATUS_ICON_ATLAS_DIM, 512);
    assert_eq!(STATUS_ICON_TILE_PX, 64);
    assert_eq!(STATUS_ICON_ATLAS_BYTE_LEN, 512 * 512 * 4);

    let bgra = status_icon_atlas_bgra();
    assert_eq!(bgra.len(), STATUS_ICON_ATLAS_BYTE_LEN);

    let mut seen_origins = HashSet::new();
    for idx in 0..STATUS_ICON_FRAME_COUNT {
        let (ux, uy) = status_icon_uv_px(idx as u8);
        let ux_u = ux as u32;
        let uy_u = uy as u32;
        assert!(
            ux_u + STATUS_ICON_TILE_PX <= STATUS_ICON_ATLAS_DIM,
            "status frame {idx} X origin {ux_u} overflows 512px atlas"
        );
        assert!(
            uy_u + STATUS_ICON_TILE_PX <= STATUS_ICON_ATLAS_DIM,
            "status frame {idx} Y origin {uy_u} overflows 512px atlas"
        );
        assert!(
            seen_origins.insert((ux_u, uy_u)),
            "duplicate UV origin for status frame index {idx}"
        );

        let mut has_visible_alpha = false;
        for y in uy_u..(uy_u + STATUS_ICON_TILE_PX) {
            for x in ux_u..(ux_u + STATUS_ICON_TILE_PX) {
                if bgra[((y * STATUS_ICON_ATLAS_DIM + x) * 4 + 3) as usize] > 0 {
                    has_visible_alpha = true;
                    break;
                }
            }
            if has_visible_alpha {
                break;
            }
        }
        assert!(has_visible_alpha, "status frame {idx} is completely transparent");
    }

    // All 8×8 = 64 status atlas tiles (Rows 0..4 agent states + Rows 5..7 runtime states) are active.
    assert_eq!(STATUS_ICON_FRAME_COUNT, 64);
    assert_eq!(status_icon_uv_px(0), (0.0, 0.0));
    assert_eq!(status_icon_uv_px(7), (448.0, 0.0));
    assert_eq!(status_icon_uv_px(8), (0.0, 64.0));
    assert_eq!(status_icon_uv_px(39), (448.0, 256.0));
    assert_eq!(status_icon_uv_px(40), (0.0, 320.0));
    assert_eq!(status_icon_uv_px(63), (448.0, 448.0));
    assert_eq!(status_icon_uv_px(STATUS_ICON_FRAME_COUNT as u8), (0.0, 0.0));
    assert_eq!(status_icon_uv_px(255), (0.0, 0.0));

    // Verify Windows scene emits IconAtlasKind::Status alongside Workspace & Ui icons
    // with valid status atlas UVs (no shader changes needed).
    let ws = Workspace {
        id: "ws-1".to_string(),
        name: Some("Work".to_string()),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: vec!["tab-1".to_string(), "tab-2".to_string()],
        last_active_tab_id: Some("tab-1".to_string()),
    };
    let tabs = vec![
        TabMeta {
            id: "tab-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "codex".to_string(),
            initial_title: None,
            custom_title: None,
            cwd: None,
            shell: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::Working,
            runtime_status: Default::default(),
        },
        TabMeta {
            id: "tab-2".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "idle".to_string(),
            initial_title: None,
            custom_title: None,
            cwd: None,
            shell: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::Idle,
            runtime_status: Default::default(),
        },
    ];
    let mut status_view =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
    let _ = status_view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![ws],
            tabs,
            tab_sizes: std::collections::BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let chrome = status_view
        .build_scene(PlatformChrome::Windows, 1040.0, 680.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let scene = build_scene_with_status_anim(
        None,
        chrome,
        &theme,
        &palette,
        8.0,
        16.0,
        1.0,
        true,
        None,
        250,
    );
    let status_icons: Vec<_> = scene
        .overlay_icons
        .iter()
        .filter(|i| i.atlas == IconAtlasKind::Status)
        .collect();
    assert_eq!(status_icons.len(), 2);
    assert_eq!(
        status_icons[0].icon_index,
        status_icon_frame_index(TabAgentStatus::Working, 2).unwrap()
    );
    assert_eq!(
        status_icons[1].icon_index,
        status_icon_frame_index(TabAgentStatus::Idle, 1).unwrap()
    );
    assert_eq!(status_icon_uv_px(status_icons[0].icon_index), (128.0, 0.0));
    assert_eq!(status_icon_uv_px(status_icons[1].icon_index), (64.0, 256.0));
}

#[test]
fn test_window_geometry_clamp_offscreen_min_80x25_and_url_allowlist() {
    let (min_w, min_h) = min_desktop_window_size(TopBarMetrics::default(), 8.5, 17.0, false);
    let min_w = f64::from(min_w);
    let min_h = f64::from(min_h);

    let monitors = [MonitorWorkArea::new(0.0, 0.0, 1920.0, 1040.0)];

    // Disconnected secondary display coordinates must clamp cleanly back onto primary monitor.
    let offscreen = WindowGeometry {
        x: 3200.0,
        y: 220.0,
        width: 1040.0,
        height: 680.0,
        maximized: false,
        screen_hint: None,
    };
    let clamped = clamp_geometry_to_monitors(&offscreen, &monitors, min_w, min_h, 0);
    assert!(clamped.x >= 0.0 && clamped.x + clamped.width <= 1920.0);
    assert!(clamped.y >= 0.0 && clamped.y + clamped.height <= 1040.0);
    assert!(clamped.width >= min_w);
    assert!(clamped.height >= min_h);

    // Undersized saved geometry expands to at least the 80x25 desktop minimum and stays in bounds.
    let undersized = WindowGeometry {
        x: 1700.0,
        y: 900.0,
        width: 240.0,
        height: 160.0,
        maximized: false,
        screen_hint: None,
    };
    let enforced = clamp_geometry_to_monitors(&undersized, &monitors, min_w, min_h, 0);
    assert!((enforced.width - min_w).abs() < 1e-6);
    assert!((enforced.height - min_h).abs() < 1e-6);
    assert!(enforced.x >= 0.0 && enforced.x + enforced.width <= 1920.0);
    assert!(enforced.y >= 0.0 && enforced.y + enforced.height <= 1040.0);

    // Sibling window cascade offsets by +28pt per window while remaining inside monitor work area.
    let normal = WindowGeometry {
        x: 100.0,
        y: 80.0,
        width: 1040.0,
        height: 680.0,
        maximized: false,
        screen_hint: None,
    };
    let w1 = clamp_geometry_to_monitors(&normal, &monitors, min_w, min_h, 1);
    assert!((w1.x - (100.0 + WINDOW_CASCADE_STEP)).abs() < 1e-6);
    assert!((w1.y - (80.0 + WINDOW_CASCADE_STEP)).abs() < 1e-6);

    // External URL allowlist pins safe schemes only.
    assert!(validate_external_url("https://example.com/docs").is_ok());
    assert!(validate_external_url("http://localhost:8080/").is_ok());
    assert!(validate_external_url("mailto:dev@example.com").is_ok());
    assert!(validate_external_url("file:///C:/Windows/win.ini").is_err());
    assert!(validate_external_url("javascript:alert(1)").is_err());
}

#[test]
fn test_windows_shell_has_zero_native_dialogs_and_wires_v2_hooks() {
    let window_src = concat!(
        include_str!("../src/windows/window/mod.rs"),
        include_str!("../src/windows/window/lifecycle.rs"),
        include_str!("../src/windows/window/input.rs"),
        include_str!("../src/windows/window/dialogs.rs"),
    );
    for forbidden in ["prompt_text_input", "TrackPopupMenu", "PromptRenameWorkspace"] {
        assert!(
            !window_src.contains(forbidden),
            "windows/window.rs must not reference removed native dialog/menu symbol `{forbidden}`"
        );
    }
    for required in [
        "WM_SETCURSOR",
        "IDC_HAND",
        "pointer_scroll",
        "pointer_move",
        "pointer_leave",
        "pointer_cancel",
        "on_modifiers_changed",
        "ime_cursor_rect",
        "load_window_geometry",
        "save_window_geometry",
        "EnumDisplayMonitors",
        "handle_clipboard_paste",
        "handle_key_down",
        "handle_key_up",
        "handle_text_commit",
        "handle_text_preedit",
        "clear_text_preedit",
        "WM_SETICON",
        "DestroyIcon",
        "resolve_workspace_app_icon_index",
        "spawn_with_state_dir",
        "WM_SINGLE_INSTANCE",
    ] {
        assert!(
            window_src.contains(required),
            "windows/window.rs missing required v2 integration `{required}`"
        );
    }

    let d3d11_src = include_str!("../src/windows/d3d11.rs");
    for required in [
        "ScissorEnable: BOOL(1)",
        "RSSetScissorRects",
        "ui_icon_atlas_bgra",
        "IconAtlasKind::Ui",
        "status_icon_atlas_bgra",
        "status_icon_srv",
        "status_icon_uv_px",
        "IconAtlasKind::Status",
        "overlay_layers",
    ] {
        assert!(
            d3d11_src.contains(required),
            "windows/d3d11.rs missing required v2 renderer feature `{required}`"
        );
    }

    let font_src = include_str!("../src/windows/font.rs");
    assert!(font_src.contains("pub fn enumerate_monospace_fonts"));
    assert!(font_src.contains("IsMonospacedFont"));
    assert!(font_src.contains("IDWriteFactory5"));
    assert!(font_src.contains("CreateInMemoryFontFileLoader"));
    assert!(font_src.contains("GetUserDefaultLocaleName"));
    assert!(font_src.contains("match_bundled_font"));
    assert!(!font_src.contains("\"Malgun Gothic\""));
    assert!(!font_src.contains("\"Microsoft YaHei\""));
    assert!(!font_src.contains("\"Yu Gothic UI\""));
}

#[test]
fn test_win32_vk_to_key_code_mapping_and_numpad_equivalents() {
    assert_eq!(win32_vk_to_key_code(0x41), Some(KeyCode::Char('a')));
    assert_eq!(win32_vk_to_key_code(0x5A), Some(KeyCode::Char('z')));
    assert_eq!(win32_vk_to_key_code(0x30), Some(KeyCode::Char('0')));
    assert_eq!(win32_vk_to_key_code(0x39), Some(KeyCode::Char('9')));
    assert_eq!(win32_vk_to_key_code(0xBB), Some(KeyCode::Char('=')));
    assert_eq!(win32_vk_to_key_code(0xBD), Some(KeyCode::Char('-')));
    assert_eq!(win32_vk_to_key_code(0xBC), Some(KeyCode::Char(',')));
    assert_eq!(win32_vk_to_key_code(0x0D), Some(KeyCode::Enter));
    assert_eq!(win32_vk_to_key_code(0x1B), Some(KeyCode::Escape));
    assert_eq!(win32_vk_to_key_code(0x21), Some(KeyCode::PageUp));
    assert_eq!(win32_vk_to_key_code(0x22), Some(KeyCode::PageDown));
    assert_eq!(win32_vk_to_key_code(0x70), Some(KeyCode::F(1)));
    assert_eq!(win32_vk_to_key_code(0x7B), Some(KeyCode::F(12)));
    assert_eq!(win32_vk_to_key_code(0x10), None);
    assert_eq!(win32_vk_to_key_code(0x11), None);
    assert_eq!(win32_vk_to_key_code(0x12), None);

    // Numpad equivalents map to dedicated KeyCode variants and match Windows default font bindings.
    assert_eq!(win32_vk_to_key_code(0x6B), Some(KeyCode::NumpadAdd));
    assert_eq!(win32_vk_to_key_code(0x6D), Some(KeyCode::NumpadSubtract));
    assert_eq!(win32_vk_to_key_code(0x60), Some(KeyCode::Numpad0));

    let win_defaults = KeybindingsConfig::platform_defaults(false);
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBB).unwrap()),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x6B).unwrap()),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBD).unwrap()),
        Some(KeyActionId::FontSizeDecrease)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x6D).unwrap()),
        Some(KeyActionId::FontSizeDecrease)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x30).unwrap()),
        Some(KeyActionId::FontSizeReset)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x60).unwrap()),
        Some(KeyActionId::FontSizeReset)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBC).unwrap()),
        Some(KeyActionId::OpenSettings)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0x51).unwrap()
        ),
        Some(KeyActionId::QuitGui)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, true, true, false),
            win32_vk_to_key_code(0x51).unwrap()
        ),
        Some(KeyActionId::QuitStopServer)
    );
    assert_eq!(win_defaults.get(KeyActionId::MinimizeWindow), None);
    assert_eq!(
        win_defaults.match_binding(KeyMods::ALT, win32_vk_to_key_code(0x73).unwrap()),
        Some(KeyActionId::CloseWindow)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::ALT, win32_vk_to_key_code(0x0D).unwrap()),
        Some(KeyActionId::ToggleFullscreen)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0xC0).unwrap()
        ),
        Some(KeyActionId::NextWindow)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, true, false, false),
            win32_vk_to_key_code(0x31).unwrap()
        ),
        Some(KeyActionId::SelectTab1)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x56).unwrap()),
        Some(KeyActionId::Paste)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0x26).unwrap()
        ),
        Some(KeyActionId::ScrollLineUp)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0x24).unwrap()
        ),
        Some(KeyActionId::ScrollToTop)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0x23).unwrap()
        ),
        Some(KeyActionId::ScrollToBottom)
    );
    assert_eq!(
        win_defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x09).unwrap()),
        Some(KeyActionId::NextTab)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, true, true, false),
            win32_vk_to_key_code(0xBC).unwrap()
        ),
        Some(KeyActionId::ReloadConfig)
    );
}

#[test]
fn test_windows_taskbar_icon_index_resolution_and_png_generation() {
    assert_eq!(resolve_workspace_app_icon_index(None), 0);
    assert_eq!(resolve_workspace_app_icon_index(Some(0)), 0);
    assert_eq!(resolve_workspace_app_icon_index(Some(7)), 7);
    assert_eq!(resolve_workspace_app_icon_index(Some(63)), 63);
    assert_eq!(resolve_workspace_app_icon_index(Some(64)), 0);
    assert_eq!(resolve_workspace_app_icon_index(Some(99)), 0);

    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    for idx in 0..WORKSPACE_ICON_COUNT as u8 {
        let app_png = app_icon_png_for_workspace(Some(idx));
        assert!(
            app_png.len() > 64 && app_png.starts_with(&PNG_SIG),
            "app_icon_png_for_workspace({idx}) must be a valid PNG"
        );
        let tile_png = workspace_icon_png_128(idx);
        assert!(
            tile_png.len() > 64 && tile_png.starts_with(&PNG_SIG),
            "workspace_icon_png_128({idx}) must be a valid PNG"
        );
        // Verify IHDR declares 128x128 dimensions for Windows CreateIconFromResourceEx.
        let w = u32::from_be_bytes([tile_png[16], tile_png[17], tile_png[18], tile_png[19]]);
        let h = u32::from_be_bytes([tile_png[20], tile_png[21], tile_png[22], tile_png[23]]);
        assert_eq!((w, h), (128, 128), "icon {idx} PNG must be 128x128");
    }
}

#[test]
fn test_snap_quad_edges_px_adjacent_cells_at_125_and_175_dpi() {
    // 125% DPI: x0_px = 31, w_px = 13 -> logical 24.8 + 10.4 has 1-ULP f32 drift vs 35.2,
    // yet independent physical-edge snapping recovers exact adjacent edges x1 == next_x0 == 44.
    let s125 = 1.25_f32;
    let (p0, sz0) = snap_quad_edges_px(31.0 / s125, 53.0 / s125, 13.0 / s125, 21.0 / s125, s125);
    let (p1, sz1) = snap_quad_edges_px(44.0 / s125, 53.0 / s125, 13.0 / s125, 21.0 / s125, s125);
    assert_eq!(p0, [31.0, 53.0]);
    assert_eq!(sz0, [13.0, 21.0]);
    assert_eq!(p1, [44.0, 53.0]);
    assert_eq!(sz1, [13.0, 21.0]);
    assert_eq!(p0[0] + sz0[0], 44.0);
    assert_eq!(p0[0] + sz0[0], p1[0]);

    // 175% DPI: 80 adjacent 19px columns and 25 rows stay seam-free with zero gap or overlap.
    let s175 = 1.75_f32;
    for col in 0..80u32 {
        let x0 = (7.0 + col as f32 * 19.0) / s175;
        let x1 = (7.0 + (col + 1) as f32 * 19.0) / s175;
        let (pa, sza) = snap_quad_edges_px(x0, 74.0 / s175, 19.0 / s175, 34.0 / s175, s175);
        let (pb, _) = snap_quad_edges_px(x1, 74.0 / s175, 19.0 / s175, 34.0 / s175, s175);
        assert_eq!(pa[0] + sza[0], pb[0], "seam at col {col} (175% DPI)");
        assert_eq!(sza, [19.0, 34.0]);
    }
    for row in 0..25u32 {
        let y0 = (74.0 + row as f32 * 34.0) / s175;
        let y1 = (74.0 + (row + 1) as f32 * 34.0) / s175;
        let (pa, sza) = snap_quad_edges_px(7.0 / s175, y0, 19.0 / s175, 34.0 / s175, s175);
        let (pb, _) = snap_quad_edges_px(7.0 / s175, y1, 19.0 / s175, 34.0 / s175, s175);
        assert_eq!(pa[1] + sza[1], pb[1], "seam at row {row} (175% DPI)");
    }
}

#[test]
fn test_windows_mouse_physical_px_to_cell_at_175_dpi() {
    let dpi = 1.75_f32;
    let vp = RectF::new(4.0, 42.0, 1032.0, 634.0);
    let cell_w_px = 19.0_f32;
    let cell_h_px = 34.0_f32;
    let tf = ViewportTransform::unscaled(80, 25, cell_w_px / dpi, cell_h_px / dpi);
    let grid: SnappedGrid = snap_terminal_grid(vp, &tf, dpi);

    assert_eq!(grid.origin_x_px, 7.0);
    assert_eq!(grid.origin_y_px, 74.0);
    assert_eq!(grid.cell_w_px, cell_w_px);
    assert_eq!(grid.cell_h_px, cell_h_px);

    // Physical client pixel x = 482 -> (482 - 7) / 19 = 25.0 -> exact col 25.
    assert_eq!(grid.hit_test_cell_px(482.0, 74.0, 80, 25), Some((25, 0)));

    // Direct physical subtraction mirrors `forward_terminal_mouse` without DIP round-trip drift.
    let local_x_px = 482.0_f32 - grid.origin_x_px;
    let local_y_px = 74.0_f32 - grid.origin_y_px;
    assert_eq!((local_x_px / cell_w_px).floor() as u16, 25);
    assert_eq!((local_y_px / cell_h_px).floor() as u16, 0);
}

#[test]
fn test_shaders_hlsl_contains_ps_glyph_alpha_and_preserves_cleartype_color() {
    assert!(
        SHADERS_HLSL.contains("float4 ps_glyph_alpha(GlyphVSOut i) : SV_Target0"),
        "shaders.hlsl must define ps_glyph_alpha"
    );
    assert!(
        SHADERS_HLSL.contains("DualSourceOut ps_glyph_cleartype(GlyphVSOut i)"),
        "shaders.hlsl must keep ClearType dual-source pixel shader intact"
    );
    assert!(
        SHADERS_HLSL.contains("float4 ps_glyph_color(GlyphVSOut i) : SV_Target0"),
        "shaders.hlsl must keep color Emoji pixel shader intact"
    );

    let font_src = include_str!("../src/windows/font.rs");
    for required in [
        "struct TextAtlasGpu",
        "struct ColorAtlasGpu",
        "ensure_color_atlas",
        "clear_all",
        "get_or_rasterize_procedural_mask",
        "get_cached_procedural_mask",
        "get_or_rasterize_ligature",
        "get_cached_ligature",
        "symbols_face",
        "Symbols Nerd Font Mono",
    ] {
        assert!(
            font_src.contains(required),
            "windows/font.rs missing required dual-atlas / typography feature `{required}`"
        );
    }

    let d3d11_src = include_str!("../src/windows/d3d11.rs");
    for required in [
        "ps_glyph_alpha",
        "ct_linear_glyph_scratch",
        "mask_glyph_scratch",
        "procedural_mask_dims_px",
        "snap_quad_edges_px",
        "fallback_per_cell",
        "PSSetSamplers",
    ] {
        assert!(
            d3d11_src.contains(required),
            "windows/d3d11.rs missing required renderer feature `{required}`"
        );
    }

    let window_src = concat!(
        include_str!("../src/windows/window/mod.rs"),
        include_str!("../src/windows/window/lifecycle.rs"),
        include_str!("../src/windows/window/input.rs"),
        include_str!("../src/windows/window/dialogs.rs"),
    );
    for required in ["ScreenToClient", "client_pos_px"] {
        assert!(
            window_src.contains(required),
            "windows/window.rs missing required snapped hit-test integration `{required}`"
        );
    }
}

#[cfg(target_os = "windows")]
#[test]
fn test_windows_dual_atlas_lazy_color_and_clear_all_warp() {
    use dorat_gui::windows::font::{DWriteFontContext, GlyphAtlas};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext,
    };

    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .expect("WARP D3D11CreateDevice should succeed");
    }
    let device = device.expect("non-null WARP device");
    let ctx = ctx.expect("non-null WARP context");

    let font = DWriteFontContext::new("JetBrains Mono Regular", 13.0, 1.25)
        .expect("bundled JetBrains Mono DirectWrite font context should load");
    let mut atlas = GlyphAtlas::new(device, ctx, &font).expect("GlyphAtlas::new should succeed");
    assert!(
        atlas.color_srv().is_none(),
        "color_atlas must start lazily unallocated"
    );

    let ascii = atlas
        .get_or_rasterize(&font, &['A'], false, false)
        .expect("ASCII 'A' should rasterize");
    assert!(!ascii.is_color && ascii.w > 0 && ascii.h > 0);

    let lig = atlas
        .get_or_rasterize_ligature(&font, &['-', '>'], false, false)
        .expect("ligature '->' should resolve");
    assert!(!lig.fallback_per_cell && !lig.is_color && lig.w > 0 && lig.h > 0);

    let w_px = font.metrics().cell_w_px.round().max(1.0) as u32;
    let h_px = font.metrics().cell_h_px.round().max(1.0) as u32;
    let mask = atlas
        .get_or_rasterize_procedural_mask('\u{E0B0}', w_px, h_px)
        .expect("Powerline mask should rasterize");
    assert!(mask.is_mask && !mask.is_color && mask.w == w_px && mask.h == h_px);
    assert!(
        atlas.get_cached_procedural_mask('\u{E0B0}', w_px, h_px).is_some(),
        "procedural mask must hit read-only cache"
    );
    assert!(
        atlas.color_srv().is_none(),
        "non-color ASCII, ligatures, and procedural masks must NOT allocate color_atlas"
    );

    atlas.clear_all(&font).expect("clear_all should succeed");
    assert!(atlas.color_srv().is_none());
    assert!(atlas.get_cached(&['A'], false, false).is_none());
    assert!(atlas.get_cached_ligature(&['-', '>'], false, false).is_none());
    assert!(atlas.get_cached_procedural_mask('\u{E0B0}', w_px, h_px).is_none());
}

#[test]
fn test_windows_dual_ui_font_atlas_source_integration() {
    let font_src = include_str!("../src/windows/font.rs");
    for required in [
        "pub fn enumerate_all_fonts",
        "pub fn get_cached_at_height",
        "pub fn get_or_insert_at_height",
        "pub fn effective_size_for_height_px",
        "pub height_ascent_px: f32",
        "pub font_size_pt: f32",
        "pub descent_px: f32",
        "pub fn ui_font_metrics",
        "pub fn prerasterize_ui_text_run",
        "pub fn get_cached_ui_line",
        "pub fn get_cached_ui_glyph",
    ] {
        assert!(
            font_src.contains(required),
            "windows/font.rs missing dual-UI-font / height-keyed glyph feature `{required}`"
        );
    }

    let d3d11_src = include_str!("../src/windows/d3d11.rs");
    for required in [
        "pub fn new_with_ui_font",
        "pub fn update_ui_font",
        "pub fn ui_font_metrics",
        "pub fn ui_font_advance_metrics",
        "fn draw_ui_text_runs",
        "ui_font: DWriteFontContext",
        "ui_atlas: GlyphAtlas",
        "req.use_ui_font",
        "req.target_height_pt",
        "get_or_insert_at_height",
        "get_cached_at_height",
        "height_ascent_px",
    ] {
        assert!(
            d3d11_src.contains(required),
            "windows/d3d11.rs missing dual-UI-font renderer feature `{required}`"
        );
    }

    let window_src = concat!(
        include_str!("../src/windows/window/mod.rs"),
        include_str!("../src/windows/window/lifecycle.rs"),
        include_str!("../src/windows/window/input.rs"),
        include_str!("../src/windows/window/dialogs.rs"),
    );
    for required in [
        "enumerate_all_fonts",
        "set_available_all_fonts",
        "set_ui_font_metrics",
        "D3d11Renderer::new_with_ui_font",
        "update_ui_font",
        "TopBarMetrics::for_ui_font_size",
    ] {
        assert!(
            window_src.contains(required),
            "windows/window.rs missing dual-UI-font shell integration `{required}`"
        );
    }
    assert!(
        !window_src.contains("TopBarMetrics::default()"),
        "windows/window.rs must not hardcode TopBarMetrics::default()"
    );

    // Adaptive top bar scales min track height monotonically with ui_font_size.
    let (_, min_h_13) = min_desktop_window_size(
        TopBarMetrics::for_ui_font_size(13.0, false),
        8.0,
        16.0,
        false,
    );
    let (_, min_h_28) = min_desktop_window_size(
        TopBarMetrics::for_ui_font_size(28.0, false),
        8.0,
        16.0,
        false,
    );
    assert!(
        min_h_28 > min_h_13,
        "larger UI font size must increase Windows minimum desktop track height ({min_h_28} > {min_h_13})"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn test_windows_all_fonts_and_height_targeted_ui_atlas_warp() {
    use dorat_gui::windows::font::{
        DWriteFontContext, GlyphAtlas, enumerate_all_fonts, enumerate_monospace_fonts,
    };
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext,
    };

    let all_fonts = enumerate_all_fonts();
    let mono_fonts = enumerate_monospace_fonts();
    assert!(!all_fonts.is_empty(), "enumerate_all_fonts must be non-empty");
    assert!(
        all_fonts.windows(2).all(|w| w[0] < w[1]),
        "enumerate_all_fonts must be strictly sorted and deduplicated"
    );
    assert!(
        all_fonts.len() >= mono_fonts.len(),
        "all-font list ({}) should be at least as large as monospace list ({})",
        all_fonts.len(),
        mono_fonts.len()
    );

    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .expect("WARP D3D11CreateDevice should succeed");
    }
    let device = device.expect("non-null WARP device");
    let ctx = ctx.expect("non-null WARP context");

    let term_font = DWriteFontContext::new("JetBrains Mono Regular", 13.0, 1.25)
        .expect("terminal font context should load");
    let ui_font =
        DWriteFontContext::new("Segoe UI", 16.0, 1.25).expect("UI font context should load");

    let term_m = term_font.metrics();
    let ui_m = ui_font.metrics();
    assert!((term_m.font_size_pt - 13.0).abs() < 0.01);
    assert!((ui_m.font_size_pt - 16.0).abs() < 0.01);
    assert!(ui_m.ascent_px > 0.0 && ui_m.descent_px >= 0.0);
    assert!(ui_m.cell_w_dip > 0.0 && ui_m.cell_h_dip > term_m.cell_h_dip * 0.9);

    let (eff_pt, eff_em_dip, eff_ascent_px) = ui_font.effective_size_for_height_px(44);
    assert!((4.0..=128.0).contains(&eff_pt));
    assert!(eff_em_dip > 0.0);
    assert!(eff_ascent_px > 0.0 && eff_ascent_px <= 44.0);

    let mut ui_atlas =
        GlyphAtlas::new(device, ctx, &ui_font).expect("UI GlyphAtlas::new should succeed");
    let base_entry = ui_atlas
        .get_or_rasterize(&ui_font, &['W'], false, false)
        .expect("base UI glyph 'W' should rasterize");
    assert_eq!(base_entry.height_ascent_px, 0.0);
    assert!(base_entry.w > 0 && base_entry.h > 0);

    let tall_entry = ui_atlas
        .get_or_insert_at_height(&ui_font, &['W'], false, false, 44)
        .expect("height-targeted UI glyph 'W' at 44px should rasterize");
    assert!(tall_entry.height_ascent_px > 0.0 && tall_entry.height_ascent_px <= 44.0);
    assert!(tall_entry.w > 0 && tall_entry.h > base_entry.h);
    assert!(
        ui_atlas.get_cached_at_height(&['W'], false, false, 44).is_some(),
        "height-targeted glyph must hit read-only cache"
    );
    assert!(
        ui_atlas.get_cached_at_height(&['W'], false, false, 60).is_none(),
        "different target height must not collide in cache"
    );

    ui_atlas.clear_all(&ui_font).expect("clear_all should succeed");
    assert!(ui_atlas.get_cached(&['W'], false, false).is_none());
    assert!(ui_atlas.get_cached_at_height(&['W'], false, false, 44).is_none());
}

#[test]
fn test_windows_toast_tag_bounded_16_chars_and_xml_escaped() {
    assert_eq!(WINDOWS_TOAST_GROUP, "dorat");

    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let agent_slot = format!("a:{uuid}");
    let task_slot = format!("t:{uuid}");
    let manual_slot = format!("m:{uuid}");
    let other_slot = "a:660e8400-e29b-41d4-a716-446655440001";
    let long_slot = format!("custom:{}", "x".repeat(256));

    let tag_a = windows_toast_tag(&agent_slot);
    let tag_t = windows_toast_tag(&task_slot);
    let tag_m = windows_toast_tag(&manual_slot);
    let tag_other = windows_toast_tag(other_slot);
    let tag_long = windows_toast_tag(&long_slot);

    for tag in [&tag_a, &tag_t, &tag_m, &tag_other, &tag_long] {
        assert!(
            !tag.is_empty() && tag.len() <= 16 && tag.is_ascii(),
            "toast tag `{tag}` must be non-empty ASCII and <= 16 bytes"
        );
    }

    // Deterministic across repeated calls.
    assert_eq!(tag_a, windows_toast_tag(&agent_slot));
    assert_eq!(tag_t, windows_toast_tag(&task_slot));

    // Distinguishes prefixes and distinct slot IDs.
    assert!(tag_a.starts_with("a_"));
    assert!(tag_t.starts_with("t_"));
    assert!(tag_m.starts_with("m_"));
    assert!(tag_long.starts_with("n_"));
    assert_ne!(tag_a, tag_t);
    assert_ne!(tag_a, tag_m);
    assert_ne!(tag_t, tag_m);
    assert_ne!(tag_a, tag_other);

    // Strict XML escaping and control-character stripping.
    let raw = "A & B <tag attr=\"x\" 'y'>\0\x07\x1b\nok";
    let escaped = escape_toast_xml(raw);
    assert_eq!(
        escaped,
        "A &amp; B &lt;tag attr=&quot;x&quot; &apos;y&apos;&gt;\nok"
    );

    let xml = build_toast_xml(
        "Claude <Code> & Co",
        Some("  Repo \"main\"  "),
        "Run 'cargo test' > all",
    );
    assert!(xml.contains("<binding template=\"ToastGeneric\">"));
    assert!(xml.contains("<text>Claude &lt;Code&gt; &amp; Co</text>"));
    assert!(xml.contains("<text>Repo &quot;main&quot;</text>"));
    assert!(xml.contains("<text>Run &apos;cargo test&apos; &gt; all</text>"));

    // Blank subtitle omits the middle <text> node.
    let xml_no_sub = build_toast_xml("Title", Some("   "), "Body");
    assert_eq!(xml_no_sub.matches("<text>").count(), 2);
}

#[test]
fn win32_power_status_mapping_covers_ac_battery_unknown_and_saver() {
    // Battery, saver off -> on_external_power = false, low_power_mode = false.
    assert_eq!(
        snapshot_from_win32_status(0, 0, 1),
        SystemPowerSnapshot {
            on_external_power: false,
            low_power_mode: false,
            thermal_throttle: false,
        }
    );
    // Battery with Battery Saver on -> on_external_power = false, low_power_mode = true.
    assert_eq!(
        snapshot_from_win32_status(0, 1, 2),
        SystemPowerSnapshot {
            on_external_power: false,
            low_power_mode: true,
            thermal_throttle: false,
        }
    );
    // AC online, Battery Saver off -> Full power snapshot.
    assert_eq!(
        snapshot_from_win32_status(1, 0, 1),
        SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        }
    );
    // AC online, Battery Saver on -> low_power_mode = true.
    assert_eq!(
        snapshot_from_win32_status(1, 1, 1),
        SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: true,
            thermal_throttle: false,
        }
    );
    // Unknown AC status (255) -> never spuriously throttles.
    assert_eq!(
        snapshot_from_win32_status(255, 0, 255),
        SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        }
    );
    // Desktop / VM with no system battery (`battery_flag = 128`) -> always on external power.
    assert_eq!(
        snapshot_from_win32_status(0, 0, 128),
        SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        }
    );
    assert_eq!(
        snapshot_from_win32_status(1, 0, 128),
        SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        }
    );
}

#[test]
fn windows_wheel_high_res_vs_notched_classification() {
    // High-res precision touchpad / wheel (0 < |delta| < 120) -> direct sub-row pixel delta.
    assert_eq!(
        classify_win_wheel_scroll(15, true, false, 3, 16.0),
        WinWheelScrollAction::HighResPx(6.0)
    );
    assert_eq!(
        classify_win_wheel_scroll(-30, true, false, 3, 16.0),
        WinWheelScrollAction::HighResPx(-12.0)
    );

    // Standard notched wheel (|delta| >= 120) -> smooth-scroll wheel easing.
    assert_eq!(
        classify_win_wheel_scroll(120, true, false, 3, 16.0),
        WinWheelScrollAction::NotchedSmoothPx(48.0)
    );
    assert_eq!(
        classify_win_wheel_scroll(-120, true, false, 3, 16.0),
        WinWheelScrollAction::NotchedSmoothPx(-48.0)
    );
    assert_eq!(
        classify_win_wheel_scroll(240, true, false, 3, 16.0),
        WinWheelScrollAction::NotchedSmoothPx(96.0)
    );

    // Mouse-tracking / alt-screen, smooth_scroll disabled, or zero delta -> discrete accumulation.
    assert_eq!(
        classify_win_wheel_scroll(15, true, true, 3, 16.0),
        WinWheelScrollAction::DiscreteAccumulate
    );
    assert_eq!(
        classify_win_wheel_scroll(120, true, true, 3, 16.0),
        WinWheelScrollAction::DiscreteAccumulate
    );
    assert_eq!(
        classify_win_wheel_scroll(15, false, false, 3, 16.0),
        WinWheelScrollAction::DiscreteAccumulate
    );
    assert_eq!(
        classify_win_wheel_scroll(0, true, false, 3, 16.0),
        WinWheelScrollAction::DiscreteAccumulate
    );
}

#[test]
fn test_d3d11_scissor_rect_clamping_and_zero_area_skip() {
    // Normal clip at 1.0x DPI.
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(4.0, 42.0, 1032.0, 634.0), 1.0, 1040, 680),
        Some(WinRect::new(4, 42, 1036, 676))
    );
    // Fractional 1.5x DPI rounds outward (floor top-left, ceil bottom-right) and clamps to target.
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(3.5, 41.5, 100.0, 50.0), 1.5, 1920, 1080),
        Some(WinRect::new(5, 62, 156, 138))
    );
    // Partially out-of-bounds rect clamps strictly inside [0..phys_w, 0..phys_h].
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(-10.0, -5.0, 50.0, 40.0), 1.0, 100, 100),
        Some(WinRect::new(0, 0, 40, 35))
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(80.0, 90.0, 50.0, 50.0), 1.0, 100, 100),
        Some(WinRect::new(80, 90, 100, 100))
    );
    // Zero-area, negative, offscreen, or non-finite rects return None so terminal passes skip safely.
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(10.0, 10.0, 0.0, 50.0), 1.0, 100, 100),
        None
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(10.0, 10.0, 50.0, -1.0), 1.0, 100, 100),
        None
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(120.0, 10.0, 50.0, 50.0), 1.0, 100, 100),
        None
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(f32::NAN, 10.0, 50.0, 50.0), 1.0, 100, 100),
        None
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(10.0, 10.0, 50.0, 50.0), 0.0, 100, 100),
        None
    );
    assert_eq!(
        clamp_scissor_win_rect(RectF::new(10.0, 10.0, 50.0, 50.0), 1.0, 0, 100),
        None
    );
}

#[test]
fn test_windows_ssh_popover_settings_and_new_default_keybindings() {
    // Track 1 & Track 4 Windows default keybindings resolve cleanly via win32_vk_to_key_code.
    let win_defaults = KeybindingsConfig::platform_defaults(false);
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, true, true, false),
            win32_vk_to_key_code(0x54).unwrap() // VK_T -> Ctrl+Alt+Shift+T
        ),
        Some(KeyActionId::ReopenClosedTab)
    );
    assert_eq!(
        win_defaults.match_binding(
            KeyMods::new(true, false, true, false),
            win32_vk_to_key_code(0x53).unwrap() // VK_S -> Ctrl+Shift+S
        ),
        Some(KeyActionId::OpenSshMenu)
    );

    // PopoverKind::SshHosts & SettingsCategory::Ssh render cleanly and classify as HTCLIENT.
    let mut cfg = Config::default();
    cfg.ssh_hosts.push(SshHostConfig {
        title: "Prod Bastion".to_string(),
        command: "ssh prod@bastion.example.com".to_string(),
    });
    let mut ssh_view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, false, None);
    let _ = ssh_view.execute(WindowCommand::ToggleSshPopover);
    let pop_chrome = ssh_view
        .build_scene(PlatformChrome::Windows, 1040.0, 680.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let pop = pop_chrome.popover.as_ref().expect("ssh hosts popover");
    let (px, py) = center(pop.rect);
    assert_eq!(
        classify_nc_hit_test(px, py, 1040.0, 680.0, false, 6.0, &pop_chrome),
        HTCLIENT
    );

    let _ = ssh_view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Ssh)));
    let modal_chrome = ssh_view
        .build_scene(PlatformChrome::Windows, 1040.0, 680.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let modal_layout = modal_chrome.modal.as_ref().expect("ssh settings modal");
    let (mx, my) = center(modal_layout.modal_rect);
    assert_eq!(
        classify_nc_hit_test(mx, my, 1040.0, 680.0, false, 6.0, &modal_chrome),
        HTCLIENT
    );
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let scene = build_scene_with_status_anim(
        None,
        modal_chrome,
        &theme,
        &palette,
        8.0,
        16.0,
        1.0,
        true,
        None,
        0,
    );
    assert!(!scene.overlay_layers.is_empty());
}

#[test]
fn test_windows_wave3_tracks_1_to_7_source_integration() {
    let window_src = concat!(
        include_str!("../src/windows/window/mod.rs"),
        include_str!("../src/windows/window/lifecycle.rs"),
        include_str!("../src/windows/window/input.rs"),
        include_str!("../src/windows/window/dialogs.rs"),
    );
    for required in [
        // Track 1 + P0-2 (unified via WindowSessionView pointer state machine)
        "pointer_down",
        "pointer_move",
        "pointer_up",
        "pointer_scroll",
        "pointer_leave",
        "pointer_cancel",
        "WM_CANCELMODE",
        // Track 2
        "notifications::deliver_notification",
        "notifications::withdraw_notifications",
        "notifications::cleanup_window_notifications",
        // Track 3
        "DragAcceptFiles",
        "WM_DROPFILES",
        "HdropGuard",
        "DragQueryFileW",
        "DragFinish",
        "RegisterClipboardFormatW",
        "read_clipboard_payload",
        "CloseClipboard",
        "handle_clipboard_paste",
        // Track 6
        "WM_POWERBROADCAST",
        "PBT_APMPOWERSTATUSCHANGE",
        "PBT_APMRESUMEAUTOMATIC",
        "PBT_APMRESUMESUSPEND",
        "TIMER_POWER_DEBOUNCE",
        "TIMER_FRAME_PACE",
        "SPI_GETWHEELSCROLLLINES",
        "classify_win_wheel_scroll",
        "set_power_tier",
        // Track 7
        "open_local_path",
    ] {
        assert!(
            window_src.contains(required),
            "windows/window.rs missing required Wave 3 integration `{required}`"
        );
    }

    let d3d11_src = include_str!("../src/windows/d3d11.rs");
    for required in [
        "terminal_clip_rect",
        "terminal_overlay_quads",
        "clamp_scissor_win_rect",
        "RSSetScissorRects",
    ] {
        assert!(
            d3d11_src.contains(required),
            "windows/d3d11.rs missing required Track 6 scissor integration `{required}`"
        );
    }

    let notif_src = include_str!("../src/windows/notifications.rs");
    for required in [
        "ToastNotification",
        "SetTag",
        "SetGroup",
        "RemoveGroupedTagWithId",
        "Shell_NotifyIconW",
        "FlashWindowEx",
        "windows_toast_tag",
        "escape_toast_xml",
    ] {
        assert!(
            notif_src.contains(required),
            "windows/notifications.rs missing required Track 2 symbol `{required}`"
        );
    }

    let power_src = include_str!("../src/windows/power.rs");
    for required in ["GetSystemPowerStatus", "snapshot_from_win32_status"] {
        assert!(
            power_src.contains(required),
            "windows/power.rs missing required Track 6 symbol `{required}`"
        );
    }

    let mod_src = include_str!("../src/windows/mod.rs");
    assert!(mod_src.contains("pub mod notifications;"));
    assert!(mod_src.contains("pub mod power;"));
}
