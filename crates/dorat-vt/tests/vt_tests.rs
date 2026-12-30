use std::sync::{Arc, Mutex};

use dorat_vt::{
    CursorStyle, KeyAction, KeyEncoder, KeyInput, Mods, ProgramStatusKind, ProgramStatusState,
    ProgressReportState, RenderDirty, RenderRow, RenderState, Rgb, RowWrapFlags,
    SelectionGranularity, SemanticPromptEvent, SemanticPromptKind, SemanticPromptPromptKind,
    SnapshotError, SnapshotRestore, Terminal, TerminalConfig, TerminalEvent, TerminalScrollbar,
    ThemeColors, default_palette_256, vt_build_id,
};

#[test]
fn test_terminal_write_pty_size_color_scheme_and_clipboard_reply() {
    assert!(vt_build_id().starts_with("vt-1.1.0-"));

    let events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let ev_clone = Arc::clone(&events);

    let mut server_term = Terminal::new(
        TerminalConfig {
            cols: 90,
            rows: 30,
            cell_w_px: 10,
            cell_h_px: 20,
            enable_write_pty: true,
            is_dark: true,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("create server terminal");

    // DA1, XTWINOPS 14t/16t, Mode 2048, Color Scheme 996n, OSC 52 write (base64 "hi" = "aGk=")
    server_term.vt_write(b"\x1b[c\x1b[14t\x1b[16t\x1b[?2048h\x1b[?996n\x1b]52;c;aGk=\x07");

    let recorded = events.lock().unwrap();
    let pty_bytes: Vec<u8> = recorded
        .iter()
        .filter_map(|e| match e {
            TerminalEvent::WritePty(b) => Some(b.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let pty_str = String::from_utf8_lossy(&pty_bytes);

    // DA1 reply contains "\x1b[?"
    assert!(pty_str.contains("\x1b[?"), "expected DA1 reply, got {pty_str:?}");
    // 14t text area px: 30*20=600, 90*10=900 -> "\x1b[4;600;900t"
    assert!(pty_str.contains("\x1b[4;600;900t"), "expected 14t reply, got {pty_str:?}");
    // 16t cell px: "\x1b[6;20;10t"
    assert!(pty_str.contains("\x1b[6;20;10t"), "expected 16t reply, got {pty_str:?}");
    // Mode 2048 in-band size report: "\x1b[48;30;90;600;900t"
    assert!(pty_str.contains("\x1b[48;30;90;600;900t"), "expected 2048 reply, got {pty_str:?}");
    // Color scheme dark: "\x1b[?997;1n"
    assert!(pty_str.contains("\x1b[?997;1n"), "expected 996n dark reply, got {pty_str:?}");

    let clip_writes: Vec<Vec<u8>> = recorded
        .iter()
        .filter_map(|e| match e {
            TerminalEvent::ClipboardWrite(b) => Some(b.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(clip_writes, vec![b"hi".to_vec()]);

    // Client replica (enable_write_pty = false) must stay silent on queries.
    let replica_events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let rep_clone = Arc::clone(&replica_events);
    let mut replica = Terminal::new(
        TerminalConfig {
            enable_write_pty: false,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            rep_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("create replica");
    replica.vt_write(b"\x1b[c\x1b[14t\x1b[?996n");
    assert!(
        replica_events
            .lock()
            .unwrap()
            .iter()
            .all(|e| !matches!(e, TerminalEvent::WritePty(_))),
        "replica must never emit WritePty"
    );
}

#[test]
fn test_framed_snapshot_mid_escape_continuation_and_formatter_trim() {
    let mut server = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            scrollback_max_bytes: 2 * 1024 * 1024,
            continuation_max_bytes: 65536,
            enable_write_pty: true,
            ..Default::default()
        },
        None,
    )
    .expect("server");

    // Generate scrollback pages so history_ranges is non-empty, then end mid-CSI!
    for i in 0..300 {
        server.vt_write(format!("scrollback-line-{i:04}\r\n").as_bytes());
    }
    server.vt_write(b"\x1b[?1004h\x1b[?2048h\x1b[?9001h");
    server.vt_write(b"hello\x1b[38;2;10");
    assert!(!server.is_vt_ground());

    let framed = server.encode_snapshot_framed().expect("framed snapshot mid-CSI");
    assert!(!framed.ready_bytes().is_empty());

    let mut restore =
        SnapshotRestore::from_ready_chunk(framed.ready_bytes(), true, 65536).expect("ready decode");
    // Feed remaining CSI bytes right after READY (interleaved with history restore!).
    restore.terminal_mut().vt_write(b";20;30mworld");

    for chunk in &framed.history_ranges {
        let _ = restore
            .decode_history_record(&framed.raw[chunk.clone()])
            .expect("decode record");
    }
    restore.finish_history();

    // Replacing `restore.terminal_mut()` must reject subsequent history decoding instead of UAF.
    let mut swapped_restore =
        SnapshotRestore::from_ready_chunk(framed.ready_bytes(), true, 65536).expect("ready 2");
    let replacement = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            ..Default::default()
        },
        None,
    )
    .expect("replacement");
    let old_term = std::mem::replace(swapped_restore.terminal_mut(), replacement);
    drop(old_term);
    if let Some(first_chunk) = framed.history_ranges.first() {
        assert!(
            swapped_restore
                .decode_history_record(&framed.raw[first_chunk.clone()])
                .is_err(),
            "swapped terminal must fail decode_history_record safely without dereferencing freed handle"
        );
        assert!(swapped_restore.is_history_complete());
    }

    let mut rs = RenderState::new().expect("render state");
    let frame = rs.update(restore.terminal()).expect("update");
    // Find "world" with RGB(10, 20, 30)
    let found_colored_w = frame.rows_data.iter().any(|row| {
        row.cells.iter().any(|c| {
            c.grapheme.as_slice() == ['w'] && c.fg == Rgb::new(10, 20, 30)
        })
    });
    assert!(found_colored_w, "expected RGB(10,20,30) 'w' after mid-CSI continuation");

    // Formatter verification: TRIM=false, no OSC 4 palette dump, strips ?1004h/?2048h/?9001h, appends continuation.
    let vt_bytes = server
        .format_vt_replay(50, false, true)
        .expect("format_vt_replay");
    let vt_str = String::from_utf8_lossy(&vt_bytes);
    assert!(!vt_str.contains("\x1b]4;"), "must omit 256-entry OSC 4 palette");
    assert!(!vt_str.contains("\x1b[?1004h"));
    assert!(!vt_str.contains("\x1b[?2048h"));
    assert!(!vt_str.contains("\x1b[?9001h"));

    // ContinuationOverflow -> wait for ground -> retry succeeds.
    let mut tiny = Terminal::new(
        TerminalConfig {
            continuation_max_bytes: 4,
            ..Default::default()
        },
        None,
    )
    .expect("tiny");
    tiny.vt_write(b"\x1b[38;2;10;20;30");
    assert!(matches!(
        tiny.encode_snapshot_framed(),
        Err(SnapshotError::ContinuationOverflow)
    ));
    tiny.vt_write(b"m");
    assert!(tiny.is_vt_ground());
    assert!(tiny.encode_snapshot_framed().is_ok());
}

#[test]
fn test_key_encoder_never_enables_win32_input_mode() {
    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    term.vt_write(b"\x1b[?9001h");
    assert!(term.is_mode_enabled(9001, false));

    let mut enc = KeyEncoder::new().expect("encoder");
    enc.sync_from_terminal(&term);
    let out = enc.encode(&KeyInput {
        action: KeyAction::Press,
        key: ghostty_vt_sys::GHOSTTY_KEY_A,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: "a".to_string(),
        unshifted_codepoint: 'a' as u32,
    });
    assert_eq!(out, b"a", "WIN32_INPUT must stay disabled even when mode 9001 is set");
}

#[test]
fn test_kitty_keyboard_and_modify_other_keys_reset_restores_legacy_ctrl() {
    let encode_ctrl_a = |term: &Terminal| -> Vec<u8> {
        let mut enc = KeyEncoder::new().expect("encoder");
        enc.sync_from_terminal(term);
        enc.encode(&KeyInput {
            action: KeyAction::Press,
            key: ghostty_vt_sys::GHOSTTY_KEY_A,
            mods: Mods(Mods::CTRL),
            consumed_mods: Mods::default(),
            composing: false,
            utf8: String::new(),
            unshifted_codepoint: 'a' as u32,
        })
    };

    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    assert_eq!(encode_ctrl_a(&term), b"\x01");

    // Nested Kitty pushes + direct CSI = + modifyOtherKeys + KAM on primary,
    // plus nested Kitty pushes on alternate screen.
    term.vt_write(b"\x1b[=1u\x1b[>1u\x1b[>1u\x1b[>4;2m\x1b[2h");
    assert_eq!(encode_ctrl_a(&term), b"\x1b[97;5u");
    term.vt_write(b"\x1b[?1049h\x1b[>1u\x1b[>1u");
    assert_eq!(encode_ctrl_a(&term), b"\x1b[97;5u");

    // Drain alt-screen stack BEFORE leaving, then drain primary + modifyOtherKeys + KAM.
    term.vt_write(b"\x1b[<99u\x1b[?1049l\x1b[<99u\x1b[>4m\x1b[2l");
    assert_eq!(encode_ctrl_a(&term), b"\x01");
    assert!(!term.is_mode_enabled(2, true));

    // Re-entering alt-screen must also have a clean Kitty stack.
    term.vt_write(b"\x1b[?1049h");
    assert_eq!(encode_ctrl_a(&term), b"\x01");

    // Stuck mid-CSI on alt-screen with Kitty enabled -> CAN + RIS resets everything.
    term.vt_write(b"\x1b[>1u\x1b[>4;2m\x1b[1;2");
    assert!(!term.is_vt_ground());
    term.vt_write(b"\x18\x1bc");
    assert!(term.is_vt_ground());
    assert!(!term.is_alt_screen());
    assert_eq!(encode_ctrl_a(&term), b"\x01");
}

#[test]
fn test_render_state_graphemes_and_default_theme_preserves_dynamic_osc() {
    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    let palette = default_palette_256();
    term.apply_default_theme(&ThemeColors {
        fg: Rgb::new(200, 200, 200),
        bg: Rgb::new(10, 10, 10),
        cursor: None,
        palette,
        is_dark: true,
    })
    .unwrap();

    // Dynamic OSC 10 fg override + ZWJ emoji grapheme cluster
    term.vt_write("\x1b]10;#112233\x07\u{1f468}\u{200d}\u{1f4bb}".as_bytes());

    // Now re-apply a different default theme (simulating --remote-host local theme override after READY).
    term.apply_default_theme(&ThemeColors {
        fg: Rgb::new(250, 250, 250),
        bg: Rgb::new(240, 240, 240),
        cursor: None,
        palette,
        is_dark: false,
    })
    .unwrap();

    let mut rs = RenderState::new().unwrap();
    let frame = rs.update(&term).unwrap();
    assert_eq!(frame.default_bg, Rgb::new(240, 240, 240));
    assert_eq!(
        frame.default_fg,
        Rgb::new(0x11, 0x22, 0x33),
        "dynamic OSC 10 override must be preserved when changing default theme"
    );
    let first_cell = &frame.rows_data[0].cells[0];
    let grapheme_str: String = first_cell.grapheme.iter().collect();
    assert_eq!(grapheme_str, "\u{1f468}\u{200d}\u{1f4bb}");
    assert_eq!(first_cell.cell_span, 2);
}

#[test]
fn test_render_state_cleans_dirty_between_idle_updates() {
    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    let mut rs = RenderState::new().expect("render state");

    // Initial update captures full screen and cleans render state afterwards.
    let first = rs.update(&term).expect("first update");
    assert_eq!(first.dirty, RenderDirty::Full);

    // Second update with no new writes must report Clean and no dirty rows.
    let idle = rs.update(&term).expect("idle update");
    assert_eq!(idle.dirty, RenderDirty::Clean);
    assert!(
        idle.rows_data.iter().all(|row| !row.dirty),
        "idle update must have all rows clean"
    );

    // Writing to the terminal must report Partial/Full with the modified row dirty.
    term.vt_write(b"hello dirty row");
    let after_write = rs.update(&term).expect("update after write");
    assert!(
        matches!(after_write.dirty, RenderDirty::Partial | RenderDirty::Full),
        "expected Partial or Full after write, got {:?}",
        after_write.dirty
    );
    assert!(after_write.rows_data[0].dirty);

    // Subsequent idle update returns to Clean again, and explicit clean() is idempotent.
    let idle_again = rs.update(&term).expect("second idle update");
    assert_eq!(idle_again.dirty, RenderDirty::Clean);
    assert!(idle_again.rows_data.iter().all(|row| !row.dirty));
    rs.clean().expect("explicit idempotent clean");
}

#[test]
fn test_synchronized_output_mode_2026() {
    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    assert!(!term.is_synchronized_output_enabled());

    term.vt_write(b"\x1b[?2026h");
    assert!(term.is_synchronized_output_enabled());

    term.vt_write(b"buffered frame");
    assert!(term.is_synchronized_output_enabled());

    term.vt_write(b"\x1b[?2026l");
    assert!(!term.is_synchronized_output_enabled());
}

#[test]
fn test_viewport_cell_hyperlink_uri_short_and_long() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    let short_uri = "https://example.com/docs?q=1";
    let long_uri = format!("https://example.com/long/{}", "x".repeat(320));

    term.vt_write(format!("\x1b]8;;{short_uri}\x1b\\Click\x1b]8;;\x1b\\ plain\r\n").as_bytes());
    term.vt_write(format!("\x1b]8;;{long_uri}\x1b\\Long\x1b]8;;\x1b\\").as_bytes());

    let flags0 = term.viewport_row_flags(0).expect("row 0 flags");
    assert!(flags0.has_hyperlink);

    for col in 0..5 {
        assert_eq!(
            term.viewport_cell_hyperlink_uri(col, 0).as_deref(),
            Some(short_uri),
            "expected short OSC 8 URI at col {col}"
        );
    }
    assert_eq!(term.viewport_cell_hyperlink_uri(5, 0), None);
    assert_eq!(term.viewport_cell_hyperlink_uri(6, 0), None);

    // >256B URI exercises the GHOSTTY_OUT_OF_SPACE second-call buffer resize path.
    for col in 0..4 {
        assert_eq!(
            term.viewport_cell_hyperlink_uri(col, 1).as_deref(),
            Some(long_uri.as_str()),
            "expected long OSC 8 URI at col {col}"
        );
    }
    assert_eq!(term.viewport_cell_hyperlink_uri(4, 1), None);

    // Out-of-bounds queries must safely return None.
    assert_eq!(term.viewport_cell_hyperlink_uri(40, 0), None);
    assert_eq!(term.viewport_cell_hyperlink_uri(0, 10), None);

    let row0_cells = term.viewport_row_cells(0);
    assert_eq!(row0_cells.len(), 40);
    assert!(row0_cells[0].has_hyperlink);
    assert!(row0_cells[4].has_hyperlink);
    assert!(!row0_cells[5].has_hyperlink);
    assert!(!row0_cells[6].has_hyperlink);
}

#[test]
fn test_viewport_row_cells_underline_and_wide_spacer() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    // Plain "ab", SGR 4 single underline "cd", SGR 4:3 curly underline "ef", SGR 24 reset "gh", CJK wide "中"
    term.vt_write("ab\x1b[4mcd\x1b[4:3mef\x1b[24mgh中".as_bytes());

    let cells = term.viewport_row_cells(0);
    assert_eq!(cells.len(), 40);
    for (i, c) in cells.iter().enumerate() {
        assert_eq!(c.col as usize, i);
    }

    assert_eq!(cells[0].codepoint, 'a');
    assert!(!cells[0].underlined);
    assert_eq!(cells[1].codepoint, 'b');
    assert!(!cells[1].underlined);

    assert_eq!(cells[2].codepoint, 'c');
    assert!(cells[2].underlined);
    assert_eq!(cells[3].codepoint, 'd');
    assert!(cells[3].underlined);

    assert_eq!(cells[4].codepoint, 'e');
    assert!(cells[4].underlined);
    assert_eq!(cells[5].codepoint, 'f');
    assert!(cells[5].underlined);

    assert_eq!(cells[6].codepoint, 'g');
    assert!(!cells[6].underlined);
    assert_eq!(cells[7].codepoint, 'h');
    assert!(!cells[7].underlined);

    assert_eq!(cells[8].codepoint, '中');
    assert!(!cells[8].wide_spacer);
    assert!(cells[9].wide_spacer);

    // Unwritten trailing cell maps to space and is not underlined.
    assert_eq!(cells[15].codepoint, ' ');
    assert!(!cells[15].underlined);

    // Out-of-bounds row yields empty vec.
    assert!(term.viewport_row_cells(10).is_empty());
}

#[test]
fn test_viewport_row_cells_omits_wide_spacer_head_on_soft_wrap() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 10,
            rows: 4,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    // 9 narrow ASCII chars fill cols 0..=8; printing 2-column '中' forces a soft wrap:
    // Ghostty places GHOSTTY_CELL_WIDE_SPACER_HEAD at (9, 0) and wraps '中' + SPACER_TAIL to (0..=1, 1).
    term.vt_write("abcdefghi中".as_bytes());

    let flags0 = term.viewport_row_flags(0).expect("row 0 flags");
    assert!(flags0.wrap, "row 0 must soft-wrap before wrapped wide char");
    let flags1 = term.viewport_row_flags(1).expect("row 1 flags");
    assert!(flags1.wrap_continuation, "row 1 must be a wrap continuation");

    let row0 = term.viewport_row_cells(0);
    assert_eq!(
        row0.len(),
        9,
        "SPACER_HEAD at col 9 must be omitted from viewport_row_cells"
    );
    assert_eq!(row0.last().unwrap().col, 8);
    assert_eq!(row0.last().unwrap().codepoint, 'i');
    assert!(!row0.last().unwrap().wide_spacer);
    assert!(
        row0.iter().all(|c| !c.wide_spacer && c.col < 9),
        "no narrow row cell before wrapped wide char should carry wide_spacer or col 9"
    );

    let row1 = term.viewport_row_cells(1);
    assert_eq!(row1.len(), 10);
    assert_eq!(row1[0].col, 0);
    assert_eq!(row1[0].codepoint, '中');
    assert!(!row1[0].wide_spacer);
    assert_eq!(row1[1].col, 1);
    assert!(row1[1].wide_spacer, "SPACER_TAIL must still set wide_spacer = true");
}

#[test]
fn test_viewport_row_flags_soft_wrap() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 10,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    let long_line = "a".repeat(35);
    term.vt_write(format!("{long_line}\r\nshort").as_bytes());

    assert_eq!(
        term.viewport_row_flags(0),
        Some(RowWrapFlags {
            wrap: true,
            wrap_continuation: false,
            has_hyperlink: false,
        })
    );
    assert_eq!(
        term.viewport_row_flags(1),
        Some(RowWrapFlags {
            wrap: false,
            wrap_continuation: true,
            has_hyperlink: false,
        })
    );
    assert_eq!(
        term.viewport_row_flags(2),
        Some(RowWrapFlags {
            wrap: false,
            wrap_continuation: false,
            has_hyperlink: false,
        })
    );
    assert_eq!(term.viewport_row_flags(10), None);
}

#[test]
fn test_is_mouse_tracking_enabled_modes() {
    let mut term = Terminal::new(TerminalConfig::default(), None).expect("term");
    assert!(!term.is_mouse_tracking_enabled());

    // ?1006h (SGR mouse format) alone does NOT enable mouse tracking.
    term.vt_write(b"\x1b[?1006h");
    assert!(!term.is_mouse_tracking_enabled());

    for (on, off) in [
        (b"\x1b[?9h".as_slice(), b"\x1b[?9l".as_slice()),
        (b"\x1b[?1000h".as_slice(), b"\x1b[?1000l".as_slice()),
        (b"\x1b[?1002h".as_slice(), b"\x1b[?1002l".as_slice()),
        (b"\x1b[?1003h".as_slice(), b"\x1b[?1003l".as_slice()),
    ] {
        term.vt_write(on);
        assert!(
            term.is_mouse_tracking_enabled(),
            "expected tracking enabled after {:?}",
            String::from_utf8_lossy(on)
        );
        term.vt_write(off);
        assert!(
            !term.is_mouse_tracking_enabled(),
            "expected tracking disabled after {:?} even with ?1006h active",
            String::from_utf8_lossy(off)
        );
    }
}

#[test]
fn test_cursor_position_tracks_prints_and_cup() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    assert_eq!(term.cursor_position(), (0, 0));

    term.vt_write(b"hello");
    assert_eq!(term.cursor_position(), (5, 0));

    term.vt_write(b"\r\nabc");
    assert_eq!(term.cursor_position(), (3, 1));

    // CUP is 1-indexed (row 5, col 12 -> 0-indexed (11, 4))
    term.vt_write(b"\x1b[5;12H");
    assert_eq!(term.cursor_position(), (11, 4));
}

#[test]
fn test_format_primary_screen_replay_while_in_alt_screen() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("term");

    for i in 0..30 {
        term.vt_write(format!("primary-line-{i:02}\r\n").as_bytes());
    }
    term.vt_write(b"primary-bottom-marker");
    assert!(!term.is_alt_screen());

    // Direct primary-screen replay fast path.
    let direct_replay = term
        .format_primary_screen_replay(50)
        .expect("primary replay while on primary screen");
    let direct_str = String::from_utf8_lossy(&direct_replay);
    assert!(direct_str.contains("primary-line-00"));
    assert!(direct_str.contains("primary-bottom-marker"));

    // Enter alt screen (?1049h) and draw alt-only content.
    term.vt_write(b"\x1b[?1049h\x1b[2J\x1b[Halt-screen-tui-only");
    assert!(term.is_alt_screen());

    let alt_replay = term
        .format_primary_screen_replay(50)
        .expect("primary replay while in alt screen");

    // Original terminal must remain untouched on the alt screen.
    assert!(term.is_alt_screen());

    let replay_str = String::from_utf8_lossy(&alt_replay);
    assert!(
        replay_str.contains("primary-line-00"),
        "expected primary scrollback preserved, got: {replay_str:?}"
    );
    assert!(
        replay_str.contains("primary-bottom-marker"),
        "expected primary active content preserved, got: {replay_str:?}"
    );
    assert!(
        !replay_str.contains("alt-screen-tui-only"),
        "alt-screen content must not leak into primary screen replay"
    );

    // Replaying into a fresh terminal restores primary screen + scrollback.
    let mut restored = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("restored");
    restored.vt_write(&alt_replay);
    assert!(!restored.is_alt_screen());
    assert!(
        restored.scrollback_rows() >= 20,
        "expected restored scrollback rows >= 20, got {}",
        restored.scrollback_rows()
    );
    let visible_text: String = (0..10)
        .map(|y| {
            restored
                .viewport_row_cells(y)
                .into_iter()
                .map(|c| c.codepoint)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        visible_text.contains("primary-bottom-marker"),
        "expected visible restored screen to contain primary-bottom-marker, got:\n{visible_text}"
    );
}

#[test]
fn test_set_write_pty_enabled_toggle_for_silent_replay() {
    let events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let ev_clone = Arc::clone(&events);

    let mut term = Terminal::new(
        TerminalConfig {
            enable_write_pty: false,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("term");

    // Silent replay phase: DA1, Bell, OSC 52, OSC 0 title must not emit callbacks.
    term.vt_write(b"\x1b[c\x07\x1b]52;c;aGk=\x07\x1b]0;old-title\x07");
    assert!(
        events.lock().unwrap().is_empty(),
        "silent replay must emit no PTY/bell/clipboard/title events"
    );

    // Re-enable before waking live PTY.
    term.set_write_pty_enabled(true).expect("enable write_pty");
    term.vt_write(b"\x1b[c\x07");
    {
        let recorded = events.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|e| matches!(e, TerminalEvent::WritePty(_))),
            "expected WritePty response after set_write_pty_enabled(true)"
        );
        assert!(
            recorded.iter().any(|e| matches!(e, TerminalEvent::Bell)),
            "expected Bell after set_write_pty_enabled(true)"
        );
    }

    // Can disable again symmetrically.
    events.lock().unwrap().clear();
    term.set_write_pty_enabled(false)
        .expect("disable write_pty");
    term.vt_write(b"\x1b[c\x07\x1b]0;suppressed\x07");
    assert!(
        events.lock().unwrap().is_empty(),
        "expected callbacks silenced again after set_write_pty_enabled(false)"
    );
}

fn encode_base64_for_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn test_program_status_abi_sizes() {
    assert_eq!(
        std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalProgressReport>(),
        8
    );
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(
            std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalProgramStatus>(),
            80
        );
        assert_eq!(
            std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalSemanticPrompt>(),
            48
        );
    }
    #[cfg(target_pointer_width = "32")]
    {
        assert_eq!(
            std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalProgramStatus>(),
            44
        );
        assert_eq!(
            std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalSemanticPrompt>(),
            32
        );
    }
    assert_eq!(ghostty_vt_sys::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT, 31);
    assert_eq!(ghostty_vt_sys::GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT, 43);
    assert_eq!(ghostty_vt_sys::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS, 47);
}

#[test]
fn test_osc_7501_callback_query_reply_and_ris_clear() {
    let events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let ev_clone = Arc::clone(&events);

    let mut term = Terminal::new(
        TerminalConfig {
            enable_write_pty: true,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("create terminal");

    // 1. Support query replies automatically through WritePty.
    term.vt_write(b"\x1b]7501;?\x07");
    {
        let recorded = events.lock().unwrap();
        let pty_bytes: Vec<u8> = recorded
            .iter()
            .filter_map(|e| match e {
                TerminalEvent::WritePty(b) => Some(b.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let reply = String::from_utf8_lossy(&pty_bytes);
        assert!(
            reply.contains("7501;?:states="),
            "expected OSC 7501 query reply containing 7501;?:states=, got {reply:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|e| !matches!(e, TerminalEvent::ProgramStatus(_))),
            "support query must not emit a ProgramStatus event"
        );
    }

    // 2. Blocked permission report decodes fields cleanly.
    events.lock().unwrap().clear();
    term.vt_write(b"\x1b]7501;state=blocked:kind=permission:app=codex:msg=QXBwbHk/\x1b\\");
    {
        let recorded = events.lock().unwrap();
        let reports: Vec<_> = recorded
            .iter()
            .filter_map(|e| match e {
                TerminalEvent::ProgramStatus(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 1);
        let r = reports[0];
        assert_eq!(r.state, ProgramStatusState::Blocked);
        assert_eq!(r.kind, ProgramStatusKind::Permission);
        assert_eq!(r.progress, None);
        assert_eq!(r.id, "");
        assert_eq!(r.app, "codex");
        assert_eq!(r.title, "");
        assert_eq!(r.message, "Apply?");
    }

    // 3. Untrusted BiDi overrides are stripped and decoded text is capped at 512 bytes.
    events.lock().unwrap().clear();
    let mut dirty_msg = String::from("\u{202E}safe\u{2066}\u{200F}-");
    dirty_msg.push_str(&"x".repeat(600));
    let encoded_msg = encode_base64_for_test(dirty_msg.as_bytes());
    let seq = format!("\x1b]7501;state=working:progress=42:id=sub/1:app=codex:msg={encoded_msg}\x07");
    term.vt_write(seq.as_bytes());
    {
        let recorded = events.lock().unwrap();
        let reports: Vec<_> = recorded
            .iter()
            .filter_map(|e| match e {
                TerminalEvent::ProgramStatus(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 1);
        let r = reports[0];
        assert_eq!(r.state, ProgramStatusState::Working);
        assert_eq!(r.progress, Some(42));
        assert_eq!(r.id, "sub/1");
        assert!(r.message.starts_with("safe-"));
        assert_eq!(r.message.len(), 512);
        assert!(!r.message.contains('\u{202E}'));
        assert!(!r.message.contains('\u{2066}'));
        assert!(!r.message.contains('\u{200F}'));
    }

    // 4. Full reset (RIS, ESC c) emits ProgramStatus Clear with empty id.
    events.lock().unwrap().clear();
    term.vt_write(b"\x1bc");
    {
        let recorded = events.lock().unwrap();
        let cleared = recorded.iter().any(|e| {
            matches!(
                e,
                TerminalEvent::ProgramStatus(r)
                    if r.state == ProgramStatusState::Clear && r.id.is_empty()
            )
        });
        assert!(
            cleared,
            "RIS must emit ProgramStatus Clear with empty id, got {recorded:?}"
        );
    }
}

#[test]
fn test_osc_7501_silent_mode_suppresses_query_and_events() {
    let events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let ev_clone = Arc::clone(&events);

    let mut term = Terminal::new(
        TerminalConfig {
            enable_write_pty: false,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("create silent terminal");

    // Silent mode (client replica or dormant replay): zero WritePty and zero status/prompt/progress events.
    term.vt_write(b"\x1b]7501;?\x07\x1b]7501;state=working\x07\x1b]133;A\x07\x1b]9;4;1;50\x07");
    assert!(
        events.lock().unwrap().is_empty(),
        "silent mode must suppress OSC 7501/133/9;4 callbacks and queries"
    );

    // Enabling write_pty attaches all status callbacks.
    term.set_write_pty_enabled(true).expect("enable write_pty");
    term.vt_write(b"\x1b]7501;state=working\x07");
    {
        let recorded = events.lock().unwrap();
        assert!(
            recorded.iter().any(|e| matches!(
                e,
                TerminalEvent::ProgramStatus(r) if r.state == ProgramStatusState::Working
            )),
            "expected ProgramStatus Working after set_write_pty_enabled(true), got {recorded:?}"
        );
    }

    // Disabling write_pty detaches them cleanly again.
    events.lock().unwrap().clear();
    term.set_write_pty_enabled(false)
        .expect("disable write_pty");
    term.vt_write(b"\x1b]7501;?\x07\x1b]7501;state=done\x07\x1b]133;A\x07\x1b]9;4;0\x07");
    assert!(
        events.lock().unwrap().is_empty(),
        "re-disabled silent mode must suppress OSC 7501/133/9;4 again"
    );
}

#[test]
fn test_osc_133_and_osc_9_4_callbacks() {
    let events = Arc::new(Mutex::new(Vec::<TerminalEvent>::new()));
    let ev_clone = Arc::clone(&events);

    let mut term = Terminal::new(
        TerminalConfig {
            enable_write_pty: true,
            ..Default::default()
        },
        Some(Box::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        })),
    )
    .expect("create terminal");

    term.vt_write(b"\x1b]133;A\x07\x1b]133;D;2\x07\x1b]9;4;0\x07\x1b]9;4;1;65\x07");

    let recorded = events.lock().unwrap();
    assert!(
        recorded.iter().any(|e| matches!(
            e,
            TerminalEvent::SemanticPrompt(SemanticPromptEvent {
                kind: SemanticPromptKind::PromptStart,
                prompt_kind: SemanticPromptPromptKind::Primary,
                exit_code: None,
            })
        )),
        "expected PromptStart, got {recorded:?}"
    );
    assert!(
        recorded.iter().any(|e| matches!(
            e,
            TerminalEvent::SemanticPrompt(SemanticPromptEvent {
                kind: SemanticPromptKind::CommandEnd,
                exit_code: Some(2),
                ..
            })
        )),
        "expected CommandEnd with exit_code Some(2), got {recorded:?}"
    );
    assert!(
        recorded.iter().any(|e| matches!(
            e,
            TerminalEvent::ProgressReport {
                state: ProgressReportState::Remove,
                progress: None,
            }
        )),
        "expected ProgressReport Remove, got {recorded:?}"
    );
    assert!(
        recorded.iter().any(|e| matches!(
            e,
            TerminalEvent::ProgressReport {
                state: ProgressReportState::Set,
                progress: Some(65),
            }
        )),
        "expected ProgressReport Set(65), got {recorded:?}"
    );
}

#[test]
fn test_viewport_plain_text_reads_active_screen_when_scrolled_up() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 10,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    term.vt_write(b"old_error_line\r\n");
    for i in 0..38 {
        term.vt_write(format!("filler-line-{i:02}\r\n").as_bytes());
    }
    let long_wrapped = format!("current_prompt_line {}", "w".repeat(75));
    term.vt_write(long_wrapped.as_bytes());

    assert!(
        term.scrollback_rows() >= 20,
        "expected scrollback rows >= 20, got {}",
        term.scrollback_rows()
    );

    // Scroll viewport up 20 lines into scrollback history.
    term.scroll_viewport_delta(-20).expect("scroll viewport up");

    let text = term
        .viewport_plain_text()
        .expect("viewport_plain_text on scrolled terminal");
    assert!(
        text.contains(&long_wrapped),
        "expected active unwrapped prompt line, got:\n{text}"
    );
    assert!(
        !text.contains("old_error_line"),
        "scrolled-up scrollback line must never leak into viewport_plain_text:\n{text}"
    );
    assert!(
        !text.contains("\r\n"),
        "viewport_plain_text must normalize CRLF to LF"
    );
}

#[test]
fn test_active_row_prefix_text_preserves_trailing_space_and_excludes_rprompt() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 10,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    // Empty / zero-column / out-of-bounds guards.
    assert_eq!(term.active_row_prefix_text(0, 0).unwrap(), "");
    assert_eq!(term.active_row_prefix_text(1, 10).unwrap(), "");

    // Row 0: prompt with trailing space + RPROMPT far to the right of cursor.
    term.vt_write(b"dfbb-m5-max:~ > \x1b[1;60HRPROMPT\x1b[1;17H");
    let (cx0, cy0) = term.cursor_position();
    assert_eq!((cx0, cy0), (16, 0));
    assert_eq!(
        term.active_row_prefix_text(cx0, cy0).unwrap(),
        "dfbb-m5-max:~ > "
    );

    // Row 1: whitespace-only prefix before cursor.
    term.vt_write(b"\r\n    ");
    let (cx1, cy1) = term.cursor_position();
    assert_eq!((cx1, cy1), (4, 1));
    assert_eq!(term.active_row_prefix_text(cx1, cy1).unwrap(), "    ");

    // Row 2: wide CJK glyph before prompt terminator, plus wide glyph right before cursor.
    term.vt_write("\r\n~/中 > ".as_bytes());
    let (cx2, cy2) = term.cursor_position();
    assert_eq!((cx2, cy2), (7, 2));
    assert_eq!(term.active_row_prefix_text(cx2, cy2).unwrap(), "~/中 > ");
    term.vt_write("\r\n~/中".as_bytes());
    let (cx3, cy3) = term.cursor_position();
    assert_eq!((cx3, cy3), (4, 3));
    assert_eq!(term.active_row_prefix_text(cx3, cy3).unwrap(), "~/中");

    // Push lines into scrollback and scroll viewport up; active row prefix must ignore viewport scroll.
    for i in 0..15 {
        term.vt_write(format!("\r\nscroll-fill-{i:02}").as_bytes());
    }
    term.vt_write(b"\r\nafter-scroll > ");
    let (cx_active, cy_active) = term.cursor_position();
    term.scroll_viewport_delta(-10).expect("scroll viewport up");
    assert_eq!(
        term.active_row_prefix_text(cx_active, cy_active).unwrap(),
        "after-scroll > "
    );
}

#[test]
fn test_selection_unwraps_soft_wrapped_lines_and_preserves_hard_newlines() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 12,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    // 1. 120-char ASCII line soft-wraps across row 0 (80 cols) and row 1 (40 cols).
    let ascii_120 = format!("{}{}", "a".repeat(80), "b".repeat(40));
    term.vt_write(ascii_120.as_bytes());
    // Hard newline followed by a short line on row 2.
    term.vt_write(b"\r\nhard-next-line\r\n");

    // 2. Wide CJK line soft-wrapping across row 3 (40 chars = 80 cells) and row 4 (10 chars = 20 cells).
    let cjk_even: String = "汉".repeat(40) + &"字".repeat(10);
    term.vt_write(cjk_even.as_bytes());
    term.vt_write(b"\r\n");

    // 3. Odd-column wide CJK soft wrap: leading 'x' + 45 CJK chars triggers spacer wrap at col 79
    //    between row 5 (1 + 39*2 = 79 cells + 1 spacer) and row 6 (6*2 = 12 cells).
    let cjk_spacer: String = format!("x{}{}", "中".repeat(39), "文".repeat(6));
    term.vt_write(cjk_spacer.as_bytes());
    term.vt_write(b"\r\ntail");

    // Soft-wrapped 120-char ASCII line unwraps without a newline.
    let unwrapped_ascii = term
        .extract_selection_text((0, 0), (39, 1))
        .expect("extract soft-wrapped ASCII");
    assert_eq!(unwrapped_ascii, ascii_120);
    assert!(!unwrapped_ascii.contains('\n'));

    // Selection spanning soft wrap + hard \r\n unwraps the soft wrap and preserves the hard newline.
    let ascii_plus_hard = term
        .extract_selection_text((0, 0), (13, 2))
        .expect("extract ASCII + hard newline");
    assert_eq!(ascii_plus_hard, format!("{ascii_120}\nhard-next-line"));

    // Exact-width CJK soft wrap unwraps cleanly without inserting a newline.
    let unwrapped_cjk_even = term
        .extract_selection_text((0, 3), (19, 4))
        .expect("extract even-boundary CJK soft wrap");
    assert_eq!(unwrapped_cjk_even, cjk_even);
    assert!(!unwrapped_cjk_even.contains('\n'));

    // Spacer-wrapped wide CJK line unwraps cleanly and preserves the subsequent hard newline.
    let unwrapped_cjk_spacer = term
        .extract_selection_text((0, 5), (11, 6))
        .expect("extract spacer-wrapped CJK soft wrap");
    assert_eq!(unwrapped_cjk_spacer, cjk_spacer);
    assert!(!unwrapped_cjk_spacer.contains('\n'));

    let cjk_spacer_plus_tail = term
        .extract_selection_text((0, 5), (3, 7))
        .expect("extract spacer-wrapped CJK + hard newline");
    assert_eq!(cjk_spacer_plus_tail, format!("{cjk_spacer}\ntail"));
}

#[test]
fn test_cross_screen_shift_click_extend_and_shrink_across_scrollback() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 5,
            scrollback_max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    for i in 0..30 {
        if i > 0 {
            term.vt_write(b"\r\n");
        }
        term.vt_write(format!("line-{i:02}").as_bytes());
    }
    assert_eq!(term.scrollback_rows(), 25);

    // Viewport at bottom shows line-25..line-29. Select line-26..line-27.
    term.set_selection_viewport((0, 1), (6, 2), false)
        .expect("set initial selection");
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("line-26\nline-27")
    );

    // Scroll up 20 rows -> viewport shows line-05..line-09 (selection is off-screen below).
    term.scroll_viewport_delta(-20).expect("scroll up 20");
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("line-26\nline-27"),
        "scrolling away must preserve tracked selection text"
    );

    // Shift+Click at line-06 (above selection) -> extends upward keeping line-27 fixed.
    assert!(term.extend_selection_viewport((0, 1), false).unwrap());
    let up_text = term.extract_active_selection_text().unwrap().unwrap();
    let up_lines: Vec<&str> = up_text.lines().collect();
    assert_eq!(up_lines.first().copied(), Some("line-06"));
    assert_eq!(up_lines.last().copied(), Some("line-27"));
    assert_eq!(up_lines.len(), 22);

    // Scroll down 5 rows -> viewport shows line-10..line-14.
    // Shift+Click at line-11 (inside selection, closer to top line-06) -> shrinks top edge.
    term.scroll_viewport_delta(5).expect("scroll down 5");
    assert!(term.extend_selection_viewport((0, 1), false).unwrap());
    let shrink_top = term.extract_active_selection_text().unwrap().unwrap();
    let shrink_top_lines: Vec<&str> = shrink_top.lines().collect();
    assert_eq!(shrink_top_lines.first().copied(), Some("line-11"));
    assert_eq!(shrink_top_lines.last().copied(), Some("line-27"));
    assert_eq!(shrink_top_lines.len(), 17);

    // Scroll down 10 rows -> viewport shows line-20..line-24.
    // Shift+Click at line-23 (inside selection, closer to bottom line-27) -> shrinks bottom edge.
    term.scroll_viewport_delta(10).expect("scroll down 10");
    assert!(term.extend_selection_viewport((6, 3), false).unwrap());
    let shrink_bot = term.extract_active_selection_text().unwrap().unwrap();
    let shrink_bot_lines: Vec<&str> = shrink_bot.lines().collect();
    assert_eq!(shrink_bot_lines.first().copied(), Some("line-11"));
    assert_eq!(shrink_bot_lines.last().copied(), Some("line-23"));
    assert_eq!(shrink_bot_lines.len(), 13);

    // Scroll to bottom -> viewport shows line-25..line-29.
    // Shift+Click at line-28 (below selection) -> extends downward keeping line-11 fixed.
    term.scroll_viewport_bottom().expect("scroll bottom");
    assert!(term.extend_selection_viewport((6, 3), false).unwrap());
    let ext_bot = term.extract_active_selection_text().unwrap().unwrap();
    let ext_bot_lines: Vec<&str> = ext_bot.lines().collect();
    assert_eq!(ext_bot_lines.first().copied(), Some("line-11"));
    assert_eq!(ext_bot_lines.last().copied(), Some("line-28"));
    assert_eq!(ext_bot_lines.len(), 18);

    // Plain click anchor -> scroll up -> Shift+Click builds cross-screen selection.
    term.begin_selection_viewport((6, 4)).unwrap(); // line-29 col 6
    assert!(!term.has_selection());
    term.scroll_viewport_delta(-10).unwrap(); // line-15..line-19
    assert!(term.extend_selection_viewport((0, 2), false).unwrap()); // line-17 col 0
    let from_anchor = term.extract_active_selection_text().unwrap().unwrap();
    let anchor_lines: Vec<&str> = from_anchor.lines().collect();
    assert_eq!(anchor_lines.first().copied(), Some("line-17"));
    assert_eq!(anchor_lines.last().copied(), Some("line-29"));
    assert_eq!(anchor_lines.len(), 13);

    // Switching from primary to alternate screen must never reuse a primary-screen anchor.
    term.begin_selection_viewport((0, 0)).unwrap();
    term.vt_write(b"\x1b[?1049hALT-SCREEN");
    assert!(term.is_alt_screen());
    assert!(
        !term.extend_selection_viewport((5, 0), false).unwrap(),
        "primary anchor must not leak onto alternate screen"
    );
}

#[test]
fn test_select_word_and_line_delimiters_cjk_softwrap_and_word_drag() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            scrollback_max_bytes: 64 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    // Row 0: delimiters, file names, paths, single-char word, and box-drawing vertical bar.
    // Row 1: wide CJK characters mixed with ASCII extension.
    // Row 2..=3: 46-char soft-wrapped single token ("prefix_" + 39 'z').
    // Row 4: indented line with multiple words.
    // Row 5: blank line.
    // Row 6: trailing line.
    let wrapped_word = format!("prefix_{}", "z".repeat(39));
    let payload = format!(
        "cat SRP174132.csv /tmp/a-b.c:x │tok_1│\r\n\
         测试 分析.docx 完成\r\n\
         {wrapped_word}\r\n\
         \x20   indented alpha beta gamma\r\n\
         \r\n\
         last_row_token"
    );
    term.vt_write(payload.as_bytes());

    // 1. Word selection with Ghostty boundaries (keeps '.', '_', '-', '/'; splits on ' ', ':', '│').
    assert!(term.select_word_viewport((8, 0)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("SRP174132.csv")
    );
    assert!(term.select_word_viewport((22, 0)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("/tmp/a-b.c")
    );
    assert!(term.select_word_viewport((29, 0)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("x")
    );
    assert!(term.active_selection_is_single_cell());
    assert!(term.select_word_viewport((33, 0)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("tok_1")
    );

    // 2. Wide CJK characters: clicking head OR spacer tail selects full CJK+ASCII token.
    // "测试 分析.docx 完成" -> cols: 测(0..1) 试(2..3) ' '(4) 分(5..6) 析(7..8) '.'(9) d(10) o(11) c(12) x(13)
    assert!(term.select_word_viewport((5, 1)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("分析.docx")
    );
    assert!(term.select_word_viewport((6, 1)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("分析.docx")
    );
    assert!(term.select_word_viewport((11, 1)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("分析.docx")
    );

    // 3. Soft-wrapped word across row 2 and row 3 selects full unwrapped logical token.
    assert!(term.select_word_viewport((3, 2)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some(wrapped_word.as_str())
    );
    assert!(term.select_word_viewport((2, 3)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some(wrapped_word.as_str())
    );

    // 4. Unwritten empty cell returns Ok(false) and clears any previous visible selection.
    assert!(!term.select_word_viewport((35, 1)).unwrap());
    assert!(!term.has_selection());

    // 5. Word-granular drag forward & backward on row 4 ("    indented alpha beta gamma").
    //    indented(4..11) alpha(13..17) beta(19..22) gamma(24..28)
    assert!(term.select_word_viewport((15, 4)).unwrap()); // "alpha"
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("alpha")
    );
    assert!(
        term.update_selection_drag_viewport_with_granularity((26, 4), false, SelectionGranularity::Word)
            .unwrap()
    );
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("alpha beta gamma")
    );
    assert!(
        term.update_selection_drag_viewport_with_granularity((6, 4), false, SelectionGranularity::Word)
            .unwrap()
    );
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("indented alpha")
    );

    // 6. Line selection spans soft-wrapped rows, keeps leading indentation, skips unwritten blank row.
    assert!(term.select_line_viewport((2, 3)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some(wrapped_word.as_str())
    );
    assert!(term.select_line_viewport((14, 4)).unwrap());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("    indented alpha beta gamma")
    );
    assert!(!term.select_line_viewport((0, 5)).unwrap());
    assert!(!term.has_selection());

    // 7. Line-granular drag across a blank line smoothly spans rows 4..=6.
    assert!(term.select_line_viewport((14, 4)).unwrap());
    assert!(
        term.update_selection_drag_viewport_with_granularity((0, 5), false, SelectionGranularity::Line)
            .unwrap()
    );
    assert!(
        term.update_selection_drag_viewport_with_granularity((3, 6), false, SelectionGranularity::Line)
            .unwrap()
    );
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("    indented alpha beta gamma\n\nlast_row_token")
    );
}

#[test]
fn test_overscan_scrollbar_and_cursor_abi_constants() {
    assert_eq!(
        std::mem::size_of::<ghostty_vt_sys::GhosttyRenderStateOverscan>(),
        4
    );
    assert_eq!(
        std::mem::size_of::<ghostty_vt_sys::GhosttyTerminalScrollbar>(),
        24
    );
    assert_eq!(
        ghostty_vt_sys::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE,
        23
    );
    assert_eq!(
        ghostty_vt_sys::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK,
        24
    );
    assert_eq!(ghostty_vt_sys::GHOSTTY_TERMINAL_DATA_SCROLLBAR, 9);
    assert_eq!(ghostty_vt_sys::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE, 32);
    assert_eq!(ghostty_vt_sys::GHOSTTY_RENDER_STATE_OPT_OVERSCAN, 2);
    assert_eq!(ghostty_vt_sys::GHOSTTY_RENDER_STATE_DATA_OVERSCAN, 20);
    assert_eq!(ghostty_vt_sys::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y, 6);

    let empty = TerminalScrollbar::default();
    assert!(empty.at_top());
    assert!(empty.at_bottom());

    let mid = TerminalScrollbar {
        total: 100,
        offset: 40,
        len: 25,
    };
    assert!(!mid.at_top());
    assert!(!mid.at_bottom());

    let top = TerminalScrollbar {
        total: 100,
        offset: 0,
        len: 25,
    };
    assert!(top.at_top());
    assert!(!top.at_bottom());

    let bottom = TerminalScrollbar {
        total: 100,
        offset: 75,
        len: 25,
    };
    assert!(!bottom.at_top());
    assert!(bottom.at_bottom());
}

#[test]
fn default_cursor_style_and_blink_respect_decscusr_override() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 24,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");
    let mut rs = RenderState::new().expect("render state");

    term.set_default_cursor_style(CursorStyle::Bar)
        .expect("set default cursor style to Bar");
    term.set_default_cursor_blink(true)
        .expect("set default cursor blink to true");

    let frame = rs.update(&term).expect("initial update");
    assert_eq!(frame.cursor.style, CursorStyle::Bar);
    assert!(frame.cursor.blinking);

    // Explicit DECSCUSR steady block overrides configured default.
    term.vt_write(b"\x1b[2 q");
    let frame = rs.update(&term).expect("after DECSCUSR 2");
    assert_eq!(frame.cursor.style, CursorStyle::Block);
    assert!(!frame.cursor.blinking);

    // Changing default style does not clobber explicit DECSCUSR override.
    term.set_default_cursor_style(CursorStyle::BlockHollow)
        .expect("set default cursor style to BlockHollow");
    let frame = rs.update(&term).expect("after changing default style");
    assert_eq!(frame.cursor.style, CursorStyle::Block);
    assert!(!frame.cursor.blinking);

    // DECSCUSR reset (CSI 0 q) restores the configured default style and blink.
    term.vt_write(b"\x1b[0 q");
    let frame = rs.update(&term).expect("after DECSCUSR 0");
    assert_eq!(frame.cursor.style, CursorStyle::BlockHollow);
    assert!(frame.cursor.blinking);

    // Updating default blink while on default state takes effect immediately.
    term.set_default_cursor_blink(false)
        .expect("set default cursor blink to false");
    let frame = rs.update(&term).expect("after disabling default blink");
    assert_eq!(frame.cursor.style, CursorStyle::BlockHollow);
    assert!(!frame.cursor.blinking);
}

#[test]
fn render_state_overscan_splits_above_below_without_shifting_rows_data() {
    fn row_text(row: &RenderRow) -> String {
        row.cells
            .iter()
            .flat_map(|c| c.grapheme.iter().copied())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 5,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    for i in 0..20 {
        if i + 1 < 20 {
            term.vt_write(format!("ROW-{i:02}\r\n").as_bytes());
        } else {
            term.vt_write(format!("ROW-{i:02}").as_bytes());
        }
    }

    let mut rs = RenderState::new().expect("render state");
    rs.set_overscan(1, 1).expect("enable overscan (1, 1)");

    // 1. At bottom of scrollback: overscan_above is present, overscan_below is None.
    let frame = rs.update(&term).expect("update at bottom");
    assert_eq!(frame.rows_data.len(), 5);
    for (idx, row) in frame.rows_data.iter().enumerate() {
        assert_eq!(row.y, idx as u16);
    }
    assert_eq!(row_text(&frame.rows_data[0]), "ROW-15");
    assert_eq!(row_text(&frame.rows_data[4]), "ROW-19");
    assert_eq!(
        frame.overscan_above.as_ref().map(row_text).as_deref(),
        Some("ROW-14")
    );
    assert!(frame.overscan_below.is_none());

    let sb_bottom = term.scrollbar();
    assert_eq!(sb_bottom.total, 20);
    assert_eq!(sb_bottom.len, 5);
    assert_eq!(sb_bottom.offset, 15);
    assert!(sb_bottom.at_bottom());
    assert!(!sb_bottom.at_top());
    assert!(term.is_viewport_active());

    // 2. Scrolled into the middle: both overscan_above and overscan_below are populated.
    term.scroll_viewport_delta(-5).expect("scroll up 5");
    let frame = rs.update(&term).expect("update in middle");
    assert_eq!(frame.rows_data.len(), 5);
    for (idx, row) in frame.rows_data.iter().enumerate() {
        assert_eq!(row.y, idx as u16);
    }
    assert_eq!(row_text(&frame.rows_data[0]), "ROW-10");
    assert_eq!(row_text(&frame.rows_data[4]), "ROW-14");
    assert_eq!(
        frame.overscan_above.as_ref().map(row_text).as_deref(),
        Some("ROW-09")
    );
    assert_eq!(
        frame.overscan_below.as_ref().map(row_text).as_deref(),
        Some("ROW-15")
    );

    let sb_mid = term.scrollbar();
    assert_eq!(sb_mid.offset, 10);
    assert!(!sb_mid.at_top());
    assert!(!sb_mid.at_bottom());
    assert!(!term.is_viewport_active());

    // 3. Scrolled to the very top: overscan_above is None, overscan_below is present.
    term.scroll_viewport_delta(-100).expect("scroll to top");
    let frame = rs.update(&term).expect("update at top");
    assert_eq!(frame.rows_data.len(), 5);
    for (idx, row) in frame.rows_data.iter().enumerate() {
        assert_eq!(row.y, idx as u16);
    }
    assert_eq!(row_text(&frame.rows_data[0]), "ROW-00");
    assert_eq!(row_text(&frame.rows_data[4]), "ROW-04");
    assert!(frame.overscan_above.is_none());
    assert_eq!(
        frame.overscan_below.as_ref().map(row_text).as_deref(),
        Some("ROW-05")
    );

    let sb_top = term.scrollbar();
    assert_eq!(sb_top.offset, 0);
    assert!(sb_top.at_top());
    assert!(!sb_top.at_bottom());
    assert!(!term.is_viewport_active());

    // 4. Disabling overscan restores None for both sides even in the middle.
    rs.set_overscan(0, 0).expect("disable overscan");
    term.scroll_viewport_delta(5).expect("scroll down 5");
    let frame = rs.update(&term).expect("update with overscan disabled");
    assert_eq!(frame.rows_data.len(), 5);
    for (idx, row) in frame.rows_data.iter().enumerate() {
        assert_eq!(row.y, idx as u16);
    }
    assert_eq!(row_text(&frame.rows_data[0]), "ROW-05");
    assert!(frame.overscan_above.is_none());
    assert!(frame.overscan_below.is_none());

    // 5. Scrolling back to bottom re-activates viewport.
    term.scroll_viewport_bottom().expect("scroll to bottom");
    assert!(term.scrollbar().at_bottom());
    assert!(term.is_viewport_active());
}

#[test]
fn test_cjk_wide_selection_never_half_selects_ltr_rtl_and_shift_click() {
    fn assert_row_wide_selection_atomic(row: &RenderRow) {
        let mut i = 0;
        while i + 1 < row.cells.len() {
            if row.cells[i].cell_span == 2 && row.cells[i + 1].cell_span == 0 {
                assert_eq!(
                    row.cells[i].flags.selected,
                    row.cells[i + 1].flags.selected,
                    "wide glyph head (col {i}) and spacer_tail (col {}) must share selected state",
                    i + 1
                );
                i += 2;
            } else {
                i += 1;
            }
        }
    }

    fn selected_text_from_row(row: &RenderRow) -> String {
        row.cells
            .iter()
            .filter(|c| c.flags.selected && c.cell_span != 0)
            .flat_map(|c| c.grapheme.iter().copied())
            .collect()
    }

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 4,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");
    let mut rs = RenderState::new().expect("render state");

    // Layout on row 0: col 0='A', cols 1..=2='中', cols 3..=4='文', col 5='B'.
    term.vt_write("A中文B".as_bytes());

    let assert_state = |term: &Terminal, rs: &mut RenderState, expected_sel: [bool; 6], expected_text: &str| {
        let frame = rs.update(term).expect("render state update");
        for row in &frame.rows_data {
            assert_row_wide_selection_atomic(row);
        }
        if let Some(above) = frame.overscan_above.as_ref() {
            assert_row_wide_selection_atomic(above);
        }
        if let Some(below) = frame.overscan_below.as_ref() {
            assert_row_wide_selection_atomic(below);
        }
        let got_flags: Vec<bool> = frame.rows_data[0].cells[..6]
            .iter()
            .map(|c| c.flags.selected)
            .collect();
        assert_eq!(got_flags, expected_sel);
        assert_eq!(selected_text_from_row(&frame.rows_data[0]), expected_text);
        assert_eq!(
            term.extract_active_selection_text().unwrap().as_deref(),
            Some(expected_text)
        );
    };

    // 1. LTR drag landing on left half of '中' (col 1) snaps to cover [0..=2] ("A中").
    term.begin_selection_viewport((0, 0)).unwrap();
    assert!(term.update_selection_drag_viewport((1, 0), false).unwrap());
    assert_state(&term, &mut rs, [true, true, true, false, false, false], "A中");

    // Continuing LTR drag to left half of '文' (col 3) snaps to [0..=4] ("A中文").
    assert!(term.update_selection_drag_viewport((3, 0), false).unwrap());
    assert_state(&term, &mut rs, [true, true, true, true, true, false], "A中文");

    // 2. RTL drag starting on left half of '文' (col 3) back to right half of '中' (col 2)
    //    snaps both endpoints cleanly to [1..=4] ("中文").
    term.begin_selection_viewport((3, 0)).unwrap();
    assert!(term.update_selection_drag_viewport((2, 0), false).unwrap());
    assert_state(&term, &mut rs, [false, true, true, true, true, false], "中文");

    // Continuing RTL drag to 'A' (col 0) snaps to [0..=4] ("A中文").
    assert!(term.update_selection_drag_viewport((0, 0), false).unwrap());
    assert_state(&term, &mut rs, [true, true, true, true, true, false], "A中文");

    // 3. Shift+Click from anchor 'A' (col 0) landing on left half of '中' (col 1) -> "A中".
    term.begin_selection_viewport((0, 0)).unwrap();
    assert!(term.extend_selection_viewport((1, 0), false).unwrap());
    assert_state(&term, &mut rs, [true, true, true, false, false, false], "A中");

    // Shift+Click extending active selection to left half of '文' (col 3) -> "A中文".
    assert!(term.extend_selection_viewport((3, 0), false).unwrap());
    assert_state(&term, &mut rs, [true, true, true, true, true, false], "A中文");

    // 4. Direct viewport range APIs also snap wide endpoints.
    term.set_selection_viewport((0, 0), (1, 0), false).unwrap();
    assert_state(&term, &mut rs, [true, true, true, false, false, false], "A中");

    term.select_viewport_range_with_anchor((2, 0), (3, 0), (2, 0), false)
        .unwrap();
    assert_state(&term, &mut rs, [false, true, true, true, true, false], "中文");

    // 5. Overscan rows also normalize wide selection pairs when scrolled.
    let mut scroll_term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 3,
            scrollback_max_bytes: 64 * 1024,
            ..Default::default()
        },
        None,
    )
    .expect("scroll terminal");
    for i in 0..8 {
        if i > 0 {
            scroll_term.vt_write(b"\r\n");
        }
        scroll_term.vt_write(format!("R{i}中文X").as_bytes());
    }
    // Select from row 0 col 0 across row 1 left half of '中' (col 2), then scroll so selected rows appear in overscan.
    scroll_term.set_selection_viewport((0, 0), (2, 1), false).unwrap();
    scroll_term.scroll_viewport_delta(-1).unwrap();
    let mut overscan_rs = RenderState::new().expect("overscan render state");
    overscan_rs.set_overscan(1, 1).unwrap();
    let frame = overscan_rs.update(&scroll_term).unwrap();
    for row in &frame.rows_data {
        assert_row_wide_selection_atomic(row);
    }
    let above = frame.overscan_above.as_ref().expect("overscan_above present");
    assert_row_wide_selection_atomic(above);
    let below = frame.overscan_below.as_ref().expect("overscan_below present");
    assert_row_wide_selection_atomic(below);
}

#[test]
fn test_cjk_wide_single_char_click_and_micro_drag_stays_atomic() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 4,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");
    let mut rs = RenderState::new().expect("render state");

    // Row 0: col 0='A', cols 1..=2='中', cols 3..=4='文', col 5='B'.
    // Row 1: col 0=' ', cols 1..=2='中', col 3=' '.
    term.vt_write("A中文B\r\n 中 ".as_bytes());

    // Clicking left half of '中' (col 1) and micro-dragging to right half (col 2) must not
    // produce a half-char or premature selection.
    term.begin_selection_viewport((1, 0)).unwrap();
    assert!(!term.update_selection_drag_viewport((2, 0), false).unwrap());
    assert!(!term.has_selection());

    // Symmetrically, clicking right half (col 2) and micro-dragging to left half (col 1) stays clear.
    term.begin_selection_viewport((2, 0)).unwrap();
    assert!(!term.update_selection_drag_viewport((1, 0), false).unwrap());
    assert!(!term.has_selection());

    // Dragging across the character boundary onto '文' (col 3) selects full "中文".
    assert!(term.update_selection_drag_viewport((3, 0), false).unwrap());
    assert!(term.has_selection());
    assert!(!term.active_selection_is_single_cell());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("中文")
    );

    // Dragging back onto the anchor wide char '中' keeps both halves selected atomically
    // and reports active_selection_is_single_cell() == true (matching single narrow-char behavior).
    assert!(term.update_selection_drag_viewport((2, 0), false).unwrap());
    assert!(term.active_selection_is_single_cell());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("中")
    );
    let frame = rs.update(&term).unwrap();
    assert!(frame.rows_data[0].cells[1].flags.selected);
    assert!(frame.rows_data[0].cells[2].flags.selected);
    assert!(!frame.rows_data[0].cells[0].flags.selected);
    assert!(!frame.rows_data[0].cells[3].flags.selected);

    // Double-clicking a standalone single CJK word selects both halves atomically.
    assert!(term.select_word_viewport((1, 1)).unwrap());
    assert!(term.active_selection_is_single_cell());
    assert_eq!(
        term.extract_active_selection_text().unwrap().as_deref(),
        Some("中")
    );
    let frame = rs.update(&term).unwrap();
    assert!(frame.rows_data[1].cells[1].flags.selected);
    assert!(frame.rows_data[1].cells[2].flags.selected);
}

#[test]
fn test_terminal_pwd_reads_osc7_cwd() {
    let mut term = Terminal::new(
        TerminalConfig {
            enable_write_pty: true,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    assert_eq!(term.pwd(), None);

    term.vt_write(b"\x1b]7;file:///tmp/dorat-test\x07");
    assert_eq!(term.pwd().as_deref(), Some("file:///tmp/dorat-test"));

    term.vt_write(b"\x1b]7;file://localhost/Users/dev/my_project\x1b\\");
    assert_eq!(
        term.pwd().as_deref(),
        Some("file://localhost/Users/dev/my_project")
    );

    // Empty OSC 7 clears pwd back to None.
    term.vt_write(b"\x1b]7;\x07");
    assert_eq!(term.pwd(), None);

    // Silent replica terminals (enable_write_pty: false) also record OSC 7 pwd.
    let mut replica = Terminal::new(
        TerminalConfig {
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create silent replica");
    assert_eq!(replica.pwd(), None);
    replica.vt_write(b"\x1b]7;file:///var/tmp/replica\x07");
    assert_eq!(replica.pwd().as_deref(), Some("file:///var/tmp/replica"));
}

#[test]
fn test_scroll_viewport_top_and_row() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 4,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    for i in 0..20 {
        term.vt_write(format!("line-{i:02}\r\n").as_bytes());
    }
    assert!(term.scrollback_rows() >= 16);
    assert!(term.is_viewport_active());

    term.scroll_viewport_top().expect("scroll to top");
    assert_eq!(term.scrollbar().offset, 0);

    term.scroll_viewport_row(5).expect("scroll to row 5");
    assert_eq!(term.scrollbar().offset, 5);

    term.scroll_viewport_bottom().expect("scroll to bottom");
    assert!(term.is_viewport_active());
}

// Upstream libghostty-vt (`src/input/key_encode.zig`) compiles `macos_option_as_alt`
// gating only under `comptime builtin.target.os.tag == .macos`.
#[cfg(target_os = "macos")]
#[test]
fn test_macos_option_as_alt_encoding_and_sync_persistence() {
    use dorat_vt::{KeyAction, KeyEncoder, KeyInput, Mods, OptionAsAlt};

    let term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    let mut enc = KeyEncoder::new().expect("create key encoder");
    enc.set_macos_option_as_alt(OptionAsAlt::Left);
    // Must survive sync_from_terminal (which resets libghostty-vt option to false!).
    enc.sync_from_terminal(&term);

    let left_opt_d = KeyInput {
        action: KeyAction::Press,
        key: 23, // GHOSTTY_KEY_D
        mods: Mods(Mods::ALT),
        consumed_mods: Mods(0),
        composing: false,
        utf8: "d".to_string(),
        unshifted_codepoint: 'd' as u32,
    };
    assert_eq!(enc.encode(&left_opt_d), b"\x1bd");

    let right_opt_d = KeyInput {
        mods: Mods(Mods::ALT | Mods::ALT_SIDE),
        utf8: "∂".to_string(),
        ..left_opt_d.clone()
    };
    assert_eq!(enc.encode(&right_opt_d), "∂".as_bytes());

    enc.set_macos_option_as_alt(OptionAsAlt::Right);
    enc.sync_from_terminal(&term);
    let right_opt_meta = KeyInput {
        mods: Mods(Mods::ALT | Mods::ALT_SIDE),
        ..left_opt_d.clone()
    };
    assert_eq!(enc.encode(&right_opt_meta), b"\x1bd");
    assert_eq!(
        enc.encode(&KeyInput {
            utf8: "∂".to_string(),
            ..left_opt_d.clone()
        }),
        "∂".as_bytes()
    );

    enc.set_macos_option_as_alt(OptionAsAlt::True);
    enc.sync_from_terminal(&term);
    assert_eq!(enc.encode(&left_opt_d), b"\x1bd");
    assert_eq!(enc.encode(&right_opt_meta), b"\x1bd");

    enc.set_macos_option_as_alt(OptionAsAlt::False);
    enc.sync_from_terminal(&term);
    assert_eq!(
        enc.encode(&KeyInput {
            utf8: "∂".to_string(),
            ..left_opt_d
        }),
        "∂".as_bytes()
    );
}

#[test]
fn test_select_all_primary_and_alternate_screen() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 3,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    term.vt_write(b"hist1\r\nhist2\r\nact1\r\nact2");
    assert!(term.select_all().expect("select all primary"));
    let primary_text = term
        .extract_active_selection_text()
        .expect("selection text")
        .expect("some selection");
    assert!(primary_text.contains("hist1"));
    assert!(primary_text.contains("act2"));

    // Alternate screen has no scrollback, so select_all covers visible alt screen only.
    term.vt_write(b"\x1b[?1049hALT-ONLY");
    assert!(term.is_alt_screen());
    assert!(term.select_all().expect("select all alt"));
    let alt_text = term
        .extract_active_selection_text()
        .expect("alt selection text")
        .expect("some alt selection");
    assert_eq!(alt_text.trim(), "ALT-ONLY");
    assert!(!alt_text.contains("hist1"));
}

#[test]
fn test_screen_coord_selection_across_blank_lines_wide_chars_and_word_nav() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 5,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    // Row 0: "alpha  beta"
    // Row 1: "" (blank row — screen-coord selection must NOT skip it)
    // Row 2: "你好 world" (wide CJK chars)
    term.vt_write(b"alpha  beta\r\n\r\n\xe4\xbd\xa0\xe5\xa5\xbd world");

    // Cross blank line using screen coords.
    term.set_selection_screen((0, 0), (5, 2))
        .expect("set selection across blank row");
    let text = term
        .extract_active_selection_text()
        .expect("text")
        .expect("some text");
    assert!(text.contains("alpha  beta"));
    assert!(text.contains("\n\n"));
    assert!(text.contains("你好"));

    // Word navigation (w / b / e) matching double-click word boundaries.
    assert_eq!(term.move_word_next_start((0, 0)), (7, 0)); // beta
    assert_eq!(term.move_word_end((0, 0)), (4, 0)); // end of alpha
    assert_eq!(term.move_word_prev_start((7, 0)), (0, 0)); // alpha
    assert_eq!(term.move_word_next_start((10, 0)), (0, 2)); // crosses blank row to 你好
}

#[test]
fn test_logical_lines_unwrap_soft_wraps_and_map_columns() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 10,
            rows: 5,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    // 15 chars soft-wraps across row 0 (10 cols) and row 1 (5 cols), then hard newline, then row 2.
    term.vt_write(b"abcdefghijklmno\r\nhardline");
    let lines = term.logical_lines();
    assert!(lines.len() >= 2);
    assert_eq!(lines[0].start_row, 0);
    assert_eq!(lines[0].end_row, 1);
    assert_eq!(lines[0].text, "abcdefghijklmno");
    assert_eq!(lines[1].start_row, 2);
    assert_eq!(lines[1].end_row, 2);
    assert_eq!(lines[1].text, "hardline");

    // Match "ijklm" spans row 0 col 8..=9 and row 1 col 0..=2.
    let start_byte = lines[0].text.find("ijklm").unwrap();
    let end_byte = start_byte + "ijklm".len();
    assert_eq!(
        term.map_logical_line_ranges(
            lines[0].start_row,
            lines[0].end_row,
            &[(0, 3), (start_byte, end_byte)],
        ),
        vec![Some(((0, 0), (2, 0))), Some(((8, 0), (2, 1)))]
    );

    // Wide-char step_screen_right skips spacer tail cell.
    let mut wide_term = Terminal::new(
        TerminalConfig {
            cols: 10,
            rows: 4,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    wide_term.vt_write("中a".as_bytes());
    assert_eq!(wide_term.step_screen_right((0, 0)), (2, 0));
    assert_eq!(wide_term.step_screen_right((2, 0)), (3, 0));

    // Generic AnchorId table: concurrent tracking, slot reuse, in-place update, scroll follow,
    // scrollback eviction, alt-screen isolation, and safe drop with live anchors.
    let a1 = term.track_screen_anchor((0, 2)).expect("track a1");
    let a2 = term.track_screen_anchor((3, 2)).expect("track a2");
    assert_ne!(a1, a2);
    assert_eq!(term.resolve_screen_anchor(a1), Some((0, 2)));
    assert_eq!(term.resolve_screen_anchor(a2), Some((3, 2)));
    term.untrack_anchor(a1);
    assert_eq!(term.resolve_screen_anchor(a1), None);
    let a3 = term.track_screen_anchor((1, 1)).expect("reuse slot for a3");
    assert_ne!(a3, a1, "reused slot must carry a fresh generation so stale a1 never aliases a3");
    assert_eq!(term.resolve_screen_anchor(a1), None, "stale a1 must stay invalid");
    assert!(!term.update_screen_anchor(a1, (0, 0)), "stale a1 must not mutate a3");
    assert!(term.update_screen_anchor(a3, (2, 1)));
    assert_eq!(term.resolve_screen_anchor(a3), Some((2, 1)));
    term.untrack_anchor(a1);
    assert_eq!(term.resolve_screen_anchor(a3), Some((2, 1)), "untracking stale a1 must not free a3");
    term.untrack_anchor(a2);
    assert!(!term.update_screen_anchor(a2, (0, 0)), "updating freed anchor returns false");

    // Primary vs alt-screen isolation.
    term.vt_write(b"\x1b[?1049h");
    assert_eq!(term.resolve_screen_anchor(a3), None, "primary anchor hidden on alt screen");
    let alt_a = term.track_screen_anchor((0, 0)).expect("track alt");
    assert_eq!(term.resolve_screen_anchor(alt_a), Some((0, 0)));
    term.vt_write(b"\x1b[?1049l");
    assert_eq!(term.resolve_screen_anchor(alt_a), None, "alt anchor hidden on primary screen");
    assert_eq!(term.resolve_screen_anchor(a3), Some((2, 1)));

    // Scrollback eviction returns None and drop with live anchors is safe.
    let mut evict_term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 4,
            scrollback_max_bytes: 512,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    evict_term.vt_write(b"ROW0\r\nROW1\r\nROW2\r\nROW3");
    let pinned_top = evict_term.track_screen_anchor((0, 0)).expect("pin top");
    let pinned_surv = evict_term.track_screen_anchor((0, 2)).expect("pin mid");
    evict_term.vt_write(b"\r\nROW4\r\nROW5");
    assert_eq!(evict_term.resolve_screen_anchor(pinned_top), Some((0, 0)));
    assert_eq!(evict_term.resolve_screen_anchor(pinned_surv), Some((0, 2)));
    let mut evicted = false;
    for i in 6..6000 {
        evict_term.vt_write(format!("\r\nEVICT_LINE_{i:04}_PADDING").as_bytes());
        if evict_term.resolve_screen_anchor(pinned_top).is_none() {
            evicted = true;
            break;
        }
    }
    assert!(evicted, "expected pinned_top to be evicted once scrollback exceeds page/limit");
    let _live_at_drop = evict_term.track_screen_anchor((0, 0));
    drop(evict_term);
}

#[test]
fn test_logical_lines_preserve_markdown_and_box_table_pipes() {
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 32,
            rows: 6,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .expect("create terminal");

    term.vt_write("| col1 | col2 |\r\n│ a │ b │\r\n".as_bytes());
    let lines = term.logical_lines();
    assert_eq!(lines[0].text, "| col1 | col2 |");
    assert_eq!(lines[1].text, "│ a │ b │");

    let md_start = lines[0].text.find("| col2 |").unwrap();
    let box_start = lines[1].text.find("│ b │").unwrap();
    assert_eq!(
        term.map_logical_line_ranges(
            lines[0].start_row,
            lines[0].end_row,
            &[(md_start, md_start + "| col2 |".len())],
        ),
        vec![Some(((7, 0), (14, 0)))]
    );
    assert_eq!(
        term.map_logical_line_ranges(
            lines[1].start_row,
            lines[1].end_row,
            &[(box_start, box_start + "│ b │".len())],
        ),
        vec![Some(((4, 1), (8, 1)))]
    );
}
