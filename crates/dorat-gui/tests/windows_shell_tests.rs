use std::collections::HashSet;

use dorat_client::{
    ActiveModal, ChromeLayout, ChromeViewState, EXIT_BANNER_HEIGHT, HitTarget, IconAtlasKind,
    ModalAction, PlatformChrome, PopoverKind, RectF, SettingsCategory, SettingsFields,
    TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TopBarMetrics,
    build_scene_with_status_anim, min_desktop_window_size,
};
use dorat_core::config::Config;
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::history_format::WindowGeometry;
use dorat_core::icons::{
    STATUS_ICON_FRAME_COUNT, UI_ICON_COUNT, WORKSPACE_ICON_COUNT, status_icon_frame_index,
};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods, KeybindingsConfig};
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
    HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, SHADERS_HLSL, WinRect,
    classify_nc_hit_test, compute_cleartype_gamma_ratios, compute_maximize_client_rect,
    vk_to_ghostty_key, win32_vk_to_key_code,
};
use dorat_gui::window_state::{
    MonitorWorkArea, WINDOW_CASCADE_STEP, clamp_geometry_to_monitors, validate_external_url,
};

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
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
        },
        TabMeta {
            id: "tab-2".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "server".to_string(),
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
        },
    ];
    let state = ChromeViewState {
        workspaces: vec![ws],
        active_workspace_id: Some("ws-1".to_string()),
        tabs,
        active_tab_id: Some("tab-1".to_string()),
        popover,
        ..ChromeViewState::default()
    };
    ChromeLayout::compute(PlatformChrome::Windows, win_w, win_h, &state)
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
    let chrome = sample_windows_chrome(win_w, win_h, PopoverKind::Settings);
    let pop = chrome.popover.as_ref().expect("settings popover");
    let (px, py) = center(pop.rect);
    assert_eq!(
        classify_nc_hit_test(px, py, win_w, win_h, false, 6.0, &chrome),
        HTCLIENT
    );

    // Open Settings modal & backdrop must classify strictly as HTCLIENT.
    let modal_state = ChromeViewState {
        active_modal: ActiveModal::Settings {
            category: SettingsCategory::Appearance,
            scroll_y: 0.0,
            recording_action: None,
            pending_conflict: None,
            fields: Box::new(SettingsFields::from_config(&Config::default())),
            confirm_clear_history: false,
            confirm_stop_server: false,
            save_feedback: None,
        },
        ..ChromeViewState::default()
    };
    let modal_chrome = ChromeLayout::compute(PlatformChrome::Windows, win_w, win_h, &modal_state);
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
    let mut state_banner = ChromeViewState {
        workspaces: vec![Workspace {
            id: "ws-1".to_string(),
            name: Some("Work".to_string()),
            color: "#89b4fa".to_string(),
            icon: "terminal".to_string(),
            tab_ids: vec!["tab-1".to_string()],
            last_active_tab_id: Some("tab-1".to_string()),
        }],
        active_workspace_id: Some("ws-1".to_string()),
        tabs: vec![TabMeta {
            id: "tab-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "cmd".to_string(),
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::ExitedAbnormal {
                code: 1,
                signal: None,
            },
            attention: false,
            agent_status: TabAgentStatus::None,
        }],
        active_tab_id: Some("tab-1".to_string()),
        ..ChromeViewState::default()
    };
    state_banner.metrics = metrics;
    let chrome_banner =
        ChromeLayout::compute(PlatformChrome::Windows, min_w_banner, min_h_banner, &state_banner);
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
    let state = ChromeViewState {
        workspaces: vec![Workspace {
            id: "ws-1".to_string(),
            name: Some("Work".to_string()),
            color: "#89b4fa".to_string(),
            icon: "terminal".to_string(),
            tab_ids: vec!["tab-1".to_string()],
            last_active_tab_id: Some("tab-1".to_string()),
        }],
        active_workspace_id: Some("ws-1".to_string()),
        tabs: vec![TabMeta {
            id: "tab-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "shell".to_string(),
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
        }],
        active_tab_id: Some("tab-1".to_string()),
        active_modal: ActiveModal::WorkspaceIconPicker {
            workspace_id: "ws-1".to_string(),
            workspace_name: "Work".to_string(),
            current_icon: "terminal".to_string(),
            scroll_y: 0.0,
        },
        ..ChromeViewState::default()
    };

    let chrome = ChromeLayout::compute(PlatformChrome::Windows, win_w, win_h, &state);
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

    // Rows 5..7 (y = 320..512) must remain completely transparent.
    for y in (5 * STATUS_ICON_TILE_PX)..STATUS_ICON_ATLAS_DIM {
        for x in 0..STATUS_ICON_ATLAS_DIM {
            assert_eq!(
                bgra[((y * STATUS_ICON_ATLAS_DIM + x) * 4 + 3) as usize],
                0,
                "padding row pixel ({x}, {y}) must be transparent"
            );
        }
    }

    assert_eq!(status_icon_uv_px(0), (0.0, 0.0));
    assert_eq!(status_icon_uv_px(7), (448.0, 0.0));
    assert_eq!(status_icon_uv_px(8), (0.0, 64.0));
    assert_eq!(status_icon_uv_px(39), (448.0, 256.0));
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
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::Working,
        },
        TabMeta {
            id: "tab-2".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "idle".to_string(),
            custom_title: None,
            cwd: None,
            cols: 80,
            rows: 25,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::Idle,
        },
    ];
    let chrome = ChromeLayout::compute(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        &ChromeViewState {
            workspaces: vec![ws],
            active_workspace_id: Some("ws-1".to_string()),
            tabs,
            active_tab_id: Some("tab-1".to_string()),
            ..ChromeViewState::default()
        },
    );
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
    let window_src = include_str!("../src/windows/window.rs");
    for forbidden in ["prompt_text_input", "TrackPopupMenu", "PromptRenameWorkspace"] {
        assert!(
            !window_src.contains(forbidden),
            "windows/window.rs must not reference removed native dialog/menu symbol `{forbidden}`"
        );
    }
    for required in [
        "WM_SETCURSOR",
        "IDC_HAND",
        "handle_modal_scroll",
        "on_modifiers_changed",
        "clear_url_hover",
        "SetFontPreview",
        "RequestFontList",
        "OpenExternalUrl",
        "MinimizeWindow",
        "ime_cursor_rect",
        "load_window_geometry",
        "save_window_geometry",
        "EnumDisplayMonitors",
        "begin_inline_tab_rename",
        "handle_paste_text",
        "handle_copy_request",
        "handle_text_commit",
        "handle_text_preedit",
        "clear_text_preedit",
        "inline_tab_rename.is_some()",
        "committed_cell_dip",
        "preview_resized_dirty",
        "TIMER_STATUS_ANIM",
        "arm_status_anim_timer",
        "disarm_status_anim_timer",
        "make_render_key_at",
        "prepare_scene_at",
        "WM_SETICON",
        "DestroyIcon",
        "resolve_workspace_app_icon_index",
        "spawn_with_state_dir",
        "SwitchToLocalMode",
        "SwitchToRemoteMode",
        "ParkRemoteTransport",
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
