use std::sync::{Arc, Mutex};

use dorat_vt::{
    KeyAction, KeyEncoder, KeyInput, Mods, RenderDirty, RenderState, Rgb, SnapshotError,
    SnapshotRestore, Terminal, TerminalConfig, TerminalEvent, ThemeColors, default_palette_256,
    vt_build_id,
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
