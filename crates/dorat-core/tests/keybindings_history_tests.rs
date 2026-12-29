use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, DEFAULT_HISTORY_SCREEN_MAX_LINES,
    DEFAULT_HISTORY_SHELL_MAX_ENTRIES, DEFAULT_SEARCH_URL_TEMPLATE, MAX_HISTORY_SCREEN_MAX_LINES,
    MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_SCROLLBACK_MAX_BYTES, UrlClickMode,
    effective_scrollback_max_bytes, is_valid_search_url_template, load_config_lenient,
    parse_config_lenient, update_config_in_place_batch,
};
use dorat_core::history_format::{
    CheckpointHeader, DCKP_HEADER_LEN, DWAL_HEADER_LEN, MAX_WAL_FRAME_BYTES, WalFrame,
    WalFrameKind, WindowGeometry, compact_shell_history, decode_checkpoint,
    decode_pty_output_wal_payload, decode_resize_wal_payload, encode_checkpoint,
    encode_pty_output_wal_frame, encode_resize_wal_frame, encode_wal_frame, generate_tab_uuid_v4,
    is_safe_tab_id, load_window_geometry, read_wal_frames_and_repair, save_window_geometry,
};
use dorat_core::icons::{UI_ICON_COUNT, UI_ICONS, UiIconId, resolve_ui_icon, ui_icon_index};
use dorat_core::keybindings::{KeyActionId, KeyBinding, KeyCode, KeyMods, KeybindingsConfig};
use dorat_core::ring::{RingOverflow, SeqEventRing, SeqPayload};
use dorat_core::workspace::{CloseTabOutcome, StoreError, WorkspaceStore};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dorat-v2-core-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_full_config_materialization_preserves_comments_unbound_keybindings_and_scrollback_budget() {
    let tmp = TempDir::new("config-v2");

    // 1. effective_scrollback_max_bytes enforces 1024 B/line floor and MAX_SCROLLBACK_MAX_BYTES cap.
    let mut cfg = Config::default();
    assert!(cfg.history.enabled);
    assert_eq!(cfg.history.screen_max_lines, DEFAULT_HISTORY_SCREEN_MAX_LINES);
    assert_eq!(cfg.history.shell_max_entries, DEFAULT_HISTORY_SHELL_MAX_ENTRIES);
    assert_eq!(cfg.content.search_url_template, DEFAULT_SEARCH_URL_TEMPLATE);
    assert_eq!(cfg.content.url_click_mode, UrlClickMode::Smart);
    assert_eq!(effective_scrollback_max_bytes(&cfg), 8 * 1024 * 1024);

    cfg.scrollback_max_bytes = 512 * 1024;
    cfg.history.screen_max_lines = 5_000;
    assert_eq!(effective_scrollback_max_bytes(&cfg), 5_000 * 1024);

    cfg.history.screen_max_lines = 20_000;
    assert_eq!(effective_scrollback_max_bytes(&cfg), 20_000 * 1024);

    cfg.scrollback_max_bytes = usize::MAX;
    assert_eq!(effective_scrollback_max_bytes(&cfg), MAX_SCROLLBACK_MAX_BYTES);

    // 2. Full materialization on missing file writes all root keys and all 4 tables cleanly.
    let fresh_path = tmp.path().join("fresh/config.toml");
    let defaults = Config::default();
    update_config_in_place_batch(&fresh_path, &defaults, &[]).expect("materialize fresh config");

    let fresh_text = fs::read_to_string(&fresh_path).expect("read fresh config");
    for expected in [
        "theme =",
        "font_family =",
        "font_size =",
        "ui_font_family =",
        "ui_font_size =",
        "opacity =",
        "scrollback_max_bytes =",
        "shell =",
        "[history]",
        "screen_max_lines = 5000",
        "shell_max_entries = 2000",
        "[content]",
        "search_url_template =",
        "url_click_mode = \"smart\"",
        "[remote]",
        "[keybindings]",
        "minimize_window =",
        "select_tab_1 =",
        "select_tab_9 =",
    ] {
        assert!(
            fresh_text.contains(expected),
            "materialized config missing '{expected}':\n{fresh_text}"
        );
    }
    let (reloaded_fresh, warns) = load_config_lenient(&fresh_path);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(reloaded_fresh, defaults);

    // 3. Existing partial config with comments + explicit "" unbound keybinding stays intact!
    let custom_path = tmp.path().join("custom.toml");
    let initial = "\
# Top user comment
theme = \"Nord\" # favorite dark theme

[keybindings]
# User explicitly unbound quit_gui and minimize_window
quit_gui = \"\"
minimize_window = \"\"
";
    fs::write(&custom_path, initial).expect("write initial custom config");

    update_config_in_place_batch(
        &custom_path,
        &Config::default(),
        &[
            ConfigPatch::ScrollbackMaxBytes(16 * 1024 * 1024),
            ConfigPatch::Shell(Some("/bin/zsh".to_string())),
            ConfigPatch::HistoryEnabled(false),
            ConfigPatch::HistoryScreenMaxLines(12_000),
            ConfigPatch::HistoryShellMaxEntries(4_000),
            ConfigPatch::SearchUrlTemplate("https://duckduckgo.com/?q={query}".to_string()),
            ConfigPatch::UrlClickMode(UrlClickMode::Modifier),
            ConfigPatch::RemoteEnabled(true),
            ConfigPatch::RemotePassword("super-secret-passphrase-2026".to_string()),
            ConfigPatch::RemotePort(31999),
            ConfigPatch::Keybinding(
                KeyActionId::NewTab,
                Some(KeyBinding::new(
                    KeyMods::new(true, true, false, false),
                    KeyCode::Char('t'),
                )),
            ),
            ConfigPatch::Keybinding(KeyActionId::CloseTab, None),
        ],
    )
    .expect("batch update custom config");

    let updated_text = fs::read_to_string(&custom_path).expect("read updated custom config");
    assert!(updated_text.contains("# Top user comment"));
    assert!(updated_text.contains("# favorite dark theme"));
    assert!(updated_text.contains("# User explicitly unbound quit_gui and minimize_window"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&custom_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "non-empty remote.password must enforce 0o600");
    }

    let (reloaded, reload_warns) = load_config_lenient(&custom_path);
    assert!(
        reload_warns.is_empty(),
        "unexpected warnings after batch update: {reload_warns:?}"
    );
    assert_eq!(reloaded.theme, "Nord");
    assert_eq!(reloaded.scrollback_max_bytes, 16 * 1024 * 1024);
    assert_eq!(reloaded.shell.as_deref(), Some("/bin/zsh"));
    assert!(!reloaded.history.enabled);
    assert_eq!(reloaded.history.screen_max_lines, 12_000);
    assert_eq!(reloaded.history.shell_max_entries, 4_000);
    assert_eq!(
        reloaded.content.search_url_template,
        "https://duckduckgo.com/?q={query}"
    );
    assert_eq!(reloaded.content.url_click_mode, UrlClickMode::Modifier);
    assert!(reloaded.remote.enabled);
    assert_eq!(reloaded.remote.password, "super-secret-passphrase-2026");
    assert_eq!(reloaded.remote.port, 31999);
    // Explicit "" unbound keybindings MUST stay None across reloads and subsequent batch writes!
    assert_eq!(reloaded.keybindings.get(KeyActionId::QuitGui), None);
    assert_eq!(reloaded.keybindings.get(KeyActionId::MinimizeWindow), None);
    assert_eq!(reloaded.keybindings.get(KeyActionId::CloseTab), None);
    assert_eq!(
        reloaded.keybindings.get(KeyActionId::NewTab),
        Some(KeyBinding::new(
            KeyMods::new(true, true, false, false),
            KeyCode::Char('t')
        ))
    );

    // Another unrelated patch MUST keep explicit "" unbound bindings untouched.
    update_config_in_place_batch(
        &custom_path,
        &Config::default(),
        &[ConfigPatch::Opacity(0.95), ConfigPatch::Shell(None)],
    )
    .expect("unrelated patch");
    let (reloaded2, warns2) = load_config_lenient(&custom_path);
    assert!(warns2.is_empty());
    assert_eq!(reloaded2.shell, None);
    assert_eq!(reloaded2.keybindings.get(KeyActionId::QuitGui), None);
    assert_eq!(reloaded2.keybindings.get(KeyActionId::CloseTab), None);

    // ResetAllKeybindings restores platform defaults.
    update_config_in_place_batch(
        &custom_path,
        &Config::default(),
        &[ConfigPatch::ResetAllKeybindings],
    )
    .expect("reset all keybindings");
    let (reloaded3, warns3) = load_config_lenient(&custom_path);
    assert!(warns3.is_empty());
    assert_eq!(reloaded3.keybindings, KeybindingsConfig::default());

    // Syntax error protection refuses write untouched.
    let broken = tmp.path().join("broken.toml");
    fs::write(&broken, "theme = \"unclosed\n[history\n").unwrap();
    assert!(matches!(
        update_config_in_place_batch(&broken, &Config::default(), &[ConfigPatch::Opacity(0.8)]),
        Err(ConfigWriteError::SyntaxError(_))
    ));

    // Lenient parsing warnings for invalid v2 fields.
    assert!(is_valid_search_url_template("https://google.com/search?q={query}"));
    assert!(!is_valid_search_url_template("file:///etc/passwd?q={query}"));
    assert!(!is_valid_search_url_template("https://google.com/search?q=no_placeholder"));

    let (invalid_cfg, invalid_warns) = parse_config_lenient(&format!(
        r#"
[history]
enabled = "nope"
screen_max_lines = {}
shell_max_entries = {}
extra_h = 1

[content]
search_url_template = "javascript:alert({{query}})"
url_click_mode = "invalid_mode"
extra_c = 2

[keybindings]
quit_gui = "InvalidMod+Z"
not_an_action = "Cmd+K"
new_tab = 42
"#,
        MAX_HISTORY_SCREEN_MAX_LINES + 1,
        MAX_HISTORY_SHELL_MAX_ENTRIES + 1,
    ));
    assert_eq!(invalid_cfg.history, Config::default().history);
    assert_eq!(invalid_cfg.content, Config::default().content);
    let warn_keys: HashSet<&str> = invalid_warns.iter().map(|w| w.key.as_str()).collect();
    for expected_key in [
        "history.enabled",
        "history.screen_max_lines",
        "history.shell_max_entries",
        "history.extra_h",
        "content.search_url_template",
        "content.url_click_mode",
        "content.extra_c",
        "keybindings.quit_gui",
        "keybindings.not_an_action",
        "keybindings.new_tab",
    ] {
        assert!(
            warn_keys.contains(expected_key),
            "expected warning for '{expected_key}', got {warn_keys:?}"
        );
    }
}

#[test]
fn test_keybindings_50_actions_platform_defaults_equivalents_conflicts_and_toml_serde() {
    use dorat_core::keybindings::KeyActionCategory;

    assert_eq!(KeyActionId::ALL.len(), 50);
    let keys: HashSet<&str> = KeyActionId::ALL.iter().map(|a| a.toml_key()).collect();
    assert_eq!(keys.len(), 50);
    assert!(!keys.contains("copy_plain_text"));
    assert!(!keys.contains("reset_terminal"));
    for action in KeyActionId::ALL {
        assert_eq!(KeyActionId::from_toml_key(action.toml_key()), Some(action));
    }

    // Category order and exact counts: 7 / 17 / 5 / 4 / 6 / 11
    let counts: Vec<usize> = KeyActionCategory::ALL
        .iter()
        .map(|cat| cat.actions().len())
        .collect();
    assert_eq!(counts, vec![7, 17, 5, 4, 6, 11]);
    let flattened: Vec<KeyActionId> = KeyActionCategory::ALL
        .iter()
        .flat_map(|cat| cat.actions().iter().copied())
        .collect();
    assert_eq!(flattened.as_slice(), &KeyActionId::ALL);

    assert_eq!(KeyActionId::SelectTab1.toml_key(), "select_tab_1");
    assert_eq!(KeyActionId::SelectTab9.toml_key(), "select_tab_9");
    assert_eq!(KeyActionId::MinimizeWindow.toml_key(), "minimize_window");
    assert_eq!(
        KeyActionId::SoftResetTerminal.toml_key(),
        "soft_reset_terminal"
    );
    assert_eq!(
        KeyActionId::HardResetTerminal.toml_key(),
        "hard_reset_terminal"
    );

    // macOS defaults: 50 bound, 0 unbound
    let mac = KeybindingsConfig::platform_defaults(true);
    assert_eq!(mac.iter().filter(|(_, b)| b.is_some()).count(), 50);
    assert_eq!(
        mac.get(KeyActionId::QuitGui),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char('q')))
    );
    assert_eq!(
        mac.get(KeyActionId::QuitStopServer),
        Some(KeyBinding::new(
            KeyMods::new(false, false, true, true),
            KeyCode::Char('q')
        ))
    );
    assert_eq!(
        mac.get(KeyActionId::CloseWindow),
        Some(KeyBinding::new(
            KeyMods::new(false, false, true, true),
            KeyCode::Char('w')
        ))
    );
    assert_eq!(
        mac.get(KeyActionId::NextWindow),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char('`')))
    );
    assert_eq!(
        mac.get(KeyActionId::MinimizeWindow),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char('m')))
    );
    assert_eq!(
        mac.get(KeyActionId::ToggleFullscreen),
        Some(KeyBinding::new(
            KeyMods::new(true, false, false, true),
            KeyCode::Char('f')
        ))
    );
    assert_eq!(
        mac.get(KeyActionId::OpenSettings),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char(',')))
    );
    assert_eq!(
        mac.get(KeyActionId::SelectTab1),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char('1')))
    );
    assert_eq!(
        mac.get(KeyActionId::SelectTab9),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::Char('9')))
    );
    assert_eq!(
        mac.get(KeyActionId::ScrollPageUp),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::PageUp))
    );
    assert_eq!(
        mac.get(KeyActionId::ScrollPageDown),
        Some(KeyBinding::new(KeyMods::SUPER, KeyCode::PageDown))
    );
    assert_eq!(
        mac.get(KeyActionId::SoftResetTerminal),
        Some(KeyBinding::new(
            KeyMods::new(false, true, false, true),
            KeyCode::Char('r')
        ))
    );
    assert_eq!(
        mac.get(KeyActionId::HardResetTerminal),
        Some(KeyBinding::new(
            KeyMods::new(true, true, false, true),
            KeyCode::Char('r')
        ))
    );

    // Windows defaults: 47 bound, 3 unbound (MinimizeWindow, FindNext, FindPrevious)
    let win = KeybindingsConfig::platform_defaults(false);
    assert_eq!(win.iter().filter(|(_, b)| b.is_some()).count(), 47);
    assert_eq!(
        win.get(KeyActionId::QuitGui),
        Some(KeyBinding::new(
            KeyMods::new(true, false, true, false),
            KeyCode::Char('q')
        ))
    );
    assert_eq!(
        win.get(KeyActionId::QuitStopServer),
        Some(KeyBinding::new(
            KeyMods::new(true, true, true, false),
            KeyCode::Char('q')
        ))
    );
    assert_eq!(
        win.get(KeyActionId::CloseWindow),
        Some(KeyBinding::new(KeyMods::ALT, KeyCode::F(4)))
    );
    assert_eq!(
        win.get(KeyActionId::ToggleFullscreen),
        Some(KeyBinding::new(KeyMods::ALT, KeyCode::Enter))
    );
    assert_eq!(win.get(KeyActionId::MinimizeWindow), None);
    assert_eq!(win.get(KeyActionId::FindNext), None);
    assert_eq!(win.get(KeyActionId::FindPrevious), None);
    assert_eq!(
        win.get(KeyActionId::Paste),
        Some(KeyBinding::new(KeyMods::CTRL, KeyCode::Char('v')))
    );
    assert_eq!(
        win.get(KeyActionId::SelectTab1),
        Some(KeyBinding::new(
            KeyMods::new(true, true, false, false),
            KeyCode::Char('1')
        ))
    );
    assert_eq!(
        win.get(KeyActionId::OpenSettings),
        Some(KeyBinding::new(KeyMods::CTRL, KeyCode::Char(',')))
    );
    assert_eq!(
        win.get(KeyActionId::ScrollPageUp),
        Some(KeyBinding::new(
            KeyMods::new(true, false, true, false),
            KeyCode::PageUp
        ))
    );
    assert_eq!(
        win.get(KeyActionId::ScrollPageDown),
        Some(KeyBinding::new(
            KeyMods::new(true, false, true, false),
            KeyCode::PageDown
        ))
    );
    assert_eq!(
        win.get(KeyActionId::SoftResetTerminal),
        Some(KeyBinding::new(
            KeyMods::new(true, true, false, false),
            KeyCode::Char('r')
        ))
    );
    assert_eq!(
        win.get(KeyActionId::HardResetTerminal),
        Some(KeyBinding::new(
            KeyMods::new(true, true, true, false),
            KeyCode::Char('r')
        ))
    );

    // Shell pass-through chords must remain absent on both platforms.
    let shell_passthrough = [
        KeyBinding::new(KeyMods::NONE, KeyCode::ArrowLeft),
        KeyBinding::new(KeyMods::NONE, KeyCode::ArrowRight),
        KeyBinding::new(KeyMods::NONE, KeyCode::Backspace),
        KeyBinding::new(KeyMods::NONE, KeyCode::Delete),
        KeyBinding::new(KeyMods::ALT, KeyCode::ArrowLeft),
        KeyBinding::new(KeyMods::ALT, KeyCode::ArrowRight),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('w')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('a')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('e')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('u')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('k')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('_')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('t')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::ArrowLeft),
        KeyBinding::new(KeyMods::CTRL, KeyCode::ArrowRight),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Backspace),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Delete),
        KeyBinding::new(KeyMods::NONE, KeyCode::Home),
        KeyBinding::new(KeyMods::NONE, KeyCode::End),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Home),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('z')),
        KeyBinding::new(KeyMods::NONE, KeyCode::ArrowUp),
        KeyBinding::new(KeyMods::NONE, KeyCode::ArrowDown),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('r')),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('s')),
        KeyBinding::new(KeyMods::NONE, KeyCode::Tab),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Space),
        KeyBinding::new(KeyMods::CTRL, KeyCode::Char('l')),
    ];
    for kb in shell_passthrough {
        assert_eq!(
            mac.match_binding(kb.mods, kb.key),
            None,
            "macOS must not bind shell pass-through {kb:?}"
        );
        assert_eq!(
            win.match_binding(kb.mods, kb.key),
            None,
            "Windows must not bind shell pass-through {kb:?}"
        );
    }

    // Parse & display formatting (including Cmd++, aliases, and "" unbound)
    assert_eq!(KeyBinding::parse("").unwrap(), None);
    assert_eq!(KeyBinding::parse("   ").unwrap(), None);

    let cmd_plus = KeyBinding::parse("Cmd++").unwrap().unwrap();
    assert_eq!(cmd_plus, KeyBinding::new(KeyMods::SUPER, KeyCode::Char('+')));
    assert_eq!(cmd_plus.to_config_string(), "Cmd++");
    assert_eq!(cmd_plus.format_display(true), "⌘+");

    let ctrl_shift_q = KeyBinding::parse("Ctrl+Shift+Q").unwrap().unwrap();
    assert_eq!(ctrl_shift_q.format_display(false), "Ctrl+Shift+Q");
    assert_eq!(ctrl_shift_q.format_display(true), "⌃⇧Q");

    let opt_f4 = KeyBinding::parse("Option+F4").unwrap().unwrap();
    assert_eq!(opt_f4, KeyBinding::new(KeyMods::ALT, KeyCode::F(4)));
    assert_eq!(opt_f4.to_config_string(), "Alt+F4");

    assert!(KeyBinding::parse("Cmd").is_err());
    assert!(KeyBinding::parse("Cmd+").is_err());
    assert!(KeyBinding::parse("++").is_err());
    assert!(KeyBinding::parse("BogusMod+A").is_err());
    assert!(KeyBinding::parse("Cmd+NoSuchKey").is_err());

    // Equivalents matching: Cmd+= matches Cmd+=, Cmd++, Cmd+Shift+=, Cmd+Shift++, Cmd+NumpadAdd
    assert_eq!(
        mac.match_binding(KeyMods::SUPER, KeyCode::Char('=')),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        mac.match_binding(KeyMods::SUPER, KeyCode::Char('+')),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        mac.match_binding(KeyMods::new(false, false, true, true), KeyCode::Char('=')),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        mac.match_binding(KeyMods::SUPER, KeyCode::NumpadAdd),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        mac.match_binding(KeyMods::SUPER, KeyCode::NumpadSubtract),
        Some(KeyActionId::FontSizeDecrease)
    );
    assert_eq!(
        mac.match_binding(KeyMods::SUPER, KeyCode::Numpad0),
        Some(KeyActionId::FontSizeReset)
    );

    // Windows numpad equivalents: Ctrl+NumpadAdd / Ctrl+NumpadSubtract / Ctrl+Numpad0
    assert_eq!(
        win.match_binding(KeyMods::CTRL, KeyCode::NumpadAdd),
        Some(KeyActionId::FontSizeIncrease)
    );
    assert_eq!(
        win.match_binding(KeyMods::CTRL, KeyCode::NumpadSubtract),
        Some(KeyActionId::FontSizeDecrease)
    );
    assert_eq!(
        win.match_binding(KeyMods::CTRL, KeyCode::Numpad0),
        Some(KeyActionId::FontSizeReset)
    );

    // Conflict detection (exact + canonical equivalent, ignores self)
    let cmd_t = KeyBinding::new(KeyMods::SUPER, KeyCode::Char('t'));
    assert_eq!(
        mac.find_conflict(KeyActionId::CloseTab, cmd_t),
        Some(KeyActionId::NewTab)
    );
    assert_eq!(mac.find_conflict(KeyActionId::NewTab, cmd_t), None);
    assert_eq!(
        mac.find_conflict(KeyActionId::NewTab, cmd_plus),
        Some(KeyActionId::FontSizeIncrease)
    );

    // TOML serde: omitted keys -> platform defaults; explicit "" -> None permanently unbound
    let partial_toml = r#"
quit_gui = ""
new_tab = "Alt+T"
"#;
    let parsed_kb: KeybindingsConfig = toml::from_str(partial_toml).expect("deserialize kb");
    assert_eq!(parsed_kb.get(KeyActionId::QuitGui), None);
    assert_eq!(
        parsed_kb.get(KeyActionId::NewTab),
        Some(KeyBinding::new(KeyMods::ALT, KeyCode::Char('t')))
    );
    assert_eq!(
        parsed_kb.get(KeyActionId::CloseTab),
        KeybindingsConfig::default().get(KeyActionId::CloseTab)
    );

    let serialized = toml::to_string(&parsed_kb).expect("serialize kb");
    assert!(serialized.contains("quit_gui = \"\""));
    assert!(serialized.contains("new_tab = \"Alt+T\""));
    let round_tripped: KeybindingsConfig = toml::from_str(&serialized).expect("re-deserialize kb");
    assert_eq!(round_tripped, parsed_kb);
}

#[test]
fn test_checkpoint_wal_zlib_crc_auto_repair_and_ring_seq_continuity() {
    assert_eq!(DCKP_HEADER_LEN, 30);
    assert_eq!(DWAL_HEADER_LEN, 24);
    assert_eq!(MAX_WAL_FRAME_BYTES, 4 * 1024 * 1024);

    // UUIDv4 generation and tab ID path safety
    let u1 = generate_tab_uuid_v4();
    let u2 = generate_tab_uuid_v4();
    assert_ne!(u1, u2);
    assert_eq!(u1.len(), 36);
    assert_eq!(&u1[14..15], "4");
    assert!(matches!(&u1[19..20], "8" | "9" | "a" | "b"));
    assert!(is_safe_tab_id(&u1));
    assert!(is_safe_tab_id("tab-0001-aabbccddeeff"));
    for unsafe_id in ["", ".", "..", "../etc", "a/b", "a\\b", "a b", "a\0b", "tab.1"] {
        assert!(!is_safe_tab_id(unsafe_id), "must reject '{unsafe_id}'");
    }

    // 1. Checkpoint encode/decode round-trip + CRC corruption detection
    let hdr = CheckpointHeader {
        cols: 120,
        rows: 40,
        max_lines: 5_000,
        last_seq: 987_654_321,
    };
    let replay = b"\x1b[32mhello dorat v2\x1b[0m\r\n".repeat(128);
    let encoded_ckpt = encode_checkpoint(&hdr, &replay).expect("encode checkpoint");
    assert_eq!(&encoded_ckpt[0..4], b"DCKP");
    assert_eq!(encoded_ckpt[4], 1);
    assert!(
        encoded_ckpt.len() < replay.len(),
        "zlib level-6 checkpoint should compress repetitive output"
    );

    let (decoded_hdr, decoded_replay) = decode_checkpoint(&encoded_ckpt).expect("decode ckpt");
    assert_eq!(decoded_hdr, hdr);
    assert_eq!(decoded_replay, replay);

    // Flipping a bit in header OR payload fails CRC32
    let mut bad_hdr = encoded_ckpt.clone();
    bad_hdr[14] ^= 0x01; // flip bit in last_seq
    assert!(decode_checkpoint(&bad_hdr).is_err());

    let mut bad_payload = encoded_ckpt.clone();
    let last = bad_payload.len() - 1;
    bad_payload[last] ^= 0x80;
    assert!(decode_checkpoint(&bad_payload).is_err());

    // Truncated header rejected
    assert!(decode_checkpoint(&encoded_ckpt[..DCKP_HEADER_LEN - 1]).is_err());

    // 2. WAL PtyOutputZlib & Resize frames + truncated/corrupt tail auto-repair
    let tmp = TempDir::new("wal");
    let wal_path = tmp.path().join("screen.wal");
    assert_eq!(
        read_wal_frames_and_repair(&wal_path).expect("missing wal"),
        (Vec::new(), false)
    );

    let raw_pty = b"line 1\r\nline 2\r\n\x1b[31merror\x1b[0m\r\n";
    let f1_bytes = encode_pty_output_wal_frame(10, raw_pty).expect("encode pty wal frame");
    assert_eq!(&f1_bytes[0..4], b"DWAL");
    assert!(f1_bytes.len() > DWAL_HEADER_LEN);

    let f2_bytes = encode_resize_wal_frame(11, 132, 43).expect("encode resize wal frame");
    assert_eq!(f2_bytes.len(), DWAL_HEADER_LEN + 4);

    let f3_bytes = encode_pty_output_wal_frame(12, b"tail frame").expect("encode f3");

    // Oversized WAL payload rejected cleanly
    assert!(
        encode_wal_frame(&WalFrame {
            seq: 99,
            kind: WalFrameKind::PtyOutputZlib,
            payload: vec![0u8; MAX_WAL_FRAME_BYTES + 1],
        })
        .is_err()
    );

    // Write 2 valid frames + truncated 3rd frame to disk
    let valid_prefix_len = f1_bytes.len() + f2_bytes.len();
    let mut disk = Vec::new();
    disk.extend_from_slice(&f1_bytes);
    disk.extend_from_slice(&f2_bytes);
    disk.extend_from_slice(&f3_bytes[..DWAL_HEADER_LEN + 2]); // truncated payload!
    fs::write(&wal_path, &disk).expect("write truncated wal");

    let (frames, repaired) = read_wal_frames_and_repair(&wal_path).expect("repair wal");
    assert!(repaired, "truncated trailing frame must trigger repair");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].seq, 10);
    assert_eq!(frames[0].kind, WalFrameKind::PtyOutputZlib);
    assert_eq!(
        decode_pty_output_wal_payload(&frames[0].payload).unwrap(),
        raw_pty
    );
    assert_eq!(frames[1].seq, 11);
    assert_eq!(frames[1].kind, WalFrameKind::Resize);
    assert_eq!(decode_resize_wal_payload(&frames[1].payload).unwrap(), (132, 43));

    // File must be truncated to exact last_good_offset; re-reading reports repaired == false
    assert_eq!(fs::metadata(&wal_path).unwrap().len() as usize, valid_prefix_len);
    let (frames2, repaired2) = read_wal_frames_and_repair(&wal_path).expect("re-read repaired wal");
    assert!(!repaired2);
    assert_eq!(frames2, frames);

    // Corrupt CRC on trailing frame also auto-truncates cleanly
    let mut bad_f3 = f3_bytes.clone();
    let last_idx = bad_f3.len() - 1;
    bad_f3[last_idx] ^= 0xFF;
    let mut disk2 = fs::read(&wal_path).unwrap();
    disk2.extend_from_slice(&bad_f3);
    fs::write(&wal_path, &disk2).unwrap();

    let (frames3, repaired3) = read_wal_frames_and_repair(&wal_path).expect("repair crc");
    assert!(repaired3);
    assert_eq!(frames3.len(), 2);
    assert_eq!(fs::metadata(&wal_path).unwrap().len() as usize, valid_prefix_len);

    // 3. SeqEventRing::new_with_start_seq & reset_next_seq monotonic continuity
    let mut ring = SeqEventRing::new_with_start_seq(4096, 42);
    assert_eq!(ring.current_seq(), 42);
    assert_eq!(ring.events_since(42).unwrap(), Vec::new());
    assert_eq!(
        ring.events_since(41),
        Err(RingOverflow {
            requested_after: 41,
            oldest_available: 43,
        })
    );
    let s1 = ring.push_output(Bytes::from_static(b"after-restore"));
    let s2 = ring.push_resize(100, 30, 8, 16);
    assert_eq!(s1, 43);
    assert_eq!(s2, 44);
    let evs = ring.events_since(42).unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].seq, 43);
    assert_eq!(evs[0].payload, SeqPayload::Output(Bytes::from_static(b"after-restore")));
    assert_eq!(evs[1].seq, 44);

    ring.reset_next_seq(500);
    assert_eq!(ring.current_seq(), 500);
    assert!(ring.is_empty());
    assert_eq!(ring.used_bytes(), 0);
    assert_eq!(ring.push_output(Bytes::from_static(b"next")), 501);
}

#[test]
fn test_compact_shell_history_zsh_multiline_nul_dedup_and_cap() {
    let tmp = TempDir::new("shell-hist");
    let hist_path = tmp.path().join("shell_history");

    // Missing file is a clean no-op
    compact_shell_history(&hist_path, 2000).expect("missing file noop");
    assert!(!hist_path.exists());

    // Zsh extended format with NUL/control bytes, multi-line entries, and consecutive dupes
    let mut raw = Vec::new();
    raw.extend_from_slice(b": 1700000001:0;git status\n");
    raw.extend_from_slice(b": 1700000002:0;git\0\x01 status\n"); // NUL + SOH stripped -> consecutive dup of git status!
    raw.extend_from_slice(b": 1700000003:0;cat <<EOF\\\nline one\\\nline two\\\nEOF\n");
    raw.extend_from_slice(b": 1700000004:0;echo \"raw\nmultiline\"\n");
    raw.extend_from_slice(b": 1700000005:0;git status\n"); // non-consecutive repeat must stay!
    fs::write(&hist_path, &raw).expect("write raw zsh history");

    compact_shell_history(&hist_path, 2000).expect("compact zsh history");
    let text = fs::read_to_string(&hist_path).expect("read compacted");
    assert!(!text.contains('\0'));
    assert!(!text.contains('\x01'));
    // Newer timestamp of consecutive duplicate kept, older dropped
    assert!(!text.contains("1700000001"));
    assert!(text.contains(": 1700000002:0;git status\n"));
    assert!(text.contains(": 1700000003:0;cat <<EOF\\\nline one\\\nline two\\\nEOF\n"));
    assert!(text.contains(": 1700000004:0;echo \"raw\nmultiline\"\n"));
    assert!(text.contains(": 1700000005:0;git status\n"));

    // Plain history capped at 2000 entries from 2500 entries
    let mut big = String::new();
    for i in 0..2500 {
        big.push_str(&format!("cmd-{i}\n"));
    }
    fs::write(&hist_path, &big).expect("write 2500 entries");
    compact_shell_history(&hist_path, 2000).expect("cap to 2000");
    let capped_lines: Vec<String> = fs::read_to_string(&hist_path)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(capped_lines.len(), 2000);
    assert_eq!(capped_lines.first().unwrap(), "cmd-500");
    assert_eq!(capped_lines.last().unwrap(), "cmd-2499");

    // Window geometry round-trip + validation
    let win_path = tmp.path().join("window.json");
    assert_eq!(load_window_geometry(&win_path).unwrap(), None);
    let geom = WindowGeometry {
        x: 120.5,
        y: 84.0,
        width: 1024.0,
        height: 640.0,
        maximized: false,
        screen_hint: Some("Built-in Retina Display".to_string()),
    };
    save_window_geometry(&win_path, &geom).expect("save window geometry");
    assert_eq!(load_window_geometry(&win_path).unwrap(), Some(geom));

    let bad_geom = WindowGeometry {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 500.0,
        maximized: false,
        screen_hint: None,
    };
    assert!(save_window_geometry(&win_path, &bad_geom).is_err());
}

#[test]
fn test_compact_shell_history_preserves_zsh_metafied_non_ascii_and_skips_noop_rewrite() {
    let tmp = TempDir::new("zsh-metafied");
    let hist_path = tmp.path().join("shell_history");

    // Zsh metafies bytes 0x83..=0xA2 on disk (e.g. '我' E6 88 91 -> E6 83 A8 83 B1),
    // which is intentionally non-UTF-8 and must round-trip byte-for-byte untouched.
    let metafied_wo: &[u8] = &[0xE6, 0x83, 0xA8, 0x83, 0xB1];
    let metafied_ni: &[u8] = &[0xE4, 0xBD, 0xA0]; // valid UTF-8 high bytes too

    let mut raw = Vec::new();
    // Consecutive duplicate with metafied bytes + NUL + illegal C0 (SOH) + DEL in newer entry
    raw.extend_from_slice(b": 1700000101:0;echo ");
    raw.extend_from_slice(metafied_wo);
    raw.push(b'\n');

    raw.extend_from_slice(b": 1700000102:0;echo\0\x01\x7f ");
    raw.extend_from_slice(metafied_wo);
    raw.push(b'\n');

    // Multi-line zsh continuation containing metafied CJK bytes and tab
    raw.extend_from_slice(b": 1700000103:0;printf '\t");
    raw.extend_from_slice(metafied_wo);
    raw.extend_from_slice(b"\\\n");
    raw.extend_from_slice(metafied_ni);
    raw.extend_from_slice(b"'\n");

    // Non-consecutive repeat of metafied command must be kept
    raw.extend_from_slice(b": 1700000104:0;echo ");
    raw.extend_from_slice(metafied_wo);
    raw.push(b'\n');

    fs::write(&hist_path, &raw).expect("write metafied zsh history");
    compact_shell_history(&hist_path, 2000).expect("compact metafied zsh history");

    let mut expected = Vec::new();
    expected.extend_from_slice(b": 1700000102:0;echo ");
    expected.extend_from_slice(metafied_wo);
    expected.push(b'\n');
    expected.extend_from_slice(b": 1700000103:0;printf '\t");
    expected.extend_from_slice(metafied_wo);
    expected.extend_from_slice(b"\\\n");
    expected.extend_from_slice(metafied_ni);
    expected.extend_from_slice(b"'\n");
    expected.extend_from_slice(b": 1700000104:0;echo ");
    expected.extend_from_slice(metafied_wo);
    expected.push(b'\n');

    let compacted = fs::read(&hist_path).expect("read compacted bytes");
    assert_eq!(
        compacted, expected,
        "Zsh metafied bytes must survive byte-for-byte untouched while NUL/C0/DEL are stripped"
    );

    // Calling compact again when output == input must skip rewriting the file (same inode on Unix).
    #[cfg(unix)]
    let ino_before = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&hist_path).unwrap().ino()
    };
    compact_shell_history(&hist_path, 2000).expect("idempotent noop compact");
    assert_eq!(fs::read(&hist_path).unwrap(), expected);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&hist_path).unwrap().ino(),
            ino_before,
            "identical output must skip atomic rewrite"
        );
    }

    // Capping to newest 2 entries preserves exact metafied bytes of the newest 2 entries.
    compact_shell_history(&hist_path, 2).expect("cap metafied history to 2");
    let mut expected_capped = Vec::new();
    expected_capped.extend_from_slice(b": 1700000103:0;printf '\t");
    expected_capped.extend_from_slice(metafied_wo);
    expected_capped.extend_from_slice(b"\\\n");
    expected_capped.extend_from_slice(metafied_ni);
    expected_capped.extend_from_slice(b"'\n");
    expected_capped.extend_from_slice(b": 1700000104:0;echo ");
    expected_capped.extend_from_slice(metafied_wo);
    expected_capped.push(b'\n');
    assert_eq!(fs::read(&hist_path).unwrap(), expected_capped);
}

#[test]
fn test_ui_icons_registry_and_workspace_v2_state_persistence_and_migration() {
    // 1. Verify 16 UI icons match exact order in scripts/build-icons.sh
    assert_eq!(UI_ICON_COUNT, 16);
    assert_eq!(UI_ICONS.len(), 16);
    let expected_ui_ids = [
        "settings",
        "plus",
        "close",
        "rename",
        "palette",
        "icon-grid",
        "trash",
        "copy",
        "search",
        "external-link",
        "theme",
        "font",
        "history",
        "keyboard",
        "globe",
        "spark",
    ];
    for (idx, expected_id) in expected_ui_ids.iter().enumerate() {
        let icon = UiIconId::ALL[idx];
        assert_eq!(icon.index() as usize, idx);
        assert_eq!(icon.id(), *expected_id);
        assert_eq!(UI_ICONS[idx].index as usize, idx);
        assert_eq!(UI_ICONS[idx].id, *expected_id);
        assert_eq!(UiIconId::from_index(idx as u8), Some(icon));
        assert_eq!(UiIconId::from_id(expected_id), Some(icon));
        assert_eq!(resolve_ui_icon(expected_id), Some(&UI_ICONS[idx]));
        assert_eq!(ui_icon_index(expected_id), Some(idx as u8));
    }
    assert_eq!(UiIconId::from_index(16), None);
    assert_eq!(UiIconId::from_id("unknown"), None);

    // 2. Workspace v2: UUIDv4 tabs, 0-tab empty workspace, delete guard, save_all_state/load_all_state
    let (mut store, unnamed_ws, tab_uuid) = WorkspaceStore::new_with_initial_unnamed();
    assert_eq!(tab_uuid.len(), 36, "new tabs must generate UUIDv4 IDs");
    assert_eq!(&tab_uuid[14..15], "4");
    assert!(is_safe_tab_id(&tab_uuid));

    store.set_tab_size(&tab_uuid, 140, 42).unwrap();
    store
        .set_tab_cwd(&tab_uuid, Some("/Users/dev/dorat".to_string()))
        .unwrap();
    store
        .set_tab_custom_title(&tab_uuid, Some("Main".to_string()))
        .unwrap();

    let empty_ws = store.create_empty_workspace(
        Some("Empty Box".to_string()),
        Some("#f38ba8".to_string()),
        Some("archive".to_string()),
    );
    assert!(empty_ws.tab_ids.is_empty());
    assert_eq!(empty_ws.last_active_tab_id, None);
    assert_eq!(empty_ws.name.as_deref(), Some("Empty Box"));

    // Non-empty workspace cannot be deleted
    assert_eq!(
        store.delete_workspace(&unnamed_ws),
        Err(StoreError::WorkspaceNotEmpty {
            workspace_id: unnamed_ws.clone(),
            active_tabs: 1,
        })
    );

    // Persist ALL workspaces (unnamed + empty named + cols/rows + active_workspace_id)
    let tmp = TempDir::new("ws-v2");
    let state_path = tmp.path().join("state.json");
    store
        .save_all_state(&state_path, Some(&empty_ws.id))
        .expect("save_all_state");

    let (loaded_store, active_ws) =
        WorkspaceStore::load_all_state(&state_path).expect("load_all_state");
    assert_eq!(active_ws.as_deref(), Some(empty_ws.id.as_str()));
    assert_eq!(loaded_store.workspaces().len(), 2);

    let loaded_unnamed = loaded_store.workspace(&unnamed_ws).unwrap();
    assert_eq!(loaded_unnamed.name.as_deref(), Some("Workspace"));
    assert_eq!(loaded_unnamed.tab_ids, vec![tab_uuid.clone()]);
    let loaded_tab = loaded_store.tab(&tab_uuid).unwrap();
    assert_eq!(loaded_tab.cols, 140);
    assert_eq!(loaded_tab.rows, 42);
    assert_eq!(loaded_tab.cwd.as_deref(), Some("/Users/dev/dorat"));
    assert_eq!(loaded_tab.custom_title.as_deref(), Some("Main"));

    let loaded_empty = loaded_store.workspace(&empty_ws.id).unwrap();
    assert_eq!(loaded_empty.name.as_deref(), Some("Empty Box"));
    assert!(loaded_empty.tab_ids.is_empty());

    // Closing last tab of unnamed workspace keeps it in 0-tab empty state
    assert_eq!(
        store.close_tab(&tab_uuid).unwrap(),
        CloseTabOutcome::KeptWorkspace {
            workspace_id: unnamed_ws.clone(),
            next_tab_id: None,
        }
    );
    assert!(store.workspace(&unnamed_ws).unwrap().tab_ids.is_empty());
    // Now deleting the empty unnamed workspace succeeds
    assert!(store.delete_workspace(&unnamed_ws).unwrap().is_empty());

    // 3. Sanitizing unsafe tab IDs on load_all_state + legacy migration
    let unsafe_state_path = tmp.path().join("unsafe_state.json");
    fs::write(
        &unsafe_state_path,
        r##"{
            "version": 2,
            "active_workspace_id": "ws-a",
            "workspaces": [{
                "id": "ws-a",
                "name": null,
                "color": "#89b4fa",
                "icon": "terminal",
                "last_active_tab_id": "../evil",
                "tabs": [
                    {"id": "../evil", "title": "bad", "cols": 0, "rows": 0},
                    {"id": "tab-0001-aabbccddeeff", "title": "legacy", "cols": 100, "rows": 30}
                ]
            }]
        }"##,
    )
    .unwrap();
    let (sanitized_store, sanitized_active) =
        WorkspaceStore::load_all_state(&unsafe_state_path).expect("load sanitized");
    assert_eq!(sanitized_active.as_deref(), Some("ws-a"));
    let ws_a = sanitized_store.workspace("ws-a").unwrap();
    assert_eq!(ws_a.tab_ids.len(), 2);
    assert_ne!(ws_a.tab_ids[0], "../evil");
    assert!(is_safe_tab_id(&ws_a.tab_ids[0]));
    assert_eq!(ws_a.tab_ids[0].len(), 36);
    assert_eq!(ws_a.last_active_tab_id.as_deref(), Some(ws_a.tab_ids[0].as_str()));
    assert_eq!(sanitized_store.tab(&ws_a.tab_ids[0]).unwrap().cols, 80);
    assert_eq!(sanitized_store.tab(&ws_a.tab_ids[0]).unwrap().rows, 25);
    assert_eq!(ws_a.tab_ids[1], "tab-0001-aabbccddeeff");
    assert_eq!(sanitized_store.tab("tab-0001-aabbccddeeff").unwrap().cols, 100);
    assert_eq!(sanitized_store.tab("tab-0001-aabbccddeeff").unwrap().rows, 30);

    // One-time migration from legacy workspaces.json -> state.json
    let legacy_path = tmp.path().join("workspaces.json");
    let migrated_state_path = tmp.path().join("migrated/state.json");
    fs::write(
        &legacy_path,
        r##"{
            "version": 1,
            "workspaces": [{
                "id": "ws-legacy",
                "name": "Dev",
                "color": "#a6e3a1",
                "icon": "code",
                "last_active_tab_id": "tab-0007-112233445566",
                "tabs": [
                    {"id": "tab-0007-112233445566", "title": "zsh", "cwd": "/tmp"},
                    {"id": "bad/slash", "title": "unsafe"}
                ]
            }]
        }"##,
    )
    .unwrap();
    assert!(
        WorkspaceStore::migrate_legacy_workspaces_json(&legacy_path, &migrated_state_path)
            .expect("migrate")
    );
    assert!(
        !WorkspaceStore::migrate_legacy_workspaces_json(&legacy_path, &migrated_state_path)
            .expect("second migrate must be noop")
    );
    let (migrated_store, migrated_active) =
        WorkspaceStore::load_all_state(&migrated_state_path).expect("load migrated");
    assert_eq!(migrated_active.as_deref(), Some("ws-legacy"));
    let ws_leg = migrated_store.workspace("ws-legacy").unwrap();
    assert_eq!(ws_leg.tab_ids.len(), 2);
    assert_eq!(ws_leg.tab_ids[0], "tab-0007-112233445566");
    assert!(is_safe_tab_id(&ws_leg.tab_ids[1]));
    assert_ne!(ws_leg.tab_ids[1], "bad/slash");
}

#[test]
fn test_key_action_id_str_key_matches_english_labels() {
    use dorat_core::i18n::{Language, t};

    for action in KeyActionId::ALL {
        let key = action.str_key();
        assert_eq!(
            t(Language::En, key),
            action.label(),
            "English translation for {action:?} ({key:?}) must match label()"
        );
    }
}

#[test]
fn test_reopen_closed_tab_and_open_ssh_menu_defaults_zero_conflicts() {
    assert_eq!(
        KeyActionId::from_toml_key("reopen_closed_tab"),
        Some(KeyActionId::ReopenClosedTab)
    );
    assert_eq!(
        KeyActionId::from_toml_key("open_ssh_menu"),
        Some(KeyActionId::OpenSshMenu)
    );

    let mac = KeybindingsConfig::platform_defaults(true);
    assert_eq!(
        mac.get(KeyActionId::ReopenClosedTab),
        Some(KeyBinding::new(
            KeyMods::new(false, false, true, true),
            KeyCode::Char('t')
        ))
    );
    assert_eq!(
        mac.get(KeyActionId::OpenSshMenu),
        Some(KeyBinding::new(
            KeyMods::new(false, false, true, true),
            KeyCode::Char('s')
        ))
    );

    let win = KeybindingsConfig::platform_defaults(false);
    assert_eq!(
        win.get(KeyActionId::ReopenClosedTab),
        Some(KeyBinding::new(
            KeyMods::new(true, true, true, false),
            KeyCode::Char('t')
        ))
    );
    assert_eq!(
        win.get(KeyActionId::OpenSshMenu),
        Some(KeyBinding::new(
            KeyMods::new(true, false, true, false),
            KeyCode::Char('s')
        ))
    );

    // Ensure zero default binding collisions across all 50 actions on both platforms.
    for is_macos in [true, false] {
        let defaults = KeybindingsConfig::platform_defaults(is_macos);
        let mut seen = HashSet::new();
        for (action, binding) in defaults.iter() {
            if let Some(b) = binding {
                assert!(
                    seen.insert(b),
                    "duplicate default binding {b:?} for {action:?} (is_macos={is_macos})"
                );
            }
        }
    }
}

#[test]
fn test_history_encrypt_scrollback_config_defaults_patch_and_warning() {
    use dorat_core::config::{
        Config, ConfigPatch, DEFAULT_HISTORY_ENCRYPT_SCROLLBACK, load_config_lenient,
        parse_config_lenient, update_config_in_place, update_config_in_place_batch,
    };

    const {
        assert!(!DEFAULT_HISTORY_ENCRYPT_SCROLLBACK);
    }
    assert!(!Config::default().history.encrypt_scrollback);

    let tmp = TempDir::new("history-encrypt-cfg");
    let cfg_path = tmp.path().join("config.toml");

    update_config_in_place_batch(&cfg_path, &Config::default(), &[]).unwrap();
    let raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("encrypt_scrollback = false"));

    fs::write(
        &cfg_path,
        "# history comment\n[history]\nencrypt_scrollback = false # keep\n",
    )
    .unwrap();
    update_config_in_place(&cfg_path, ConfigPatch::HistoryEncryptScrollback(true)).unwrap();
    let patched = fs::read_to_string(&cfg_path).unwrap();
    assert!(patched.contains("# history comment"));
    assert!(patched.contains("# keep"));
    let (reloaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty());
    assert!(reloaded.history.encrypt_scrollback);

    let (bad_cfg, bad_warns) = parse_config_lenient("[history]\nencrypt_scrollback = \"yes\"\n");
    assert!(!bad_cfg.history.encrypt_scrollback);
    assert!(
        bad_warns
            .iter()
            .any(|w| w.key == "history.encrypt_scrollback")
    );
}

#[test]
fn test_reset_terminal_migration_and_explicit_precedence_all_entrypoints() {
    use dorat_core::config::{
        Config, load_config_lenient, parse_config_lenient, update_config_in_place_batch,
    };
    use std::collections::BTreeMap;

    let is_macos = cfg!(target_os = "macos");
    let defaults = KeybindingsConfig::platform_defaults(is_macos);
    let legacy_def = KeybindingsConfig::legacy_default_reset_terminal(is_macos).to_config_string();
    let soft_def = defaults.get(KeyActionId::SoftResetTerminal);
    let hard_def = defaults.get(KeyActionId::HardResetTerminal);
    let custom_kb = KeyBinding::new(KeyMods::new(true, true, false, false), KeyCode::Char('9'));
    let custom_str = custom_kb.to_config_string();
    let explicit_soft = KeyBinding::new(KeyMods::new(true, true, false, false), KeyCode::Char('8'));
    let explicit_soft_str = explicit_soft.to_config_string();

    let assert_all_three = |name: &str,
                            kb_body: &str,
                            expected_soft: Option<KeyBinding>,
                            expected_hard: Option<KeyBinding>,
                            expected_extra: &[(KeyActionId, Option<KeyBinding>)]| {
        let full_toml = format!("[keybindings]\n{kb_body}\n");

        // 1. parse_config_lenient -> parse_keybindings_lenient
        let (parsed_cfg, warns) = parse_config_lenient(&full_toml);
        assert!(warns.is_empty(), "{name}: unexpected warnings: {warns:?}");

        // 2. Deserialize for KeybindingsConfig
        let de_kb: KeybindingsConfig =
            toml::from_str(kb_body).expect("deserialize KeybindingsConfig");

        // 3. materialize_missing_defaults via update_config_in_place_batch
        let tmp = TempDir::new(&format!("reset-mig-{name}"));
        let cfg_path = tmp.path().join("config.toml");
        fs::write(&cfg_path, &full_toml).unwrap();
        update_config_in_place_batch(&cfg_path, &Config::default(), &[]).unwrap();
        let written = fs::read_to_string(&cfg_path).unwrap();
        assert!(
            !written.contains("reset_terminal =") || written.contains("soft_reset_terminal ="),
            "{name}: written config:\n{written}"
        );
        assert!(
            !written.lines().any(|l| l.trim_start().starts_with("reset_terminal")),
            "{name}: legacy reset_terminal key must be removed on write:\n{written}"
        );
        let (reloaded_cfg, reload_warns) = load_config_lenient(&cfg_path);
        assert!(
            reload_warns.is_empty(),
            "{name}: reload warnings: {reload_warns:?}"
        );

        for (entry, kb) in [
            ("parse_lenient", &parsed_cfg.keybindings),
            ("deserialize", &de_kb),
            ("materialized", &reloaded_cfg.keybindings),
        ] {
            assert_eq!(
                kb.get(KeyActionId::SoftResetTerminal),
                expected_soft,
                "{name}/{entry}: soft_reset_terminal mismatch"
            );
            assert_eq!(
                kb.get(KeyActionId::HardResetTerminal),
                expected_hard,
                "{name}/{entry}: hard_reset_terminal mismatch"
            );
            for &(act, exp) in expected_extra {
                assert_eq!(kb.get(act), exp, "{name}/{entry}: {act:?} mismatch");
            }
        }
    };

    // Legacy factory default upgrades cleanly to both new defaults.
    assert_all_three(
        "legacy-default",
        &format!("reset_terminal = \"{legacy_def}\""),
        soft_def,
        hard_def,
        &[],
    );

    // Custom reset_terminal transfers to hard_reset_terminal while soft takes new default.
    assert_all_three(
        "custom",
        &format!("reset_terminal = \"{custom_str}\""),
        soft_def,
        Some(custom_kb),
        &[],
    );

    // Explicit unbound reset_terminal = "" transfers as None to hard_reset_terminal.
    assert_all_three(
        "unbound",
        "reset_terminal = \"\"",
        soft_def,
        None,
        &[],
    );

    // Explicit soft_reset_terminal + custom reset_terminal + missing hard_reset_terminal.
    assert_all_three(
        "explicit-soft-custom",
        &format!(
            "soft_reset_terminal = \"{explicit_soft_str}\"\nreset_terminal = \"{custom_str}\""
        ),
        Some(explicit_soft),
        Some(custom_kb),
        &[],
    );

    // Tie-breaker: explicit soft_reset_terminal collides with inherited custom reset_terminal.
    assert_all_three(
        "tie-breaker",
        &format!(
            "soft_reset_terminal = \"{custom_str}\"\nreset_terminal = \"{custom_str}\""
        ),
        Some(custom_kb),
        None,
        &[],
    );

    // Explicit-binding precedence + preserved non-colliding legacy binding.
    let home_def = defaults.get(KeyActionId::ScrollToTop).unwrap();
    let home_str = home_def.to_config_string();
    let legacy_scroll = KeyBinding::new(KeyMods::SHIFT, KeyCode::PageUp);
    assert_all_three(
        "explicit-precedence",
        &format!(
            "open_ssh_menu = \"{home_str}\"\nscroll_page_up = \"{}\"",
            legacy_scroll.to_config_string()
        ),
        soft_def,
        hard_def,
        &[
            (KeyActionId::OpenSshMenu, Some(home_def)),
            (KeyActionId::ScrollToTop, None),
            (KeyActionId::ScrollPageUp, Some(legacy_scroll)),
        ],
    );

    // Cross-platform Windows check via resolve_with_legacy.
    let win_defaults = KeybindingsConfig::platform_defaults(false);
    let mut explicit = BTreeMap::new();
    let win_resolved_default = KeybindingsConfig::resolve_with_legacy(
        &explicit,
        Some(Some(KeybindingsConfig::legacy_default_reset_terminal(false))),
        &win_defaults,
        false,
    );
    assert_eq!(
        win_resolved_default.get(&KeyActionId::SoftResetTerminal).copied().flatten(),
        win_defaults.get(KeyActionId::SoftResetTerminal)
    );
    assert_eq!(
        win_resolved_default.get(&KeyActionId::HardResetTerminal).copied().flatten(),
        win_defaults.get(KeyActionId::HardResetTerminal)
    );
    explicit.insert(KeyActionId::SoftResetTerminal, Some(custom_kb));
    let win_resolved_tie = KeybindingsConfig::resolve_with_legacy(
        &explicit,
        Some(Some(custom_kb)),
        &win_defaults,
        false,
    );
    assert_eq!(
        win_resolved_tie.get(&KeyActionId::SoftResetTerminal).copied().flatten(),
        Some(custom_kb)
    );
    assert_eq!(
        win_resolved_tie.get(&KeyActionId::HardResetTerminal).copied().flatten(),
        None
    );
}
