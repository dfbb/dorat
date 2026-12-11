use dorat_client::{ChromeLayout, ChromeViewState, PlatformChrome, PopoverKind, RectF};
use dorat_core::workspace::{TabExitState, TabMeta, Workspace};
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
