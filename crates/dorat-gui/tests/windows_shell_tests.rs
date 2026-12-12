use std::collections::HashSet;

use dorat_client::{
    ChromeLayout, ChromeViewState, EXIT_BANNER_HEIGHT, HitTarget, PlatformChrome, PopoverAction,
    PopoverKind, RectF, TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT,
    TERMINAL_TOP_PADDING_PT, TopBarMetrics, min_desktop_window_size,
};
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::icons::WORKSPACE_ICON_COUNT;
use dorat_core::workspace::{TabExitState, TabMeta, Workspace};
use dorat_gui::icons_atlas::{
    APP_ICON_ICO, ICON_ATLAS_BYTE_LEN, ICON_ATLAS_DIM, ICON_TILE_PX, workspace_icon_atlas_bgra,
    workspace_icon_uv_px,
};
use dorat_gui::win_chrome::{
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON,
    HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, SHADERS_HLSL, WinRect,
    classify_nc_hit_test, compute_cleartype_gamma_ratios, compute_maximize_client_rect,
    vk_to_ghostty_key,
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
            exit_state: TabExitState::Running,
            attention: false,
        },
        TabMeta {
            id: "tab-2".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "server".to_string(),
            custom_title: None,
            cwd: None,
            exit_state: TabExitState::Running,
            attention: false,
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
            exit_state: TabExitState::ExitedAbnormal {
                code: 1,
                signal: None,
            },
            attention: false,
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
            exit_state: TabExitState::Running,
            attention: false,
        }],
        active_tab_id: Some("tab-1".to_string()),
        popover: PopoverKind::Workspace,
        icon_picker_workspace: Some("ws-1".to_string()),
        ..ChromeViewState::default()
    };

    let chrome = ChromeLayout::compute(PlatformChrome::Windows, win_w, win_h, &state);
    assert!(chrome.workspace_button.label.is_empty());
    assert_eq!(chrome.workspace_button.icon_index, Some(0));

    let pop = chrome.popover.as_ref().expect("workspace popover open");
    let icon_tiles: Vec<_> = pop
        .items
        .iter()
        .filter(|b| matches!(b.target, HitTarget::PopoverItem(PopoverAction::SelectWorkspaceIcon(_, _))))
        .collect();
    assert_eq!(icon_tiles.len(), WORKSPACE_ICON_COUNT);

    for tile in icon_tiles {
        let (tx, ty) = center(tile.rect);
        assert_eq!(
            classify_nc_hit_test(tx, ty, win_w, win_h, false, 6.0, &chrome),
            HTCLIENT,
            "64-icon picker tile must classify as HTCLIENT at ({tx}, {ty})"
        );
    }
}
