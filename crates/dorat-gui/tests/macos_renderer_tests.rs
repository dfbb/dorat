#![cfg(target_os = "macos")]

use std::collections::HashSet;
use std::time::Duration;

use dorat_client::{ChromeLayout, ChromeViewState, PlatformChrome, build_scene};
use dorat_core::Rgb;
use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{TabExitState, TabMeta, Workspace};
use dorat_gui::macos::font::{CoreTextFontAtlas, INITIAL_ATLAS_SIZE};
use dorat_gui::macos::metal::{MAX_SURFACE_SLOTS, MetalRenderer};
use dorat_gui::macos::window::macos_keycode_to_ghostty_key;
use dorat_vt::{RenderState, Terminal, TerminalConfig};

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
    let chrome_state = ChromeViewState {
        workspaces: vec![Workspace {
            id: "ws-1".to_string(),
            name: Some("Dev".to_string()),
            color: "#89b4fa".to_string(),
            icon: "terminal".to_string(),
            tab_ids: vec!["tab-1".to_string()],
            last_active_tab_id: Some("tab-1".to_string()),
        }],
        active_workspace_id: Some("ws-1".to_string()),
        tabs: vec![TabMeta {
            id: "tab-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "zsh".to_string(),
            custom_title: None,
            cwd: None,
            attention: false,
            exit_state: TabExitState::Running,
        }],
        active_tab_id: Some("tab-1".to_string()),
        ..ChromeViewState::default()
    };
    let chrome = ChromeLayout::compute(PlatformChrome::MacOs, win_w, win_h, &chrome_state);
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

    // Scan first terminal row (y_pt in 36..36+cell_h_pt, x_pt in 0..16*cell_w_pt) for rendered glyphs.
    let row_y0 = (36.0 * scale).floor() as u32;
    let row_y1 = ((36.0 + metrics.cell_h_pt()) * scale).ceil().min(h_px as f32) as u32;
    let row_x1 = ((metrics.cell_w_pt() * 16.0) * scale).ceil().min(w_px as f32) as u32;
    let mut non_bg_pixels = 0usize;
    for y in row_y0..row_y1 {
        for x in 0..row_x1 {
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

    // 5. Verify < 80x25 aspect-fit scaled rendering path (linear filtering) & resize reallocation
    let small_w = 360.0_f32;
    let small_h = 220.0_f32;
    let small_chrome = ChromeLayout::compute(PlatformChrome::MacOs, small_w, small_h, &chrome_state);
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
        small_scene.terminal_viewport_transform.scale < 1.0,
        "small viewport should trigger < 80x25 scaled rendering mode"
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
