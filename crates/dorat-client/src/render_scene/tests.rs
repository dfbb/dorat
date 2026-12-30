use super::*;
use crate::chrome::{ChromeLayout, ChromeViewState, PlatformChrome};
use crate::content_processor::CellSpan;
use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
use dorat_vt::{CellFlags, CursorRenderState, RenderCell, RenderDirty, RenderRow, Rgb as VtRgb};

fn make_row(y: u16, ch: char, fg: VtRgb, bg: Option<VtRgb>) -> RenderRow {
    RenderRow {
        y,
        dirty: true,
        cells: vec![RenderCell {
            grapheme: SmallVec::from_slice(&[ch]),
            cell_span: 1,
            fg,
            bg,
            underline_color: None,
            flags: CellFlags::default(),
        }],
    }
}

fn base_cursor(style: CursorStyle, visible: bool) -> CursorRenderState {
    CursorRenderState {
        visible,
        viewport_visible: visible,
        col: 0,
        row: 0,
        wide_tail: false,
        style,
        blinking: true,
        password_input: false,
    }
}

#[test]
fn cursor_alpha_and_step_ms_match_spec() {
    assert_eq!(cursor_alpha_at(CursorBlinkMode::Off, PowerTier::Full, 0), 1.0);
    assert_eq!(cursor_alpha_at(CursorBlinkMode::Off, PowerTier::Saver, 600), 1.0);

    assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 0), 1.0);
    assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 599), 1.0);
    assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 600), 0.0);
    assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 1200), 1.0);

    assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 0) - 1.0).abs() < 1e-5);
    assert!(
        (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 800)
            - CURSOR_BREATHING_MIN_ALPHA)
            .abs()
            < 1e-5
    );
    assert!(
        (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 1600) - 1.0).abs() < 1e-5
    );
    assert!(
        (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Reduced, 800)
            - CURSOR_BREATHING_MIN_ALPHA)
            .abs()
            < 1e-5
    );

    // PowerTier::Saver downgrades Breathing to classic 600ms Blink (1.0 / 0.0).
    assert_eq!(
        cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 0),
        1.0
    );
    assert_eq!(
        cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 600),
        0.0
    );
    assert_eq!(
        cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 1200),
        1.0
    );

    assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Off, PowerTier::Full), None);
    assert_eq!(
        effective_cursor_step_ms(CursorBlinkMode::Blink, PowerTier::Full),
        Some(CURSOR_BLINK_HALF_PERIOD_MS)
    );
    assert_eq!(
        effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Full),
        Some(33)
    );
    assert_eq!(
        effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Reduced),
        Some(50)
    );
    assert_eq!(
        effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Saver),
        Some(CURSOR_BLINK_HALF_PERIOD_MS)
    );
}

#[test]
fn tab_status_anim_scaled_doubles_step_and_guards_zero() {
    let working = TabStatusIcon::Agent(TabAgentStatus::Working);
    let idle = TabStatusIcon::Agent(TabAgentStatus::Idle);
    assert_eq!(tab_status_anim_step_ms(working), Some(125));
    assert_eq!(tab_status_anim_step_ms_scaled(working, 2), Some(250));
    assert_eq!(tab_status_anim_step_ms_scaled(working, 0), Some(125));
    assert_eq!(tab_status_anim_step_ms_scaled(idle, 2), Some(500));
    assert_eq!(tab_status_anim_step_ms_scaled(TabStatusIcon::ShellPrompt, 2), None);

    // At 125ms, scale=1 advances to frame 1 while scale=2 stays on frame 0.
    assert_ne!(
        tab_status_anim_frame_at_elapsed_scaled(working, 125, 1),
        tab_status_anim_frame_at_elapsed_scaled(working, 125, 2)
    );
    assert_eq!(
        tab_status_anim_frame_at_elapsed_scaled(working, 250, 2),
        tab_status_anim_frame_at_elapsed_scaled(working, 125, 1)
    );
}

#[test]
fn snapped_grid_hit_test_accounts_for_scroll_offset_and_clamps_overscan() {
    let mut grid = SnappedGrid {
        origin_x_px: 10.0,
        origin_y_px: 40.0,
        cell_w_px: 10.0,
        cell_h_px: 20.0,
        scale: 1.0,
        scroll_offset_px: 8.0,
    };
    // Outside viewport bounds always returns None.
    assert_eq!(grid.hit_test_cell_px(15.0, 39.9, 4, 5), None);
    assert_eq!(grid.hit_test_cell_px(15.0, 140.0, 4, 5), None);
    // Inside overscan_above strip [40, 48) clamps to row 0.
    assert_eq!(grid.hit_test_cell_px(15.0, 44.0, 4, 5), Some((0, 0)));
    // Row 0 spans [48, 68), row 1 starts at 68.
    assert_eq!(grid.hit_test_cell_px(15.0, 67.9, 4, 5), Some((0, 0)));
    assert_eq!(grid.hit_test_cell_px(15.0, 68.0, 4, 5), Some((0, 1)));

    // Negative scroll shifts content up: row 0 spans [32, 52), overscan_below [132, 140).
    grid.scroll_offset_px = -8.0;
    assert_eq!(grid.hit_test_cell_px(15.0, 51.9, 4, 5), Some((0, 0)));
    assert_eq!(grid.hit_test_cell_px(15.0, 52.0, 4, 5), Some((0, 1)));
    assert_eq!(grid.hit_test_cell_px(15.0, 136.0, 4, 5), Some((0, 4)));
}

#[test]
fn smooth_scroll_emits_overscan_clip_rect_and_terminal_overlays() {
    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let fg = VtRgb::new(220, 220, 220);
    let bg = VtRgb::new(20, 20, 28);
    let frame = RenderFrame {
        cols: 1,
        rows: 2,
        dirty: RenderDirty::Full,
        cursor: base_cursor(CursorStyle::Bar, true),
        default_fg: fg,
        default_bg: bg,
        cursor_color: Some(VtRgb::new(0, 220, 120)),
        rows_data: vec![
            make_row(0, 'A', fg, Some(VtRgb::new(40, 40, 50))),
            make_row(1, 'B', fg, Some(VtRgb::new(50, 50, 60))),
        ],
        overscan_above: Some(make_row(0, 'T', fg, Some(VtRgb::new(30, 30, 40)))),
        overscan_below: Some(make_row(2, 'Z', fg, Some(VtRgb::new(60, 60, 70)))),
    };
    let mut chrome = ChromeLayout::compute(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        &ChromeViewState::default(),
    );
    chrome.hovered_url_spans = vec![CellSpan {
        row: 0,
        col_start: 0,
        col_end: 1,
    }];

    // Positive scroll (+8px): overscan_above rendered at virtual row -1, terminal_clip_rect set.
    let scene_pos = build_scene_with_opts(
        Some(&frame),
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
            scroll_offset_px: 8.0,
            ..SceneRenderOpts::default()
        },
    );
    assert_eq!(scene_pos.terminal_clip_rect, Some(chrome.terminal_viewport));
    assert_eq!(scene_pos.terminal_snapped_grid.scroll_offset_px, 8.0);
    let chars_pos: Vec<char> = scene_pos.glyphs.iter().map(|g| g.grapheme[0]).collect();
    assert_eq!(chars_pos, vec!['T', 'A', 'B']);
    // Seam check: overscan_above bottom == row 0 top.
    assert!((scene_pos.bg_quads[0].y + scene_pos.bg_quads[0].h - scene_pos.bg_quads[1].y).abs() < 1e-4);
    // Non-block Bar cursor + URL underline both reside in `terminal_overlay_quads`.
    assert_eq!(scene_pos.terminal_overlay_quads.len(), 2);

    // Negative scroll (-8px): overscan_below rendered at virtual row `rows` (2).
    let scene_neg = build_scene_with_opts(
        Some(&frame),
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
            scroll_offset_px: -8.0,
            ..SceneRenderOpts::default()
        },
    );
    assert_eq!(scene_neg.terminal_clip_rect, Some(chrome.terminal_viewport));
    let chars_neg: Vec<char> = scene_neg.glyphs.iter().map(|g| g.grapheme[0]).collect();
    assert_eq!(chars_neg, vec!['A', 'B', 'Z']);
    assert!((scene_neg.bg_quads[1].y + scene_neg.bg_quads[1].h - scene_neg.bg_quads[2].y).abs() < 1e-4);

    // Zero scroll: no scissor clip and no overscan rows emitted.
    let scene_zero = build_scene_with_opts(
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
    assert_eq!(scene_zero.terminal_clip_rect, None);
    let chars_zero: Vec<char> = scene_zero.glyphs.iter().map(|g| g.grapheme[0]).collect();
    assert_eq!(chars_zero, vec!['A', 'B']);
}

#[test]
fn block_cursor_alpha_breathing_hide_and_unfocused_hollow() {
    let mut theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    theme.cursor_color = Some(Rgb::new(200, 200, 200));
    theme.cursor_text = Some(Rgb::new(190, 190, 190));
    let palette = derive_chrome_palette(&theme);
    let fg = VtRgb::new(220, 220, 220);
    let bg = VtRgb::new(20, 20, 20);
    let frame = RenderFrame {
        cols: 1,
        rows: 1,
        dirty: RenderDirty::Full,
        cursor: base_cursor(CursorStyle::Block, true),
        default_fg: fg,
        default_bg: bg,
        cursor_color: None,
        rows_data: vec![make_row(0, 'X', fg, None)],
        overscan_above: None,
        overscan_below: None,
    };
    let chrome = ChromeLayout::compute(
        PlatformChrome::MacOs,
        800.0,
        600.0,
        &ChromeViewState::default(),
    );

    // 1. Alpha 0.0 (Blink off-phase): hides block cursor completely and emits no hollow overlay.
    let hidden = build_scene_with_opts(
        Some(&frame),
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
            cursor_alpha: 0.0,
            minimum_contrast: 3.0,
            ..SceneRenderOpts::default()
        },
    );
    assert!(hidden.bg_quads.is_empty());
    assert!(hidden.terminal_overlay_quads.is_empty());

    // 2. Breathing alpha 0.5: interpolates background toward cursor_rgb and enforces contrast.
    let mid = build_scene_with_opts(
        Some(&frame),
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
            cursor_alpha: 0.5,
            minimum_contrast: 4.5,
            ..SceneRenderOpts::default()
        },
    );
    assert_eq!(mid.bg_quads.len(), 1);
    let expected_bg = lerp_rgb(Rgb::new(20, 20, 20), Rgb::new(200, 200, 200), 0.5);
    assert_eq!(mid.bg_quads[0].color, expected_bg.to_f32_rgba(1.0));
    assert!(mid.terminal_overlay_quads.is_empty());
    // Low-contrast cursor_text (190,190,190) against mid-gray (110,110,110) must be adjusted.
    assert_ne!(mid.glyphs[0].color, Rgb::new(190, 190, 190).to_f32_rgba(1.0));

    // 3. Unfocused window ignores cursor_alpha and draws static 4-edge BlockHollow at alpha 1.0.
    let unfocused = build_scene_with_opts(
        Some(&frame),
        chrome,
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        false,
        None,
        0,
        SceneRenderOpts {
            cursor_alpha: 0.0,
            ..SceneRenderOpts::default()
        },
    );
    assert!(unfocused.bg_quads.is_empty());
    assert_eq!(unfocused.terminal_overlay_quads.len(), 4);
    assert!(
        unfocused
            .terminal_overlay_quads
            .iter()
            .all(|q| (q.color[3] - 1.0).abs() < 1e-6)
    );
}

#[test]
fn ui_font_metrics_and_tab_text_emit_native_ui_text_runs_without_fake_multipliers() {
    let mono = UiFontMetrics::fallback(7.8, 17.0);
    assert!(mono.is_monospace);
    assert!(
        (mono.char_advance('M', false, 0.9) - mono.char_advance('u', false, 0.9)).abs() < 1e-5,
        "monospace UI metrics must give identical advance to 'M' and 'u'"
    );
    assert!(
        (mono.char_advance('l', false, 0.9) - mono.char_advance('u', false, 0.9)).abs() < 1e-5,
        "monospace UI metrics must not shrink 'l' below 'u'"
    );
    assert!(
        (mono.measure_text("Mudsl", false, 0.9) - 5.0 * 7.8 * 0.9).abs() < 1e-4,
        "monospace string width must equal len * cell_w * scale"
    );

    let mut prop = UiFontMetrics::fallback(7.5, 16.0);
    prop.is_monospace = false;
    prop.ascii_regular[(b'M' - 0x20) as usize] = 10.6;
    prop.ascii_regular[(b'u' - 0x20) as usize] = 7.2;
    prop.ascii_regular[(b'l' - 0x20) as usize] = 2.9;
    assert_ne!(
        mono.metrics_hash(),
        prop.metrics_hash(),
        "metrics_hash must distinguish proportional vs monospace advance tables"
    );
    assert!(
        prop.char_advance('M', false, 1.0) > prop.char_advance('u', false, 1.0)
            && prop.char_advance('u', false, 1.0) > prop.char_advance('l', false, 1.0)
    );

    let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let palette = derive_chrome_palette(&theme);
    let state = ChromeViewState {
        tabs: vec![dorat_core::workspace::TabMeta {
            id: "t1".to_string(),
            workspace_id: "ws1".to_string(),
            title: "Mudsl".to_string(),
            initial_title: None,
            custom_title: None,
            cwd: None,
            shell: None,
            exit_state: dorat_core::workspace::TabExitState::Running,
            attention: false,
            agent_status: dorat_core::workspace::TabAgentStatus::None,
            runtime_status: dorat_core::workspace::PaneRuntimeStatus::default(),
            cols: 80,
            rows: 25,
        }],
        active_tab_id: Some("t1".to_string()),
        ..ChromeViewState::default()
    };
    let chrome = ChromeLayout::compute(PlatformChrome::MacOs, 900.0, 600.0, &state);
    let scene = build_scene_with_opts(
        None,
        chrome,
        &theme,
        &palette,
        8.0,
        16.0,
        1.0,
        true,
        None,
        0,
        SceneRenderOpts {
            ui_font_metrics: Some(Arc::new(mono)),
            ..SceneRenderOpts::default()
        },
    );
    let tab_run = scene
        .overlay_ui_texts
        .iter()
        .find(|r| r.text == "Mudsl")
        .expect("tab title 'Mudsl' must be emitted as a single native UiTextRun");
    assert!(tab_run.ellipsis);
    assert!(tab_run.bold);
    assert_eq!(tab_run.scroll_x, 0.0);
    assert!(
        !scene.overlay_glyphs.iter().any(|g| g.use_ui_font),
        "tab titles must not be split into per-char GlyphRequest::ui_text"
    );
}
