#![cfg(target_os = "macos")]

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dorat_client::{
    ChromeLayout, GlyphKind, GlyphRequest, IconAtlasKind, IconInstance,
    OverlayLayer, PlatformChrome, QuadInstance, RectF, SceneFrame, SceneRenderOpts, SnappedGrid,
    UiTextRun, WindowSessionView, build_scene, build_scene_with_opts, rasterize_procedural_mask,
};
use dorat_core::{Rgb, is_nerd_font_symbol};
use dorat_core::config::{Config, PowerSavingMode};
use dorat_core::protocol::{ClientKind, ServerControl, WireFrame};
use dorat_core::grid::ViewportTransform;
use dorat_core::icons::{UiIconId, status_icon_frame_index, workspace_icon_index};
use dorat_core::power::PowerPolicyState;
use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabMeta, Workspace};
use dorat_gui::macos::font::{
    AtlasKind, CoreTextFontAtlas, INITIAL_ATLAS_SIZE, enumerate_all_fonts,
    enumerate_monospace_fonts,
};
use dorat_gui::macos::metal::{MAX_SURFACE_SLOTS, MetalRenderer};
use dorat_gui::macos::notifications::{
    MacNotificationCenter, build_osascript_args, is_app_bundle, withdraw_notifications,
};
use dorat_gui::macos::power::{MacPowerMonitor, read_system_power_snapshot};
use dorat_gui::macos::window::{
    MacosTitlebarDoubleClickAction, decode_workspace_app_icon_image, macos_keycode_to_ghostty_key,
    resolve_active_macos_app_icon_index, resolve_macos_titlebar_double_click_action,
};
use dorat_vt::{RenderState, Terminal, TerminalConfig};
use smallvec::smallvec;

fn pixel_bgra(buf: &[u8], bpr: usize, x: u32, y: u32) -> [u8; 4] {
    let off = (y as usize) * bpr + (x as usize) * 4;
    [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
}

fn rgb_close(bgra: [u8; 4], expected: Rgb, tol: u8) -> bool {
    bgra[2].abs_diff(expected.r) <= tol
        && bgra[1].abs_diff(expected.g) <= tol
        && bgra[0].abs_diff(expected.b) <= tol
}

/// Strictly offscreen headless-safe test (NEVER initializes `NSApplication` or `NSWindow`,
/// safe in SSH `Background` sessions without WindowServer):
/// 1. Resolves CoreText monospace font metrics `(cell_w_px, cell_h_px)` and rasterizes
///    ASCII `'A'`, wide CJK `'中'`, and multi-codepoint ZWJ Emoji `'👨‍💻'` with non-zero pixels.
/// 2. Creates a 3-slot `IOSurface`-backed `MetalRenderer`, renders real `SceneFrame`s across
///    all 3 slots with non-blocking `DispatchSemaphore` + `addCompletedHandler` completion
///    (zero `waitUntilCompleted`), then locks `IOSurface` to read back pixels verifying the
///    36pt topbar color at `y=10` and non-background rendered glyph pixels.
#[test]
fn test_coretext_atlas_and_metal_iosurface_offscreen_render() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    // 1. CoreText font metrics & grapheme rasterization (ASCII, CJK, ZWJ Emoji)
    let metrics = renderer.font_metrics();
    assert!(metrics.cell_w_px > 0, "cell_w_px must be positive");
    assert!(metrics.cell_h_px > 0, "cell_h_px must be positive");
    assert!(metrics.ascent_px > 0.0, "ascent_px must be positive");
    assert!(metrics.descent_px >= 0.0, "descent_px must be non-negative");

    let glyph_a = renderer
        .font_atlas()
        .rasterize_grapheme(&['A'], false, false)
        .expect("ASCII 'A' should rasterize");
    assert!(glyph_a.width_px > 0 && glyph_a.height_px > 0);
    assert!(!glyph_a.is_color, "'A' should use grayscale atlas");
    assert!(
        glyph_a.pixels.iter().any(|&p| p > 0),
        "ASCII 'A' bitmap must contain non-zero coverage pixels"
    );

    let glyph_cjk = renderer
        .font_atlas()
        .rasterize_grapheme(&['中'], false, false)
        .expect("CJK '中' should rasterize via CoreText fallback");
    assert!(glyph_cjk.width_px > 0 && glyph_cjk.height_px > 0);
    assert!(!glyph_cjk.is_color, "'中' should use grayscale atlas");
    assert!(
        glyph_cjk.pixels.iter().any(|&p| p > 0),
        "CJK '中' bitmap must contain non-zero coverage pixels"
    );

    // Multi-codepoint ZWJ Emoji: U+1F468 (man) + U+200D (ZWJ) + U+1F4BB (laptop) = 👨‍💻
    let zwj_emoji = ['\u{1F468}', '\u{200D}', '\u{1F4BB}'];
    let glyph_emoji = renderer
        .font_atlas()
        .rasterize_grapheme(&zwj_emoji, false, false)
        .expect("ZWJ Emoji '👨‍💻' should rasterize via Apple Color Emoji fallback");
    assert!(glyph_emoji.width_px > 0 && glyph_emoji.height_px > 0);
    assert!(
        glyph_emoji.is_color,
        "ZWJ Emoji '👨‍💻' must be detected as a color glyph"
    );
    assert_eq!(
        glyph_emoji.pixels.len(),
        (glyph_emoji.width_px as usize) * (glyph_emoji.height_px as usize) * 4
    );
    assert!(
        glyph_emoji
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|bgra| bgra[3] > 0),
        "ZWJ Emoji '👨‍💻' bitmap must contain non-zero alpha pixels"
    );

    // 2. Build a real SceneFrame from dorat-vt Terminal + dorat-client ChromeLayout
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            cell_w_px: metrics.cell_w_px,
            cell_h_px: metrics.cell_h_px,
            scrollback_max_bytes: 1024 * 1024,
            continuation_max_bytes: 65536,
            resize_pull_scrollback: true,
            enable_write_pty: false,
            is_dark: true,
        },
        None,
    )
    .expect("create VT terminal");
    term.vt_write("Hello 中 👨‍💻\r\n".as_bytes());

    let mut render_state = RenderState::new().expect("create RenderState");
    let vt_frame = render_state
        .update(&term)
        .expect("extract RenderFrame from VT");

    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    assert_ne!(
        palette.bar_bg, theme.background,
        "topbar color should contrast with terminal background"
    );

    let win_w = 800.0_f32;
    let win_h = 520.0_f32;
    let mut chrome_view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = chrome_view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![Workspace {
                id: "ws-1".to_string(),
                name: Some("Dev".to_string()),
                color: "#89b4fa".to_string(),
                icon: "terminal".to_string(),
                tab_ids: vec!["tab-1".to_string()],
                last_active_tab_id: Some("tab-1".to_string()),
            }],
            tabs: vec![TabMeta {
                id: "tab-1".to_string(),
                workspace_id: "ws-1".to_string(),
                title: "zsh".to_string(),
                initial_title: None,
                custom_title: None,
                cwd: None,
                shell: None,
                attention: false,
                agent_status: TabAgentStatus::None,
                runtime_status: Default::default(),
                exit_state: TabExitState::Running,
                cols: 80,
                rows: 25,
            }],
            tab_sizes: std::collections::BTreeMap::new(),
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    );
    let chrome = chrome_view
        .build_scene(PlatformChrome::MacOs, win_w, win_h, metrics.cell_w_pt(), metrics.cell_h_pt(), None)
        .unwrap()
        .chrome;
    assert!((chrome.topbar_rect.h - 36.0).abs() < 0.01);

    let scene = build_scene(
        Some(&vt_frame),
        chrome,
        &theme,
        &palette,
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        1.0,
        true,
        None,
    );
    assert!(!scene.glyphs.is_empty(), "SceneFrame should emit terminal glyphs");

    // 3. Render 3 frames to exercise the full 3-slot IOSurface rotation with semaphore completion
    let mut seen_slots = HashSet::new();
    let mut last_frame = None;
    for _ in 0..MAX_SURFACE_SLOTS {
        let frame = renderer
            .render_offscreen(&scene)
            .expect("render_offscreen should succeed")
            .expect("IOSurface slot should be available");
        assert!(
            frame.wait_completed(Duration::from_secs(5)),
            "GPU completion semaphore must signal via addCompletedHandler"
        );
        seen_slots.insert(frame.slot_index());
        last_frame = Some(frame);
    }

    assert_eq!(
        renderer.allocated_slot_count(),
        MAX_SURFACE_SLOTS,
        "MetalRenderer should allocate all 3 IOSurface rotation slots"
    );
    assert_eq!(
        seen_slots.len(),
        MAX_SURFACE_SLOTS,
        "3 consecutive frames should rotate across all 3 distinct IOSurface slots"
    );

    // 4. Lock IOSurface & verify pixel contents at topbar y=10pt and terminal glyph row
    let final_frame = last_frame.expect("last frame exists");
    let (w_px, h_px, bpr, pixels) = final_frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    assert_eq!(w_px, (win_w * scale).round() as u32);
    assert_eq!(h_px, (win_h * scale).round() as u32);

    // Sample topbar at logical (20pt, 10pt) — inside the left traffic-lights empty topbar span.
    let topbar_x = (20.0 * scale) as u32;
    let topbar_y = (10.0 * scale) as u32;
    let topbar_px = pixel_bgra(&pixels, bpr, topbar_x, topbar_y);
    assert!(
        rgb_close(topbar_px, palette.bar_bg, 2) && topbar_px[3] >= 250,
        "expected topbar BGRA near {:?} at y=10pt (px y={topbar_y}), got {:?}",
        palette.bar_bg,
        topbar_px
    );

    // Scan first terminal row inside `terminal_viewport` for rendered glyphs.
    let row_x0 = (scene.chrome.terminal_viewport.x * scale).floor() as u32;
    let row_y0 = (scene.chrome.terminal_viewport.y * scale).floor() as u32;
    let row_y1 = ((scene.chrome.terminal_viewport.y + metrics.cell_h_pt()) * scale)
        .ceil()
        .min(h_px as f32) as u32;
    let row_x1 = ((scene.chrome.terminal_viewport.x + metrics.cell_w_pt() * 16.0) * scale)
        .ceil()
        .min(w_px as f32) as u32;
    let mut non_bg_pixels = 0usize;
    for y in row_y0..row_y1 {
        for x in row_x0..row_x1 {
            let px = pixel_bgra(&pixels, bpr, x, y);
            if !rgb_close(px, theme.background, 4) {
                non_bg_pixels += 1;
            }
        }
    }
    assert!(
        non_bg_pixels > 40,
        "expected visible non-background glyph pixels in terminal row 0, found only {non_bg_pixels}"
    );

    // 5. Verify desktop strictly 1:1 unscaled rendering (no font shrinking) & resize reallocation
    let small_w = 360.0_f32;
    let small_h = 220.0_f32;
    let small_chrome = chrome_view
        .build_scene(PlatformChrome::MacOs, small_w, small_h, metrics.cell_w_pt(), metrics.cell_h_pt(), None)
        .unwrap()
        .chrome;
    let small_scene = build_scene(
        Some(&vt_frame),
        small_chrome,
        &theme,
        &palette,
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        1.0,
        true,
        None,
    );
    assert!(
        (small_scene.terminal_viewport_transform.scale - 1.0).abs() < 1e-6,
        "desktop scene must remain strictly 1:1 unscaled (got scale={})",
        small_scene.terminal_viewport_transform.scale
    );
    let small_frame = renderer
        .render_offscreen(&small_scene)
        .expect("scaled offscreen render should succeed")
        .expect("slot should be available after resize");
    assert!(
        small_frame.wait_completed(Duration::from_secs(5)),
        "scaled frame GPU completion semaphore must signal"
    );
    assert_eq!(small_frame.width_px(), (small_w * scale).round() as u32);
    assert_eq!(small_frame.height_px(), (small_h * scale).round() as u32);

    // 6. Verify macOS keyCode -> GhosttyKey mapping
    assert_eq!(macos_keycode_to_ghostty_key(0x00), 20); // A
    assert_eq!(macos_keycode_to_ghostty_key(0x24), 58); // Enter
    assert_eq!(macos_keycode_to_ghostty_key(0x35), 120); // Escape
    assert_eq!(macos_keycode_to_ghostty_key(0x7E), 78); // ArrowUp
    assert_eq!(macos_keycode_to_ghostty_key(0x7A), 121); // F1
}

/// Verifies missing font-family fallback to Menlo/SF Mono and dynamic atlas growth
/// (`1024x1024 -> 2048x2048`) under heavy CJK glyph load without dropping glyphs.
#[test]
fn test_coretext_fallback_and_atlas_dynamic_growth() {
    let mut atlas = CoreTextFontAtlas::new("NonExistentDoratFontXYZ", 36.0, 2.0)
        .expect("missing font family must gracefully fall back to Menlo/SF Mono");
    let metrics = atlas.metrics();
    assert!(metrics.cell_w_px > 0 && metrics.cell_h_px > 0);
    assert_eq!(atlas.gray_atlas_size(), INITIAL_ATLAS_SIZE);

    // Insert enough large CJK glyphs at 72px physical height to exceed 1024x1024 and trigger 2048x2048 growth.
    let mut inserted = 0usize;
    for cp in 0x4E00u32..0x4F20u32 {
        if let Some(ch) = char::from_u32(cp)
            && let Some(entry) = atlas.get_or_insert(&[ch], false, false)
            && !entry.is_empty()
        {
            inserted += 1;
        }
    }
    assert!(inserted > 200, "should pack >200 CJK glyphs without dropping");
    assert!(
        atlas.gray_atlas_size() >= 2048 && atlas.gray_grows() >= 1,
        "gray atlas should grow from 1024 to >=2048 when full (size={}, grows={})",
        atlas.gray_atlas_size(),
        atlas.gray_grows()
    );
}

/// Regression test for rapid burst output (`df`-style line-buffered bursts):
/// when all 3 `IOSurface` slots saturate mid-burst, deferred frames must never be permanently
/// dropped — the completion callback must signal `on_deferred_wake` and a subsequent render
/// must succeed and present the final scene contents cleanly.
#[test]
fn test_metal_burst_deferral_signals_wake_and_presents_final_frame() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed");
    let metrics = renderer.font_metrics();

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            cell_w_px: metrics.cell_w_px,
            cell_h_px: metrics.cell_h_px,
            scrollback_max_bytes: 1024 * 1024,
            continuation_max_bytes: 65536,
            resize_pull_scrollback: true,
            enable_write_pty: false,
            is_dark: true,
        },
        None,
    )
    .expect("create VT terminal");
    let mut render_state = RenderState::new().expect("create RenderState");

    let theme_mid = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette_mid = derive_chrome_palette(&theme_mid);
    let theme_final = resolve_theme_spec("Catppuccin Latte", false, &[]);
    let palette_final = derive_chrome_palette(&theme_final);
    assert_ne!(theme_mid.background, theme_final.background);

    let win_w = 800.0_f32;
    let win_h = 520.0_f32;
    let chrome = ChromeLayout::initial(PlatformChrome::MacOs, win_w, win_h, Config::default().ui_font_size);

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb: Arc<dyn Fn() + Send + Sync> = {
        let wc = Arc::clone(&wake_count);
        Arc::new(move || {
            wc.fetch_add(1, Ordering::AcqRel);
        })
    };

    // Rapidly fire a burst of 24 frames (simulating line-buffered `df` output) without awaiting
    // GPU completion between frames. Some frames will saturate the 3-slot IOSurface pool and
    // return `Ok(None)` (deferred).
    let mut frames = Vec::new();
    let mut deferred_hits = 0usize;
    for i in 0..24 {
        term.vt_write(format!("filesystem-{i:02}  1000000  500000  500000  50%  /mnt/{i}\r\n").as_bytes());
        let vt_frame = render_state.update(&term).expect("update RenderState");
        let scene = build_scene(
            Some(&vt_frame),
            chrome.clone(),
            &theme_mid,
            &palette_mid,
            metrics.cell_w_pt(),
            metrics.cell_h_pt(),
            1.0,
            true,
            None,
        );
        match renderer
            .render_offscreen_with_wake(&scene, Some(Arc::clone(&wake_cb)))
            .expect("render_offscreen_with_wake should not error")
        {
            Some(f) => frames.push(f),
            None => deferred_hits += 1,
        }
    }

    // Drain all in-flight frames so completion handlers run and signal deferred wake.
    for f in &frames {
        assert!(
            f.wait_completed(Duration::from_secs(5)),
            "in-flight GPU frame must complete"
        );
    }
    if deferred_hits > 0 {
        // Give the completion handler a short moment to fire `wake_cb` after signaling sem.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while wake_count.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            wake_count.load(Ordering::Acquire) >= 1,
            "deferred burst frame must trigger deferred wake callback (deferred_hits={deferred_hits})"
        );
    }

    // Now render the final distinct frame (simulating forced rebuild after deferred wakeup) and
    // confirm its pixels land on the IOSurface (not stuck on an earlier intermediate frame).
    term.vt_write(b"prompt:~ > \r\n");
    let final_vt = render_state.update(&term).expect("update final RenderState");
    let final_scene = build_scene(
        Some(&final_vt),
        chrome,
        &theme_final,
        &palette_final,
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        1.0,
        true,
        None,
    );
    let final_frame = renderer
        .render_offscreen_with_wake(&final_scene, Some(Arc::clone(&wake_cb)))
        .expect("final render should succeed")
        .expect("slot must be available after burst drains");
    assert!(final_frame.wait_completed(Duration::from_secs(5)));
    let (_w, _h, bpr, pixels) = final_frame
        .read_pixels_bgra()
        .expect("final frame readback should succeed");
    let topbar_px = pixel_bgra(&pixels, bpr, (20.0 * scale) as u32, (10.0 * scale) as u32);
    assert!(
        rgb_close(topbar_px, palette_final.bar_bg, 3),
        "final frame must show updated final topbar {:?}, got {:?} (deferred_hits={deferred_hits}, wakes={})",
        palette_final.bar_bg,
        topbar_px,
        wake_count.load(Ordering::Acquire)
    );
    let bottom_text: String = final_vt
        .rows_data
        .iter()
        .flat_map(|r| r.cells.iter())
        .flat_map(|c| c.grapheme.iter())
        .collect();
    assert!(
        bottom_text.contains("prompt:~ >"),
        "final VT render state must include final scrolled prompt"
    );

    // Verify macOS titlebar double-click respects `AppleActionOnDoubleClick` defaults.
    assert_eq!(
        resolve_macos_titlebar_double_click_action(None),
        MacosTitlebarDoubleClickAction::Zoom
    );
    assert_eq!(
        resolve_macos_titlebar_double_click_action(Some("Maximize")),
        MacosTitlebarDoubleClickAction::Zoom
    );
    assert_eq!(
        resolve_macos_titlebar_double_click_action(Some("Fill")),
        MacosTitlebarDoubleClickAction::Zoom
    );
    assert_eq!(
        resolve_macos_titlebar_double_click_action(Some("Minimize")),
        MacosTitlebarDoubleClickAction::Minimize
    );
    assert_eq!(
        resolve_macos_titlebar_double_click_action(Some("None")),
        MacosTitlebarDoubleClickAction::None
    );
}

/// Verifies the embedded 512x512 64-icon workspace sprite atlas uploads cleanly to Metal and
/// renders distinct non-background RGBA pixels for icon `0` (`terminal`) and icon `7` (`rocket`).
#[test]
fn test_metal_renders_workspace_icons_from_atlas() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    let icon_terminal = workspace_icon_index("terminal");
    let icon_rocket = workspace_icon_index("rocket");
    assert_eq!(icon_terminal, 0, "default 'terminal' icon must be index 0");
    assert_eq!(icon_rocket, 7, "'rocket' icon must be index 7");

    let win_w = 200.0_f32;
    let win_h = 80.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );
    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: Vec::new(),
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: vec![
            IconInstance {
                x: 20.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: icon_terminal,
                alpha: 1.0,
                atlas: IconAtlasKind::Workspace,
            },
            IconInstance {
                x: 100.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: icon_rocket,
                alpha: 1.0,
                atlas: IconAtlasKind::Workspace,
            },
        ],
        overlay_layers: Vec::new(),
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("render_offscreen with overlay_icons should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for icon atlas render"
    );

    let (w_px, h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    assert_eq!(w_px, (win_w * scale).round() as u32);
    assert_eq!(h_px, (win_h * scale).round() as u32);

    let patch_dim = (32.0 * scale) as u32; // 64px
    let icon0_x0 = (20.0 * scale) as u32; // 40px
    let icon7_x0 = (100.0 * scale) as u32; // 200px
    let icon_y0 = (20.0 * scale) as u32; // 40px

    let mut non_bg_icon0 = 0usize;
    let mut non_bg_icon7 = 0usize;
    let mut diff_pixels = 0usize;
    for dy in 0..patch_dim {
        for dx in 0..patch_dim {
            let p0 = pixel_bgra(&pixels, bpr, icon0_x0 + dx, icon_y0 + dy);
            let p7 = pixel_bgra(&pixels, bpr, icon7_x0 + dx, icon_y0 + dy);
            if p0[0] > 10 || p0[1] > 10 || p0[2] > 10 {
                non_bg_icon0 += 1;
            }
            if p7[0] > 10 || p7[1] > 10 || p7[2] > 10 {
                non_bg_icon7 += 1;
            }
            if p0[0].abs_diff(p7[0]) > 8
                || p0[1].abs_diff(p7[1]) > 8
                || p0[2].abs_diff(p7[2]) > 8
            {
                diff_pixels += 1;
            }
        }
    }

    assert!(
        non_bg_icon0 > 200,
        "icon 0 ('terminal') should render non-background pixels, found only {non_bg_icon0}"
    );
    assert!(
        non_bg_icon7 > 200,
        "icon 7 ('rocket') should render non-background pixels, found only {non_bg_icon7}"
    );
    assert!(
        diff_pixels > 200,
        "icon 0 ('terminal') and icon 7 ('rocket') must produce distinct rendered pixels (diff={diff_pixels})"
    );

    // Verify untouched background between the two icons remains pure black clear color.
    for y in icon_y0..(icon_y0 + patch_dim) {
        for x in 120..180 {
            let bg = pixel_bgra(&pixels, bpr, x, y);
            assert!(
                bg[0] == 0 && bg[1] == 0 && bg[2] == 0 && bg[3] >= 250,
                "expected clear black background between icons at ({x}, {y}), got {bg:?}"
            );
        }
    }
}

/// Verifies Metal hardware scissor clipping on `SceneFrame.overlay_layers`:
/// 1. Pixels (both quads and glyphs) outside `clip_rect` are strictly discarded.
/// 2. Zero-area (`w == 0`) and completely out-of-bounds `clip_rect` layers are skipped cleanly
///    with zero Metal validation/GPU errors.
/// 3. Full-surface scissor is restored after each clipped layer so subsequent unclipped layers
///    render outside the previous clip rect.
#[test]
fn test_metal_overlay_layer_scissor_clipping_and_zero_area_skip() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    let win_w = 240.0_f32;
    let win_h = 160.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );

    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: Vec::new(),
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: Vec::new(),
        overlay_layers: vec![
            // Layer 0: Clipped to [40..120, 30..90]pt with full-window red quad + inside/outside glyphs.
            OverlayLayer {
                clip_rect: Some(RectF::new(40.0, 30.0, 80.0, 60.0)),
                quads: vec![QuadInstance {
                    x: 0.0,
                    y: 0.0,
                    w: win_w,
                    h: win_h,
                    color: [1.0, 0.0, 0.0, 1.0],
                    radius: 0.0,
                }],
                glyphs: vec![
                    GlyphRequest {
                        x: 50.0,
                        y: 40.0,
                        grapheme: smallvec!['W'],
                        cell_span: 1,
                        color: [1.0, 1.0, 1.0, 1.0],
                        bold: false,
                        italic: false,
                        scale: 1.0,
                        kind: GlyphKind::Text,
                        draw_constraint_cells: 1,
                        use_ui_font: false,
                        target_height_pt: None,
                    },
                    GlyphRequest {
                        x: 150.0,
                        y: 40.0,
                        grapheme: smallvec!['W'],
                        cell_span: 1,
                        color: [1.0, 1.0, 1.0, 1.0],
                        bold: false,
                        italic: false,
                        scale: 1.0,
                        kind: GlyphKind::Text,
                        draw_constraint_cells: 1,
                        use_ui_font: false,
                        target_height_pt: None,
                    },
                ],
                ui_texts: Vec::new(),
                icons: Vec::new(),
            },
            // Layer 1: Zero-area clip rect must be skipped cleanly (never draw green or error).
            OverlayLayer {
                clip_rect: Some(RectF::new(10.0, 10.0, 0.0, 50.0)),
                quads: vec![QuadInstance {
                    x: 0.0,
                    y: 0.0,
                    w: win_w,
                    h: win_h,
                    color: [0.0, 1.0, 0.0, 1.0],
                    radius: 0.0,
                }],
                glyphs: Vec::new(),
                ui_texts: Vec::new(),
                icons: Vec::new(),
            },
            // Layer 2: Out-of-bounds clip rect clamps to zero area and must skip cleanly.
            OverlayLayer {
                clip_rect: Some(RectF::new(500.0, 500.0, 40.0, 40.0)),
                quads: vec![QuadInstance {
                    x: 0.0,
                    y: 0.0,
                    w: win_w,
                    h: win_h,
                    color: [0.0, 1.0, 0.0, 1.0],
                    radius: 0.0,
                }],
                glyphs: Vec::new(),
                ui_texts: Vec::new(),
                icons: Vec::new(),
            },
            // Layer 3: Unclipped layer after clipped layer verifies full-surface scissor restoration.
            OverlayLayer {
                clip_rect: None,
                quads: vec![QuadInstance {
                    x: 180.0,
                    y: 110.0,
                    w: 30.0,
                    h: 30.0,
                    color: [0.0, 0.0, 1.0, 1.0],
                    radius: 0.0,
                }],
                glyphs: Vec::new(),
                ui_texts: Vec::new(),
                icons: Vec::new(),
            },
        ],
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("render_offscreen with scissored overlay layers should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for scissored overlay layer render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly without scissor validation error"
    );

    let (w_px, h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    assert_eq!(w_px, (win_w * scale).round() as u32);
    assert_eq!(h_px, (win_h * scale).round() as u32);

    // Inside Layer 0 clip rect (90pt, 70pt) -> pure red (away from glyph at 50,40).
    let inside_red = pixel_bgra(&pixels, bpr, (90.0 * scale) as u32, (70.0 * scale) as u32);
    assert!(
        rgb_close(inside_red, Rgb::new(255, 0, 0), 2) && inside_red[3] >= 250,
        "expected red inside Layer 0 clip_rect, got {inside_red:?}"
    );

    // Outside Layer 0 clip rect on all 4 sides (including where clipped glyph 'W' sits at 150,40) -> black.
    for (pt_x, pt_y) in [
        (10.0_f32, 50.0_f32),
        (80.0, 10.0),
        (154.0, 48.0),
        (80.0, 120.0),
    ] {
        let px = pixel_bgra(&pixels, bpr, (pt_x * scale) as u32, (pt_y * scale) as u32);
        assert!(
            rgb_close(px, Rgb::new(0, 0, 0), 2),
            "expected clipped-out region at ({pt_x}pt, {pt_y}pt) to stay black, got {px:?}"
        );
    }

    // Inside Layer 0 glyph area (50..65pt, 40..60pt): white glyph 'W' must produce bright G/B pixels.
    let mut glyph_pixels = 0usize;
    for y in ((40.0 * scale) as u32)..((60.0 * scale) as u32) {
        for x in ((50.0 * scale) as u32)..((65.0 * scale) as u32) {
            let px = pixel_bgra(&pixels, bpr, x, y);
            if px[0] > 40 && px[1] > 40 {
                glyph_pixels += 1;
            }
        }
    }
    assert!(
        glyph_pixels > 10,
        "expected visible white overlay_layer glyph pixels inside clip_rect, found only {glyph_pixels}"
    );

    // Inside Layer 3 unclipped blue quad (195pt, 125pt) -> pure blue (proves scissor restored).
    let restored_blue = pixel_bgra(&pixels, bpr, (195.0 * scale) as u32, (125.0 * scale) as u32);
    assert!(
        rgb_close(restored_blue, Rgb::new(0, 0, 255), 2) && restored_blue[3] >= 250,
        "expected blue in unclipped Layer 3 after scissor restore, got {restored_blue:?}"
    );
}

/// Verifies the embedded 256x256 16-icon UI control atlas (`IconAtlasKind::Ui`) uploads cleanly
/// to Metal and renders distinct non-background pixels for `UiIconId::Settings` (in base
/// `overlay_icons`) and `UiIconId::Trash` (in `overlay_layers`).
#[test]
fn test_metal_renders_ui_icons_from_atlas() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    let win_w = 200.0_f32;
    let win_h = 80.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );

    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: Vec::new(),
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: vec![IconInstance {
            x: 20.0,
            y: 20.0,
            w: 32.0,
            h: 32.0,
            icon_index: UiIconId::Settings.index(),
            alpha: 1.0,
            atlas: IconAtlasKind::Ui,
        }],
        overlay_layers: vec![OverlayLayer {
            clip_rect: None,
            quads: Vec::new(),
            glyphs: Vec::new(),
            ui_texts: Vec::new(),
            icons: vec![IconInstance {
                x: 100.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: UiIconId::Trash.index(),
                alpha: 1.0,
                atlas: IconAtlasKind::Ui,
            }],
        }],
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("render_offscreen with UI icons should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for UI icon atlas render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly for UI icon atlas render"
    );

    let (_w_px, _h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");

    let patch_dim = (32.0 * scale) as u32;
    let settings_x0 = (20.0 * scale) as u32;
    let trash_x0 = (100.0 * scale) as u32;
    let icon_y0 = (20.0 * scale) as u32;

    let mut non_bg_settings = 0usize;
    let mut non_bg_trash = 0usize;
    let mut diff_pixels = 0usize;
    for dy in 0..patch_dim {
        for dx in 0..patch_dim {
            let ps = pixel_bgra(&pixels, bpr, settings_x0 + dx, icon_y0 + dy);
            let pt = pixel_bgra(&pixels, bpr, trash_x0 + dx, icon_y0 + dy);
            if ps[0] > 10 || ps[1] > 10 || ps[2] > 10 {
                non_bg_settings += 1;
            }
            if pt[0] > 10 || pt[1] > 10 || pt[2] > 10 {
                non_bg_trash += 1;
            }
            if ps[0].abs_diff(pt[0]) > 8
                || ps[1].abs_diff(pt[1]) > 8
                || ps[2].abs_diff(pt[2]) > 8
            {
                diff_pixels += 1;
            }
        }
    }

    assert!(
        non_bg_settings > 150,
        "UiIconId::Settings should render non-background pixels, found only {non_bg_settings}"
    );
    assert!(
        non_bg_trash > 150,
        "UiIconId::Trash should render non-background pixels, found only {non_bg_trash}"
    );
    assert!(
        diff_pixels > 150,
        "UiIconId::Settings and UiIconId::Trash must produce distinct rendered pixels (diff={diff_pixels})"
    );
}

/// Verifies the embedded 512x512 40-frame status icon atlas (`IconAtlasKind::Status`) uploads
/// cleanly to Metal without shader changes, batches cleanly alongside `IconAtlasKind::Ui`, and
/// renders distinct non-background pixels for `Working` and `Done` frames.
#[test]
fn test_metal_renders_status_icons_from_atlas() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    let win_w = 240.0_f32;
    let win_h = 80.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );

    let working_f0 = status_icon_frame_index(TabAgentStatus::Working, 0).unwrap();
    let done_f3 = status_icon_frame_index(TabAgentStatus::Done, 3).unwrap();

    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: Vec::new(),
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: vec![
            IconInstance {
                x: 20.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: working_f0,
                alpha: 1.0,
                atlas: IconAtlasKind::Status,
            },
            IconInstance {
                x: 180.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: UiIconId::Close.index(),
                alpha: 1.0,
                atlas: IconAtlasKind::Ui,
            },
        ],
        overlay_layers: vec![OverlayLayer {
            clip_rect: None,
            quads: Vec::new(),
            glyphs: Vec::new(),
            ui_texts: Vec::new(),
            icons: vec![IconInstance {
                x: 100.0,
                y: 20.0,
                w: 32.0,
                h: 32.0,
                icon_index: done_f3,
                alpha: 1.0,
                atlas: IconAtlasKind::Status,
            }],
        }],
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("render_offscreen with status icons should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for status icon atlas render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly for status icon atlas render"
    );

    let (_w_px, _h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");

    let patch_dim = (32.0 * scale) as u32;
    let working_x0 = (20.0 * scale) as u32;
    let done_x0 = (100.0 * scale) as u32;
    let icon_y0 = (20.0 * scale) as u32;

    let mut non_bg_working = 0usize;
    let mut non_bg_done = 0usize;
    let mut diff_pixels = 0usize;
    for dy in 0..patch_dim {
        for dx in 0..patch_dim {
            let pw = pixel_bgra(&pixels, bpr, working_x0 + dx, icon_y0 + dy);
            let pd = pixel_bgra(&pixels, bpr, done_x0 + dx, icon_y0 + dy);
            if pw[0] > 10 || pw[1] > 10 || pw[2] > 10 {
                non_bg_working += 1;
            }
            if pd[0] > 10 || pd[1] > 10 || pd[2] > 10 {
                non_bg_done += 1;
            }
            if pw[0].abs_diff(pd[0]) > 8
                || pw[1].abs_diff(pd[1]) > 8
                || pw[2].abs_diff(pd[2]) > 8
            {
                diff_pixels += 1;
            }
        }
    }

    assert!(
        non_bg_working > 150,
        "Working status icon should render non-background pixels, found only {non_bg_working}"
    );
    assert!(
        non_bg_done > 150,
        "Done status icon should render non-background pixels, found only {non_bg_done}"
    );
    assert!(
        diff_pixels > 150,
        "Working and Done status icons must produce distinct rendered pixels (diff={diff_pixels})"
    );
}

/// Verifies CoreText monospace font enumeration works headless, returns deduplicated sorted
/// family names, excludes hidden `.`-prefixed system fonts, and always includes `"Menlo"`.
#[test]
fn test_coretext_enumerate_monospace_fonts() {
    let fonts = enumerate_monospace_fonts();
    assert!(!fonts.is_empty(), "enumerate_monospace_fonts must not be empty");
    assert!(
        fonts.iter().any(|f| f == "Menlo"),
        "enumerate_monospace_fonts must include Menlo (got {fonts:?})"
    );
    assert!(
        fonts
            .iter()
            .all(|f| !f.trim().is_empty() && !f.starts_with('.')),
        "enumerate_monospace_fonts must exclude empty and hidden '.'-prefixed fonts"
    );
    assert!(
        fonts.windows(2).all(|w| w[0] < w[1]),
        "enumerate_monospace_fonts must be strictly sorted and deduplicated"
    );
}

/// Verifies dynamic macOS Dock/application icon resolution and real AppKit `NSImage::initWithData`
/// decoding for all 64 workspace icons (0 = default dorat icon, 1..63 = upscaled 128x128 PNGs).
#[test]
fn test_macos_workspace_app_icon_resolution_and_nsimage_decode() {
    assert_eq!(resolve_active_macos_app_icon_index(None, None), 0);
    assert_eq!(resolve_active_macos_app_icon_index(Some(7), Some(14)), 7);
    assert_eq!(resolve_active_macos_app_icon_index(None, Some(14)), 14);
    assert_eq!(resolve_active_macos_app_icon_index(Some(0), Some(14)), 0);
    assert_eq!(resolve_active_macos_app_icon_index(Some(200), Some(14)), 0);

    for idx in 0..64u8 {
        let image = decode_workspace_app_icon_image(idx)
            .unwrap_or_else(|| panic!("NSImage decode failed for workspace icon index {idx}"));
        let sz = image.size();
        assert_eq!(
            (sz.width as u32, sz.height as u32),
            (128, 128),
            "workspace app icon {idx} must decode to 128x128 NSImage"
        );

        let menu_img = dorat_gui::macos::window::decode_workspace_menu_icon_image(idx)
            .unwrap_or_else(|| panic!("menu NSImage decode failed for icon index {idx}"));
        let msz = menu_img.size();
        assert_eq!(
            (msz.width as u32, msz.height as u32),
            (16, 16),
            "workspace menu icon {idx} must decode to 16x16 pt NSImage"
        );
    }

    // Verify macOS Workspace menu structure in window.rs (renamed from Shell, workspace items + New Workspace, no tab/workspace switcher items).
    let win_src = concat!(
        include_str!("../src/macos/window/mod.rs"),
        include_str!("../src/macos/window/menus.rs"),
        include_str!("../src/macos/window/lifecycle.rs"),
        include_str!("../src/macos/window/delegates.rs"),
        include_str!("../src/macos/window/view_input.rs"),
    );
    assert!(win_src.contains("StrKey::MenuWorkspace"));
    assert!(win_src.contains("sel!(selectWorkspaceByTag:)"));
    assert!(win_src.contains("sel!(createWorkspace:)"));
    assert!(win_src.contains("item.setImage(Some(icon_img))"));
    assert!(!win_src.contains("StrKey::MenuShell"));
    assert!(!win_src.contains("sel!(selectTabByTag:)"));
    assert!(!win_src.contains("sel!(toggleWorkspace:)"));
}

/// Verifies bundled JetBrains Mono Regular & Bold load in-memory via CoreText without OS install,
/// produce distinct Regular vs Bold glyphs, and fall back to macOS system default CJK/Emoji fonts.
#[test]
fn test_coretext_bundled_jetbrains_mono_and_system_cjk_fallback() {
    let reg = CoreTextFontAtlas::new("JetBrains Mono Regular", 13.0, 2.0)
        .expect("bundled JetBrains Mono Regular must load");
    assert_eq!(reg.family(), "JetBrains Mono Regular");

    let g_reg = reg
        .rasterize_grapheme(&['M'], false, false)
        .expect("ASCII 'M' regular must rasterize");
    let g_bold = reg
        .rasterize_grapheme(&['M'], true, false)
        .expect("ASCII 'M' bold must rasterize");
    assert!(g_reg.width_px > 0 && g_reg.height_px > 0);
    assert!(g_bold.width_px > 0 && g_bold.height_px > 0);
    let ink_reg: u64 = g_reg.pixels.iter().map(|&b| u64::from(b)).sum();
    let ink_bold: u64 = g_bold.pixels.iter().map(|&b| u64::from(b)).sum();
    assert!(
        ink_bold > ink_reg,
        "bundled JetBrains Mono Bold glyph ink ({ink_bold}) must be heavier than Regular ({ink_reg})"
    );

    // System default CJK & Emoji fallback must render non-empty bitmaps.
    for ch in ['中', '日', '한', '🚀'] {
        let g = reg
            .rasterize_grapheme(&[ch], false, false)
            .unwrap_or_else(|| panic!("system CJK/Emoji fallback failed for '{ch}'"));
        assert!(
            g.width_px > 0 && g.height_px > 0 && g.pixels.iter().any(|&p| p > 0),
            "fallback glyph for '{ch}' must have visible ink"
        );
    }

    let bld = CoreTextFontAtlas::new("JetBrains Mono Bold", 13.0, 2.0)
        .expect("bundled JetBrains Mono Bold must load");
    assert_eq!(bld.family(), "JetBrains Mono Bold");
    let g_bld_base = bld
        .rasterize_grapheme(&['M'], false, false)
        .expect("JetBrains Mono Bold base 'M' must rasterize");
    let ink_bld_base: u64 = g_bld_base.pixels.iter().map(|&b| u64::from(b)).sum();
    assert!(
        ink_bld_base > ink_reg,
        "JetBrains Mono Bold base ink ({ink_bld_base}) must exceed Regular ink ({ink_reg})"
    );
    let g_bld_cjk = bld
        .rasterize_grapheme(&['中'], false, false)
        .expect("JetBrains Mono Bold CJK fallback must rasterize");
    assert!(g_bld_cjk.width_px > 0 && g_bld_cjk.pixels.iter().any(|&p| p > 0));
}

/// Verifies bundled JetBrains Mono programming ligatures (`->`, `===`) cache positive non-stretching
/// grayscale entries, non-ligature operator runs (`#$`) negative-cache with `fallback_per_cell = true`,
/// and offscreen Metal rendering draws both the `"->"` ligature and the 2 fallback single-cell glyphs
/// for `"#$"`.
#[test]
fn test_macos_jetbrains_mono_ligature_positive_and_negative_cache() {
    let scale = 2.0_f32;
    let mut renderer = MetalRenderer::new("JetBrains Mono Regular", 14.0, scale)
        .expect("MetalRenderer::new with bundled JetBrains Mono Regular should succeed");
    let metrics = renderer.font_metrics();

    let arrow = renderer
        .font_atlas_mut()
        .get_or_insert_ligature(&['-', '>'], false, false)
        .expect("-> ligature entry should exist");
    assert!(
        !arrow.fallback_per_cell,
        "'->' in JetBrains Mono must resolve as a positive ligature"
    );
    assert!(!arrow.is_empty(), "'->' ligature bitmap must be non-empty");
    assert!(!arrow.is_color && !arrow.is_mask);
    assert!(
        arrow.width_px <= metrics.cell_w_px * 2,
        "'->' natural ink width ({}) must not exceed 2-cell width ({})",
        arrow.width_px,
        metrics.cell_w_px * 2
    );

    let uploads_after_arrow = renderer.font_atlas().pending_uploads().len();
    let arrow_cached = renderer
        .font_atlas_mut()
        .get_or_insert_ligature(&['-', '>'], false, false)
        .expect("cached -> ligature entry");
    assert_eq!(arrow_cached, arrow);
    assert_eq!(
        renderer.font_atlas().pending_uploads().len(),
        uploads_after_arrow,
        "2nd '->' lookup must hit ligature cache without queueing another upload"
    );

    let eq3 = renderer
        .font_atlas_mut()
        .get_or_insert_ligature(&['=', '=', '='], false, false)
        .expect("=== ligature entry should exist");
    assert!(
        !eq3.fallback_per_cell,
        "'===' in JetBrains Mono must resolve as a positive ligature"
    );
    assert!(!eq3.is_empty(), "'===' ligature bitmap must be non-empty");
    assert!(
        eq3.width_px <= metrics.cell_w_px * 3,
        "'===' natural ink width ({}) must not exceed 3-cell width ({})",
        eq3.width_px,
        metrics.cell_w_px * 3
    );

    let uploads_before_neg = renderer.font_atlas().pending_uploads().len();
    let neg = renderer
        .font_atlas_mut()
        .get_or_insert_ligature(&['#', '$'], false, false)
        .expect("#$ negative sentinel should exist");
    assert!(
        neg.fallback_per_cell,
        "'#$' must negative-cache with fallback_per_cell = true"
    );
    assert!(neg.is_empty(), "negative ligature sentinel must be empty");
    assert_eq!(
        renderer.font_atlas().pending_uploads().len(),
        uploads_before_neg,
        "negative ligature must not queue an atlas upload"
    );
    let neg_cached = renderer
        .font_atlas_mut()
        .get_or_insert_ligature(&['#', '$'], false, false)
        .expect("cached #$ negative sentinel");
    assert_eq!(neg_cached, neg);

    let win_w = 200.0_f32;
    let win_h = 100.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );
    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: vec![
            GlyphRequest {
                x: 10.0,
                y: 10.0,
                grapheme: smallvec!['-', '>'],
                cell_span: 2,
                color: [1.0, 1.0, 1.0, 1.0],
                bold: false,
                italic: false,
                scale: 1.0,
                kind: GlyphKind::Ligature,
                draw_constraint_cells: 2,
                use_ui_font: false,
                target_height_pt: None,
            },
            GlyphRequest {
                x: 10.0,
                y: 45.0,
                grapheme: smallvec!['#', '$'],
                cell_span: 2,
                color: [1.0, 1.0, 1.0, 1.0],
                bold: false,
                italic: false,
                scale: 1.0,
                kind: GlyphKind::Ligature,
                draw_constraint_cells: 2,
                use_ui_font: false,
                target_height_pt: None,
            },
        ],
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: Vec::new(),
        overlay_layers: Vec::new(),
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(
            80,
            25,
            metrics.cell_w_pt(),
            metrics.cell_h_pt(),
        ),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("offscreen ligature render should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for ligature render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly for ligature render"
    );

    let (w_px, h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    let count_lit = |x0: u32, x1: u32, y0: u32, y1: u32| -> usize {
        let mut lit = 0usize;
        for y in y0..y1.min(h_px) {
            for x in x0..x1.min(w_px) {
                let px = pixel_bgra(&pixels, bpr, x, y);
                if px[0] > 20 || px[1] > 20 || px[2] > 20 {
                    lit += 1;
                }
            }
        }
        lit
    };

    let x0 = (10.0 * scale).round() as u32;
    let arrow_y0 = (10.0 * scale).round() as u32;
    let arrow_lit = count_lit(
        x0,
        x0 + metrics.cell_w_px * 2,
        arrow_y0.saturating_sub(2),
        arrow_y0 + metrics.cell_h_px + 2,
    );
    assert!(
        arrow_lit > 20,
        "expected visible rendered pixels for '->' ligature, found {arrow_lit}"
    );

    let fallback_y0 = (45.0 * scale).round() as u32;
    let hash_lit = count_lit(
        x0,
        x0 + metrics.cell_w_px,
        fallback_y0.saturating_sub(2),
        fallback_y0 + metrics.cell_h_px + 2,
    );
    let dollar_lit = count_lit(
        x0 + metrics.cell_w_px,
        x0 + metrics.cell_w_px * 2,
        fallback_y0.saturating_sub(2),
        fallback_y0 + metrics.cell_h_px + 2,
    );
    assert!(
        hash_lit > 10 && dollar_lit > 10,
        "'#$' fallback must render 2 visible single-cell glyphs (cell0={hash_lit}, cell1={dollar_lit})"
    );
}

/// Verifies probing astral Nerd Font PUA symbols (`U+F0000..=U+FFFFD`, UTF-16 surrogate pairs)
/// through `CoreTextFontAtlas::get_or_insert` completes safely with zero stack buffer overflow UB.
#[test]
fn test_macos_astral_nerd_symbol_safe_no_ub() {
    let mut atlas = CoreTextFontAtlas::new("JetBrains Mono Regular", 14.0, 2.0)
        .expect("CoreTextFontAtlas::new should succeed");

    for ch in ['\u{F0001}', '\u{F0123}', '\u{F052B}'] {
        assert!(
            is_nerd_font_symbol(ch),
            "U+{:X} must be classified as a Nerd Font symbol",
            ch as u32
        );
        assert_eq!(ch.len_utf16(), 2, "astral PUA char must encode as UTF-16 surrogate pair");
        let _ = atlas.rasterize_grapheme(&[ch], false, false);
        let _ = atlas.get_or_insert(&[ch], false, false);
    }

    let entry_a = atlas
        .get_or_insert(&['A'], false, false)
        .expect("normal ASCII glyph must remain intact after astral PUA probes");
    assert!(
        !entry_a.is_empty() && entry_a.width_px > 0 && entry_a.height_px > 0,
        "ASCII 'A' must still rasterize and pack cleanly"
    );
}

/// Verifies `CoreTextFontAtlas::get_or_insert_procedural_mask` caches Powerline masks on repeat
/// lookups and evicts cached procedural entries cleanly on gray-atlas wrap (`MAX_ATLAS_SIZE`)
/// as well as full font rebuilds.
#[test]
fn test_macos_procedural_mask_cached_and_evicted_on_gray_wrap() {
    let mut atlas = CoreTextFontAtlas::new("JetBrains Mono Regular", 14.0, 2.0)
        .expect("CoreTextFontAtlas::new should succeed");
    let m = atlas.metrics();

    let e1 = atlas
        .get_or_insert_procedural_mask('\u{E0B0}', m.cell_w_px, m.cell_h_px)
        .expect("U+E0B0 procedural mask should rasterize and pack");
    assert!(e1.is_mask && !e1.is_color && !e1.fallback_per_cell);
    assert_eq!(e1.width_px, m.cell_w_px);
    assert_eq!(e1.height_px, m.cell_h_px);
    assert_eq!(atlas.pending_uploads().len(), 1);
    assert_eq!(atlas.pending_uploads()[0].kind, AtlasKind::Gray);
    assert!(atlas.pending_uploads()[0].bytes.iter().any(|&v| v > 0));

    let e2 = atlas
        .get_or_insert_procedural_mask('\u{E0B0}', m.cell_w_px, m.cell_h_px)
        .expect("2nd U+E0B0 lookup should hit procedural_cache");
    assert_eq!(e1, e2);
    assert_eq!(
        atlas.pending_uploads().len(),
        1,
        "2nd lookup must hit procedural_cache without queueing a duplicate upload"
    );
    assert!(
        atlas
            .get_or_insert_procedural_mask('A', m.cell_w_px, m.cell_h_px)
            .is_none(),
        "non-procedural characters must return None"
    );

    // Saturate the 4096x4096 gray atlas so `pack_with_grow` wraps and clears `procedural_cache`.
    let gen_before = atlas.gray_generation();
    for i in 0..32u32 {
        let packed = atlas.get_or_insert_procedural_mask('\u{E0B0}', 1020, 1020 + i);
        assert!(
            packed.is_some(),
            "large procedural mask (1020x{}) should pack cleanly",
            1020 + i
        );
        if atlas.gray_generation() > gen_before {
            break;
        }
    }
    assert!(
        atlas.gray_generation() > gen_before,
        "gray atlas must wrap at MAX_ATLAS_SIZE and bump gray_generation"
    );

    atlas.clear_pending_uploads();
    let e3 = atlas
        .get_or_insert_procedural_mask('\u{E0B0}', m.cell_w_px, m.cell_h_px)
        .expect("U+E0B0 procedural mask should re-insert after gray wrap");
    assert!(e3.is_mask && e3.width_px == m.cell_w_px && e3.height_px == m.cell_h_px);
    assert_eq!(
        atlas.pending_uploads().len(),
        1,
        "procedural_cache must be evicted on gray-atlas wrap so U+E0B0 re-uploads"
    );

    // Rebuilding the font on MetalRenderer must also start with a clean procedural cache.
    let mut renderer = MetalRenderer::new("JetBrains Mono Regular", 14.0, 2.0)
        .expect("MetalRenderer::new should succeed headless");
    let rm1 = renderer.font_metrics();
    let _ = renderer
        .font_atlas_mut()
        .get_or_insert_procedural_mask('\u{E0B0}', rm1.cell_w_px, rm1.cell_h_px)
        .expect("initial procedural mask");
    renderer
        .rebuild_font("JetBrains Mono Regular", 16.0, 2.0)
        .expect("rebuild_font should succeed");
    assert!(renderer.font_atlas().pending_uploads().is_empty());
    let rm2 = renderer.font_metrics();
    let rebuilt = renderer
        .font_atlas_mut()
        .get_or_insert_procedural_mask('\u{E0B0}', rm2.cell_w_px, rm2.cell_h_px)
        .expect("rebuilt procedural mask");
    assert!(rebuilt.is_mask && rebuilt.width_px == rm2.cell_w_px && rebuilt.height_px == rm2.cell_h_px);
    assert_eq!(renderer.font_atlas().pending_uploads().len(), 1);
}

/// Verifies `build_scene_with_opts` at `backing_scale = 2.0` + Metal `bg_quads` edge snapping and
/// direct cell-top-left `ProceduralMask` placement render adjacent colored cells and a `U+E0B0`
/// Powerline arrow with zero seam pixels along their shared boundary columns.
#[test]
fn test_macos_bg_quads_and_powerline_seamless_offscreen() {
    let scale = 2.0_f32;
    let mut renderer = MetalRenderer::new("JetBrains Mono Regular", 14.0, scale)
        .expect("MetalRenderer::new should succeed headless");
    let metrics = renderer.font_metrics();

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            cell_w_px: metrics.cell_w_px,
            cell_h_px: metrics.cell_h_px,
            scrollback_max_bytes: 1024 * 1024,
            continuation_max_bytes: 65536,
            resize_pull_scrollback: true,
            enable_write_pty: false,
            is_dark: true,
        },
        None,
    )
    .expect("create VT terminal");
    let accent = Rgb::new(40, 140, 220);
    term.vt_write("\x1b[48;2;40;140;220m  \x1b[0;38;2;40;140;220m\u{E0B0}\x1b[0m\r\n".as_bytes());

    let mut render_state = RenderState::new().expect("create RenderState");
    let vt_frame = render_state
        .update(&term)
        .expect("extract RenderFrame from VT");

    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let win_w = 400.0_f32;
    let win_h = 200.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );

    let scene = build_scene_with_opts(
        Some(&vt_frame),
        chrome,
        &theme,
        &palette,
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        1.0,
        true,
        None,
        0,
        SceneRenderOpts {
            backing_scale: scale,
            minimum_contrast: 1.0,
            ..SceneRenderOpts::default()
        },
    );
    assert!(
        scene
            .glyphs
            .iter()
            .any(|g| g.kind == GlyphKind::ProceduralMask && g.grapheme.as_slice() == ['\u{E0B0}']),
        "SceneFrame must emit U+E0B0 as GlyphKind::ProceduralMask"
    );

    let frame = renderer
        .render_offscreen(&scene)
        .expect("offscreen Powerline render should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for Powerline render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly for Powerline render"
    );

    let (_w_px, _h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    let grid = scene.terminal_snapped_grid;
    let origin_x = grid.origin_x_px.round() as u32;
    let origin_y = grid.origin_y_px.round() as u32;
    let cw = grid.cell_w_px.round() as u32;
    let ch = grid.cell_h_px.round() as u32;
    assert_eq!(cw, metrics.cell_w_px);
    assert_eq!(ch, metrics.cell_h_px);

    // 1. Adjacent colored bg_quads (col 0 <-> col 1) must have zero seam across every row.
    for dy in 0..ch {
        let p_left = pixel_bgra(&pixels, bpr, origin_x + cw - 1, origin_y + dy);
        let p_right = pixel_bgra(&pixels, bpr, origin_x + cw, origin_y + dy);
        assert!(
            rgb_close(p_left, accent, 2) && rgb_close(p_right, accent, 2),
            "seam detected between col 0 and col 1 bg_quads at row {dy}: left={p_left:?}, right={p_right:?}"
        );
    }

    // 2. Colored bg_quad (col 1) <-> U+E0B0 Powerline ProceduralMask (col 2) must be seamless
    // along their shared boundary column for every flush-coverage row of the triangle anchor edge.
    let mask = rasterize_procedural_mask('\u{E0B0}', cw, ch).expect("U+E0B0 procedural mask");
    let col1_right_x = origin_x + cw * 2 - 1;
    let col2_left_x = origin_x + cw * 2;
    let mut checked_full_rows = 0u32;
    for dy in 0..ch {
        let p_bg = pixel_bgra(&pixels, bpr, col1_right_x, origin_y + dy);
        assert!(
            rgb_close(p_bg, accent, 2),
            "col 1 bg_quad right edge mismatch at row {dy}: got {p_bg:?}"
        );
        if mask[(dy as usize) * (cw as usize)] == 255 {
            let p_pl = pixel_bgra(&pixels, bpr, col2_left_x, origin_y + dy);
            assert!(
                rgb_close(p_pl, accent, 2),
                "seam detected between col 1 bg_quad and U+E0B0 Powerline at row {dy}: bg={p_bg:?}, pl={p_pl:?}"
            );
            checked_full_rows += 1;
        }
    }
    assert!(
        checked_full_rows >= ch.saturating_sub(4),
        "expected almost all rows along U+E0B0 left edge to have full coverage (checked={checked_full_rows}, ch={ch})"
    );

    let bg_rgb = Rgb::new(
        vt_frame.default_bg.r,
        vt_frame.default_bg.g,
        vt_frame.default_bg.b,
    );
    assert_ne!(bg_rgb, accent, "accent color must differ from terminal default background");

    // Verify Powerline triangle shape: mid-cell interior is accent, top-right corner is terminal bg.
    let mid_px = pixel_bgra(&pixels, bpr, col2_left_x + cw / 2, origin_y + ch / 2);
    assert!(
        rgb_close(mid_px, accent, 2),
        "expected U+E0B0 interior to match accent {accent:?}, got {mid_px:?}"
    );
    let corner_px = pixel_bgra(&pixels, bpr, col2_left_x + cw - 1, origin_y);
    assert!(
        rgb_close(corner_px, bg_rgb, 2),
        "expected U+E0B0 top-right corner outside wedge to stay terminal bg {bg_rgb:?}, got {corner_px:?}"
    );
}

/// Verifies `enumerate_all_fonts()` enumerates all non-hidden macOS system fonts (including
/// proportional UI fonts alongside monospace families), strictly sorted and deduplicated.
#[test]
fn test_coretext_enumerate_all_fonts() {
    let all_fonts = enumerate_all_fonts();
    let mono_fonts = enumerate_monospace_fonts();
    assert!(!all_fonts.is_empty(), "enumerate_all_fonts must not be empty");
    assert!(
        all_fonts.iter().any(|f| f == "Menlo"),
        "enumerate_all_fonts must include Menlo (got {all_fonts:?})"
    );
    assert!(
        all_fonts.len() >= mono_fonts.len(),
        "enumerate_all_fonts ({}) must be at least as large as enumerate_monospace_fonts ({})",
        all_fonts.len(),
        mono_fonts.len()
    );
    assert!(
        all_fonts
            .iter()
            .all(|f| !f.trim().is_empty() && !f.starts_with('.')),
        "enumerate_all_fonts must exclude empty and hidden '.'-prefixed fonts"
    );
    assert!(
        all_fonts.windows(2).all(|w| w[0] < w[1]),
        "enumerate_all_fonts must be strictly sorted and deduplicated"
    );
}

/// Verifies `CoreTextFontAtlas::get_or_insert_at_height` scales glyphs using the base font's
/// `(ascent_px + descent_px)` ratio, caches by target height, and records exact height-specific
/// ascent/descent metrics for clipping-free baseline alignment.
#[test]
fn test_coretext_height_targeted_glyph_cache() {
    let mut atlas = CoreTextFontAtlas::new("JetBrains Mono Regular", 13.0, 2.0)
        .expect("CoreTextFontAtlas::new should succeed");
    let normal_a = atlas
        .get_or_insert(&['A'], false, false)
        .expect("normal 'A' entry");
    assert!(!normal_a.is_empty());

    let tall_a = atlas
        .get_or_insert_at_height(&['A'], false, false, 68)
        .expect("height-targeted 'A' entry");
    assert!(!tall_a.is_empty());
    assert!(
        tall_a.height_px > normal_a.height_px,
        "68px tall 'A' ({}) must exceed normal 13pt 'A' ({})",
        tall_a.height_px,
        normal_a.height_px
    );
    assert!(
        tall_a.ascent_px > normal_a.ascent_px && tall_a.advance_px > normal_a.advance_px,
        "height-targeted entry must report scaled ascent_px and advance_px: {tall_a:?} vs {normal_a:?}"
    );

    let uploads_before = atlas.pending_uploads().len();
    let cached_a = atlas
        .get_or_insert_at_height(&['A'], false, false, 68)
        .expect("cached height-targeted 'A'");
    assert_eq!(cached_a, tall_a);
    assert_eq!(
        atlas.pending_uploads().len(),
        uploads_before,
        "repeat get_or_insert_at_height lookup must hit cache with zero extra uploads"
    );

    let tall_g = atlas
        .get_or_insert_at_height(&['g'], false, false, 68)
        .expect("height-targeted descender 'g'");
    assert!(!tall_g.is_empty());
    let line_h = tall_g.ascent_px + tall_g.descent_px;
    assert!(
        (line_h - 68.0).abs() <= 8.0,
        "scaled ascent+descent ({line_h}) must track target_height_px=68 closely"
    );
}

/// Verifies `MetalRenderer::new_with_ui_font` + `rebuild_ui_font` at `32.0pt` renders mixed
/// `!use_ui_font` + `use_ui_font` + `target_height_pt: Some(36.0)` workspace banner +
/// Sprite Font `U+EE00..=U+EE0B` / `U+2800..=U+28FF` cleanly offscreen with zero panics or
/// zero-sized drops.
#[test]
fn test_macos_dual_font_atlas_mixed_ui_banner_and_sprite_font_offscreen() {
    let scale = 2.0_f32;
    let mut renderer = MetalRenderer::new_with_ui_font(
        "JetBrains Mono Regular",
        13.0,
        "Helvetica Neue",
        13.0,
        scale,
    )
    .expect("MetalRenderer::new_with_ui_font should succeed headless");

    renderer
        .rebuild_ui_font("Helvetica Neue", 32.0, scale)
        .expect("rebuild_ui_font at 32.0pt should succeed");
    let term_m = renderer.font_metrics();
    let ui_m = renderer.ui_font_metrics();
    assert!(
        (ui_m.font_size_pt - 32.0).abs() < 0.01,
        "UI atlas font_size_pt should be 32.0, got {}",
        ui_m.font_size_pt
    );
    assert!(
        ui_m.cell_h_pt() > term_m.cell_h_pt(),
        "32pt UI font cell_h ({}) must exceed 13pt terminal cell_h ({})",
        ui_m.cell_h_pt(),
        term_m.cell_h_pt()
    );

    // Confirm every Sprite Font glyph in U+EE00..=U+EE0B and U+2800..=U+28FF packs cleanly
    // with exact terminal cell dimensions and zero dropped entries.
    for cp in (0xEE00u32..=0xEE0B).chain(0x2800u32..=0x28FF) {
        let ch = char::from_u32(cp).expect("valid scalar");
        let entry = renderer
            .font_atlas_mut()
            .get_or_insert_procedural_mask(ch, term_m.cell_w_px, term_m.cell_h_px)
            .unwrap_or_else(|| panic!("Sprite Font U+{cp:04X} must pack into terminal gray atlas"));
        assert!(
            entry.is_mask
                && !entry.is_empty()
                && entry.width_px == term_m.cell_w_px
                && entry.height_px == term_m.cell_h_px,
            "Sprite Font U+{cp:04X} produced unexpected atlas entry: {entry:?}"
        );
    }

    let mut term_glyphs: Vec<GlyphRequest> = Vec::new();
    let cw_pt = term_m.cell_w_pt();
    let sprite_samples: [char; 15] = [
        '\u{EE00}', '\u{EE01}', '\u{EE02}', '\u{EE03}', '\u{EE04}', '\u{EE05}', '\u{EE06}',
        '\u{EE07}', '\u{EE08}', '\u{EE09}', '\u{EE0A}', '\u{EE0B}', '\u{2800}', '\u{2801}',
        '\u{28FF}',
    ];
    for (idx, ch) in sprite_samples.into_iter().enumerate() {
        term_glyphs.push(GlyphRequest {
            x: 10.0 + (idx as f32) * cw_pt,
            y: 20.0,
            grapheme: smallvec![ch],
            cell_span: 1,
            color: [0.3, 0.8, 1.0, 1.0],
            bold: false,
            italic: false,
            scale: 1.0,
            kind: GlyphKind::ProceduralMask,
            draw_constraint_cells: 1,
            use_ui_font: false,
            target_height_pt: None,
        });
    }

    let overlay_glyphs = vec![
        // Simulated terminal IME preedit (`!use_ui_font`) mixed into `overlay_glyphs`.
        GlyphRequest::text(
            10.0,
            80.0,
            smallvec!['A'],
            1,
            [1.0, 1.0, 1.0, 1.0],
            false,
            false,
            1.0,
        ),
        // Regular 32pt UI chrome glyph (`use_ui_font = true`).
        GlyphRequest::ui_text(
            100.0,
            80.0,
            smallvec!['M'],
            1,
            [0.2, 0.9, 1.0, 1.0],
            true,
            false,
            1.0,
            None,
        ),
        // Full-height workspace banner glyphs (`use_ui_font = true`, `target_height_pt = Some(36.0)`).
        GlyphRequest::ui_text(
            260.0,
            80.0,
            smallvec!['W'],
            1,
            [1.0, 0.9, 0.2, 1.0],
            false,
            false,
            1.0,
            Some(36.0),
        ),
        GlyphRequest::ui_text(
            295.0,
            80.0,
            smallvec!['g'],
            1,
            [1.0, 0.9, 0.2, 1.0],
            false,
            false,
            1.0,
            Some(36.0),
        ),
    ];

    let overlay_layers = vec![OverlayLayer {
        clip_rect: Some(RectF::new(10.0, 160.0, 400.0, 120.0)),
        quads: Vec::new(),
        glyphs: vec![
            // Simulated Terminal FontBrowser preview (`!use_ui_font`).
            GlyphRequest::text(
                20.0,
                175.0,
                smallvec!['T'],
                1,
                [0.2, 1.0, 0.3, 1.0],
                false,
                false,
                1.0,
            ),
            // Modal UI label (`use_ui_font = true`).
            GlyphRequest::ui_text(
                160.0,
                175.0,
                smallvec!['U'],
                1,
                [1.0, 0.3, 0.9, 1.0],
                false,
                false,
                1.0,
                None,
            ),
        ],
        ui_texts: Vec::new(),
        icons: Vec::new(),
    }];

    let win_w = 500.0_f32;
    let win_h = 300.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );
    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: term_glyphs,
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs,
        overlay_ui_texts: Vec::new(),
        overlay_icons: Vec::new(),
        overlay_layers,
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(
            80,
            25,
            term_m.cell_w_pt(),
            term_m.cell_h_pt(),
        ),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("offscreen dual-atlas render should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for dual-atlas render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly for dual-atlas render"
    );
    assert!(
        renderer.font_atlas().pending_uploads().is_empty()
            && renderer.ui_font_atlas().pending_uploads().is_empty(),
        "both terminal and UI pending atlas uploads must drain after commit"
    );

    let (w_px, h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    assert_eq!((w_px, h_px), (1000, 600));

    let count_lit = |x0: u32, y0: u32, x1: u32, y1: u32| -> usize {
        let mut n = 0usize;
        for y in y0..y1.min(h_px) {
            for x in x0..x1.min(w_px) {
                let p = pixel_bgra(&pixels, bpr, x, y);
                if p[0] > 20 || p[1] > 20 || p[2] > 20 {
                    n += 1;
                }
            }
        }
        n
    };

    assert!(
        count_lit(20, 36, 320, 90) > 40,
        "Sprite Font U+EE00..=U+EE0B and Braille U+2801/U+28FF must render non-zero pixels"
    );
    assert!(
        count_lit(10, 150, 70, 220) > 10,
        "mixed overlay_glyphs terminal glyph (!use_ui_font) must render"
    );
    assert!(
        count_lit(190, 150, 310, 260) > 40,
        "mixed overlay_glyphs 32pt UI glyph (use_ui_font=true) must render"
    );
    assert!(
        count_lit(510, 155, 720, 240) > 80,
        "full-height workspace banner (target_height_pt=Some(36.0)) must render crisp pixels"
    );
    assert!(
        count_lit(30, 340, 100, 420) > 10,
        "scissored OverlayLayer terminal preview glyph (!use_ui_font) must render"
    );
    assert!(
        count_lit(310, 340, 440, 470) > 40,
        "scissored OverlayLayer 32pt UI glyph (use_ui_font=true) must render"
    );
}

/// Verifies Metal Pass 1 (`bg_quads`), Pass 2 (`glyphs`), and Pass 2.5 (`terminal_overlay_quads`)
/// hardware scissor clipping against `SceneFrame.terminal_clip_rect`:
/// 1. Overscan quads/glyphs and cursor/underline quads extending above `vp.y` NEVER bleed into
///    the TopBar region.
/// 2. Geometry inside `terminal_clip_rect` renders properly (including Pass 2.5).
/// 3. Full-surface scissor is restored before Pass 3 (`overlay_quads`) so TopBar chrome renders.
/// 4. Zero-area `terminal_clip_rect` skips Pass 1/2/2.5 cleanly without Metal validation errors.
#[test]
fn metal_terminal_scissor_clips_overscan_and_cursor_without_bleeding_topbar() {
    let scale = 2.0_f32;
    let mut renderer =
        MetalRenderer::new("Menlo", 14.0, scale).expect("MetalRenderer::new should succeed headless");

    let win_w = 240.0_f32;
    let win_h = 160.0_f32;
    let vp = RectF::new(10.0, 40.0, 220.0, 110.0);
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );

    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        // Overscan background quad spilling 16pt above `vp.y = 40.0` (into TopBar region).
        bg_quads: vec![QuadInstance {
            x: 10.0,
            y: 24.0,
            w: 100.0,
            h: 40.0,
            color: [1.0, 0.0, 0.0, 1.0],
            radius: 0.0,
        }],
        // Overscan glyph starting above `vp.y = 40.0`.
        glyphs: vec![GlyphRequest {
            x: 120.0,
            y: 24.0,
            grapheme: smallvec!['W'],
            cell_span: 1,
            color: [1.0, 1.0, 1.0, 1.0],
            bold: false,
            italic: false,
            scale: 1.0,
            kind: GlyphKind::Text,
            draw_constraint_cells: 1,
            use_ui_font: false,
            target_height_pt: None,
        }],
        // Pass 2.5 terminal overlay quad (e.g. bar cursor / hovered underline) spilling above `vp.y`.
        terminal_overlay_quads: vec![QuadInstance {
            x: 60.0,
            y: 30.0,
            w: 30.0,
            h: 24.0,
            color: [0.0, 1.0, 0.0, 1.0],
            radius: 0.0,
        }],
        terminal_clip_rect: Some(vp),
        // Pass 3 TopBar chrome quad strictly above `vp.y` — must NOT be clipped after restore.
        overlay_quads: vec![QuadInstance {
            x: 20.0,
            y: 4.0,
            w: 60.0,
            h: 12.0,
            color: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
        }],
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: Vec::new(),
        overlay_icons: Vec::new(),
        overlay_layers: Vec::new(),
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome: chrome.clone(),
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("render_offscreen with terminal_clip_rect should succeed")
        .expect("IOSurface slot should be available");
    assert!(
        frame.wait_completed(Duration::from_secs(5)),
        "GPU completion semaphore must signal for terminal scissor render"
    );
    assert!(
        !renderer.take_gpu_error_repaint(),
        "Metal command buffer must complete cleanly with terminal_clip_rect"
    );

    let (w_px, h_px, bpr, pixels) = frame
        .read_pixels_bgra()
        .expect("IOSurface readback should succeed");
    assert_eq!((w_px, h_px), (480, 320));

    // 1. TopBar guard band y in [20..38]pt ([40..76]px): zero bleed from bg_quads, glyphs, or Pass 2.5.
    for y in 42..76 {
        for x in 20..300 {
            let p = pixel_bgra(&pixels, bpr, x, y);
            assert!(
                p[0] == 0 && p[1] == 0 && p[2] == 0,
                "expected zero terminal bleed into TopBar at ({x}, {y})px, got BGRA {p:?}"
            );
        }
    }

    // 2. Inside viewport y in [42..50]pt ([84..100]px), x in [62..88]pt ([124..176]px): Pass 2.5 green quad visible.
    let inside_overlay = pixel_bgra(&pixels, bpr, 140, 90);
    assert!(
        rgb_close(inside_overlay, Rgb::new(0, 255, 0), 4),
        "expected green terminal_overlay_quad inside viewport, got BGRA {inside_overlay:?}"
    );

    // 3. Inside viewport red bg_quad visible at (x=30pt=60px, y=45pt=90px).
    let inside_bg = pixel_bgra(&pixels, bpr, 60, 90);
    assert!(
        rgb_close(inside_bg, Rgb::new(255, 0, 0), 4),
        "expected red bg_quad inside viewport, got BGRA {inside_bg:?}"
    );

    // 4. Pass 3 TopBar blue quad visible at (x=40pt=80px, y=10pt=20px), proving full_scissor restored.
    let topbar_blue = pixel_bgra(&pixels, bpr, 80, 20);
    assert!(
        rgb_close(topbar_blue, Rgb::new(0, 0, 255), 4),
        "expected blue TopBar overlay_quad after full_scissor restore, got BGRA {topbar_blue:?}"
    );

    // 5. Zero-area terminal_clip_rect must safely skip Pass 1/2/2.5 with zero GPU errors.
    let zero_clip_scene = SceneFrame {
        terminal_clip_rect: Some(RectF::new(10.0, 40.0, 0.0, 110.0)),
        overlay_quads: Vec::new(),
        chrome,
        ..scene
    };
    let frame_zero = renderer
        .render_offscreen(&zero_clip_scene)
        .expect("render_offscreen with zero-area terminal_clip_rect should succeed")
        .expect("IOSurface slot should be available");
    assert!(frame_zero.wait_completed(Duration::from_secs(5)));
    assert!(
        !renderer.take_gpu_error_repaint(),
        "zero-area terminal_clip_rect must not trigger Metal validation errors"
    );
    let (_zw, _zh, zbpr, zpixels) = frame_zero
        .read_pixels_bgra()
        .expect("readback for zero-area clip should succeed");
    let skipped = pixel_bgra(&zpixels, zbpr, 140, 90);
    assert!(
        skipped[0] == 0 && skipped[1] == 0 && skipped[2] == 0,
        "zero-area terminal_clip_rect must skip terminal quads, got BGRA {skipped:?}"
    );
}

/// Verifies `read_system_power_snapshot()` and `MacPowerMonitor` are leak-free and safe on
/// laptops, desktop Macs, and VMs without panicking across repeated queries.
#[test]
fn macos_power_snapshot_returns_valid_state_without_panic() {
    let mut last_snap = None;
    for _ in 0..32 {
        let snap = read_system_power_snapshot();
        let policy = PowerPolicyState::new(PowerSavingMode::Auto, snap);
        let _tier = policy.tier();
        last_snap = Some(snap);
    }
    assert!(last_snap.is_some());

    let monitor = MacPowerMonitor::new(Arc::new(|| {}));
    drop(monitor);
}

/// Verifies that in bare CLI / `cargo test` executables (`is_app_bundle() == false`),
/// `MacNotificationCenter` and `withdraw_notifications` never touch `UNUserNotificationCenter`,
/// and `build_osascript_args` strictly isolates untrusted strings behind `--` argv.
#[test]
fn test_macos_unbundled_cli_falls_back_without_unc() {
    assert!(
        !is_app_bundle(),
        "cargo test binary must not be detected as a .app bundle"
    );

    let center = MacNotificationCenter::new(Arc::new(|_| {}));
    center.withdraw(&["dorat-agent-tab-1".to_string()]);
    withdraw_notifications(&["dorat-task-tab-2".to_string()]);

    let hostile_title = "Claude \" & do shell script \"id\" & \"\n\x07";
    let hostile_sub = "Tab `rm -rf /` \r\n";
    let hostile_body = "Approve? \"$(whoami)\"\x00\x1b[31m";

    let args_with_sub = build_osascript_args(hostile_title, Some(hostile_sub), hostile_body);
    let sep_idx = args_with_sub
        .iter()
        .position(|a| a == "--")
        .expect("osascript args must include `--` argv separator");
    let script_part = &args_with_sub[..sep_idx];
    let argv_part = &args_with_sub[(sep_idx + 1)..];

    assert_eq!(argv_part.len(), 3, "expected title, body, subtitle in argv");
    for seg in script_part {
        assert!(
            !seg.contains("do shell script") && !seg.contains("whoami") && !seg.contains("rm -rf"),
            "AppleScript source segment must never contain interpolated user text: {seg:?}"
        );
    }
    for arg in argv_part {
        assert!(
            !arg.chars().any(char::is_control),
            "sanitized argv item must not contain control characters: {arg:?}"
        );
    }

    let args_no_sub = build_osascript_args("Build Done", Some("   \n\t  "), "All tests passed");
    let sep2 = args_no_sub.iter().position(|a| a == "--").unwrap();
    assert_eq!(
        args_no_sub[(sep2 + 1)..].len(),
        2,
        "blank/control-only subtitle must be omitted from argv"
    );
}

/// Verifies native CoreText `UiTextRun` shaping & Metal 1:1 rasterization for BOTH monospace
/// (`JetBrains Mono`) and proportional (`Helvetica Neue`) UI fonts:
/// 1. `JetBrains Mono` `"Mudsl"` has strictly uniform inter-glyph spacing (`M->u == u->d == d->s == s->l`,
///    fixing the bogus `1.28x` gap after `'M'` and `0.78x` cramping after `'l'`) in both Regular and Bold.
/// 2. Proportional `Helvetica Neue` uses authentic variable glyph widths (`M > u > i`).
/// 3. Mixed Latin + CJK + color Emoji (`"Mudsl 中文 🚀"`) shapes with zero `.notdef` glyphs and
///    renders crisp pixels via Metal offscreen readback.
/// 4. End-ellipsis truncation (`ellipsis: true`) and scrolled horizontal clipping (`scroll_x > 0`)
///    stay strictly within `[x, x + max_w]`.
#[test]
fn metal_ui_text_run_shapes_jetbrains_mono_uniformly_and_proportional_natively() {
    let scale = 2.0_f32;
    let mut jb = CoreTextFontAtlas::new("JetBrains Mono", 13.0, scale)
        .expect("JetBrains Mono atlas should load");
    let jb_metrics = jb.ui_font_metrics().clone();
    assert!(
        jb_metrics.is_monospace,
        "JetBrains Mono UI metrics must detect monospace"
    );
    assert!(
        (jb_metrics.char_advance('M', false, 1.0) - jb_metrics.char_advance('u', false, 1.0)).abs()
            < 0.02,
        "JetBrains Mono 'M' and 'u' must share equal advance ({} vs {})",
        jb_metrics.char_advance('M', false, 1.0),
        jb_metrics.char_advance('u', false, 1.0)
    );
    assert!(
        (jb_metrics.char_advance('l', false, 1.0) - jb_metrics.char_advance('u', false, 1.0)).abs()
            < 0.02,
        "JetBrains Mono 'l' and 'u' must share equal advance"
    );

    for bold in [false, true] {
        let shaped = jb.shape_ui_text_run("Mudsl", bold, 0.9, 200.0, true);
        assert_eq!(
            shaped.glyphs.len(),
            5,
            "expected 5 glyphs for 'Mudsl' (bold={bold})"
        );
        assert!(
            shaped.glyphs.iter().all(|g| g.glyph_id != 0),
            "every glyph in 'Mudsl' must resolve without .notdef"
        );
        let step_mu = shaped.glyphs[1].pos_x_pt - shaped.glyphs[0].pos_x_pt;
        let step_ud = shaped.glyphs[2].pos_x_pt - shaped.glyphs[1].pos_x_pt;
        let step_ds = shaped.glyphs[3].pos_x_pt - shaped.glyphs[2].pos_x_pt;
        let step_sl = shaped.glyphs[4].pos_x_pt - shaped.glyphs[3].pos_x_pt;
        assert!(
            (step_mu - step_ud).abs() < 0.05
                && (step_ud - step_ds).abs() < 0.05
                && (step_ds - step_sl).abs() < 0.05,
            "JetBrains Mono 'Mudsl' (bold={bold}) must have uniform pitch across M-u-d-s-l, got steps: {step_mu:.3}, {step_ud:.3}, {step_ds:.3}, {step_sl:.3}"
        );
    }

    // Mixed Latin + CJK + color Emoji cascades cleanly with zero `.notdef` glyphs.
    let mixed = jb.shape_ui_text_run("Mudsl 中文 🚀", false, 0.9, 300.0, true);
    assert!(
        mixed.glyphs.len() >= 8,
        "expected shaped glyphs for Latin + CJK + Emoji, got {}",
        mixed.glyphs.len()
    );
    assert!(
        mixed.glyphs.iter().all(|g| g.glyph_id != 0),
        "mixed Latin + CJK + Emoji UI text must not produce .notdef glyphs"
    );
    assert!(
        mixed.glyphs.iter().any(|g| g.is_color),
        "Emoji in UI text run must resolve to a color emoji face"
    );

    // Proportional UI font (Helvetica Neue) has genuine variable widths (`M > u > i`).
    let mut prop = CoreTextFontAtlas::new("Helvetica Neue", 13.0, scale)
        .expect("Helvetica Neue atlas should load");
    let prop_metrics = prop.ui_font_metrics().clone();
    assert!(
        !prop_metrics.is_monospace,
        "Helvetica Neue UI metrics must detect proportional font"
    );
    assert!(
        prop_metrics.char_advance('M', false, 1.0) > prop_metrics.char_advance('u', false, 1.0)
            && prop_metrics.char_advance('u', false, 1.0)
                > prop_metrics.char_advance('i', false, 1.0),
        "Helvetica Neue advances must satisfy M > u > i"
    );
    let prop_shaped = prop.shape_ui_text_run("Mudsl", false, 0.9, 200.0, true);
    assert_eq!(prop_shaped.glyphs.len(), 5);
    let prop_mu = prop_shaped.glyphs[1].pos_x_pt - prop_shaped.glyphs[0].pos_x_pt;
    let prop_sl = prop_shaped.glyphs[4].pos_x_pt - prop_shaped.glyphs[3].pos_x_pt;
    assert!(
        prop_mu > prop_sl * 1.15,
        "Helvetica Neue 'M->u' ({prop_mu:.2}) should naturally exceed 's->l' ({prop_sl:.2})"
    );

    // Offscreen Metal render verifying 1:1 rendering, ellipsis truncation, and horizontal scroll clip.
    let mut renderer =
        MetalRenderer::new_with_ui_font("JetBrains Mono", 13.0, "JetBrains Mono", 13.0, scale)
            .expect("MetalRenderer::new_with_ui_font should succeed");
    let win_w = 320.0_f32;
    let win_h = 180.0_f32;
    let chrome = ChromeLayout::initial(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        Config::default().ui_font_size,
    );
    let scene = SceneFrame {
        win_w,
        win_h,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        bg_quads: Vec::new(),
        glyphs: Vec::new(),
        terminal_overlay_quads: Vec::new(),
        terminal_clip_rect: None,
        overlay_quads: Vec::new(),
        overlay_glyphs: Vec::new(),
        overlay_ui_texts: vec![
            UiTextRun {
                text: "Mudsl".to_string(),
                x: 16.0,
                y: 14.0,
                max_w: 140.0,
                scroll_x: 0.0,
                color: [1.0, 1.0, 1.0, 1.0],
                bold: true,
                scale: 0.9,
                line_h: 16.0,
                ellipsis: true,
            },
            UiTextRun {
                text: "Mudsl 中文 🚀".to_string(),
                x: 16.0,
                y: 48.0,
                max_w: 220.0,
                scroll_x: 0.0,
                color: [0.9, 0.95, 1.0, 1.0],
                bold: false,
                scale: 0.9,
                line_h: 16.0,
                ellipsis: true,
            },
            UiTextRun {
                text: "VeryLongTabTitleThatMustTruncateCleanly".to_string(),
                x: 20.0,
                y: 86.0,
                max_w: 60.0,
                scroll_x: 0.0,
                color: [1.0, 1.0, 0.8, 1.0],
                bold: false,
                scale: 0.9,
                line_h: 16.0,
                ellipsis: true,
            },
            UiTextRun {
                text: "ABCDEFGHIJKLMNO".to_string(),
                x: 40.0,
                y: 124.0,
                max_w: 60.0,
                scroll_x: 18.0,
                color: [0.8, 1.0, 0.8, 1.0],
                bold: false,
                scale: 0.88,
                line_h: 16.0,
                ellipsis: false,
            },
        ],
        overlay_icons: Vec::new(),
        overlay_layers: Vec::new(),
        ime_cursor_rect: None,
        terminal_viewport_transform: ViewportTransform::unscaled(80, 25, 8.0, 16.0),
        terminal_snapped_grid: SnappedGrid::default(),
        chrome,
    };

    let frame = renderer
        .render_offscreen(&scene)
        .expect("offscreen UiTextRun render should succeed")
        .expect("IOSurface slot should be available");
    assert!(frame.wait_completed(Duration::from_secs(5)));
    assert!(!renderer.take_gpu_error_repaint());
    let (w_px, h_px, bpr, pixels) = frame.read_pixels_bgra().expect("readback");

    let count_lit = |x0: u32, y0: u32, x1: u32, y1: u32| -> usize {
        let mut n = 0usize;
        for y in y0..y1.min(h_px) {
            for x in x0..x1.min(w_px) {
                let p = pixel_bgra(&pixels, bpr, x, y);
                if p[0] > 16 || p[1] > 16 || p[2] > 16 {
                    n += 1;
                }
            }
        }
        n
    };

    assert!(count_lit(28, 20, 140, 68) > 80, "'Mudsl' must render crisp pixels");
    // Verify the actual GPU-rendered framebuffer for JetBrains Mono `"Mudsl"` has 5 cleanly
    // separated character ink spans with NO abnormal blank gap between 'M' and 'u'.
    let mut spans: Vec<(u32, u32)> = Vec::new();
    let mut in_span: Option<u32> = None;
    for x in 28..160u32 {
        let mut col_lit = false;
        for y in 20..68u32 {
            let p = pixel_bgra(&pixels, bpr, x, y);
            if p[0] > 32 || p[1] > 32 || p[2] > 32 {
                col_lit = true;
                break;
            }
        }
        match (in_span, col_lit) {
            (None, true) => in_span = Some(x),
            (Some(start), false) => {
                spans.push((start, x - 1));
                in_span = None;
            }
            _ => {}
        }
    }
    if let Some(start) = in_span {
        spans.push((start, 159));
    }
    assert_eq!(
        spans.len(),
        5,
        "expected 5 distinct ink spans for 'Mudsl' in Metal framebuffer, got {spans:?}"
    );
    let gap_mu = spans[1].0.saturating_sub(spans[0].1 + 1);
    let gap_ud = spans[2].0.saturating_sub(spans[1].1 + 1);
    let gap_ds = spans[3].0.saturating_sub(spans[2].1 + 1);
    assert!(
        gap_mu <= gap_ud + 3 && gap_mu <= 6,
        "Metal-rendered JetBrains Mono 'M'-'u' blank gap ({gap_mu}px) must match normal inter-glyph gaps (u-d={gap_ud}px, d-s={gap_ds}px, spans={spans:?})"
    );
    assert!(
        count_lit(28, 90, 320, 140) > 120,
        "'Mudsl 中文 🚀' must render Latin, CJK, and Emoji pixels"
    );
    assert!(
        count_lit(40, 168, 162, 212) > 40,
        "truncated tab title must render inside [20..80]pt"
    );
    assert_eq!(
        count_lit(164, 168, 300, 212),
        0,
        "ellipsis-truncated text must not overflow past x + max_w (80pt = 160px)"
    );
    assert!(
        count_lit(80, 244, 200, 290) > 40,
        "scrolled text field run must render inside [40..100]pt"
    );
    assert_eq!(
        count_lit(0, 244, 78, 290),
        0,
        "scrolled text field run must clip cleanly on left edge (40pt = 80px)"
    );
    assert_eq!(
        count_lit(202, 244, 320, 290),
        0,
        "scrolled text field run must clip cleanly on right edge (100pt = 200px)"
    );
}
