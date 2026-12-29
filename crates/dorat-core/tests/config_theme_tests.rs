use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::Rgb;
use dorat_core::builtin_themes::{
    CURATED_THEME_NAMES, builtin_theme_count, builtin_themes,
};
use dorat_core::config::{
    BUNDLED_FONT_BOLD, BUNDLED_FONT_REGULAR, Config, ConfigPatch, ConfigWriteError,
    DEFAULT_MINIMUM_CONTRAST, DEFAULT_UI_FONT_SIZE, MAX_MINIMUM_CONTRAST, MAX_UI_FONT_SIZE,
    MIN_MINIMUM_CONTRAST, MIN_UI_FONT_SIZE, RemoteConfig, default_config_path,
    default_font_family, load_config_lenient, order_available_fonts, parse_config_lenient,
    update_config_in_place, update_config_in_place_batch,
};
use dorat_core::theme::{
    SelectionColor, ThemeError, derive_chrome_palette, ensure_minimum_contrast,
    ghostty_default_palette_256, is_nerd_font_symbol, list_available_themes, no_min_contrast_char,
    parse_ghostty_theme, resolve_theme_spec, wcag_contrast, wcag_luminance,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dorat-w1-config-{}-{}-{}",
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
fn test_corrupt_config_loads_defaults_and_refuses_in_place_write() {
    let tmp = TempDir::new("config");

    // 1. Missing config file returns defaults with ZERO warnings.
    let missing_path = tmp.path().join("does-not-exist.toml");
    let (cfg, warnings) = load_config_lenient(&missing_path);
    assert_eq!(cfg, Config::default());
    assert!(
        warnings.is_empty(),
        "missing config should not emit warnings, got: {warnings:?}"
    );
    assert_eq!(cfg.theme, "light:Catppuccin Latte,dark:Catppuccin Mocha");
    assert_eq!(cfg.font_family, BUNDLED_FONT_REGULAR);
    assert_eq!(cfg.font_size, 13.0);
    assert_eq!(cfg.opacity, 1.0);
    assert_eq!(cfg.scrollback_max_bytes, 8 * 1024 * 1024);
    assert_eq!(cfg.shell, None);
    assert!(!cfg.remote.enabled);
    assert_eq!(cfg.remote.port, 31577);
    assert_eq!(
        default_config_path(),
        dorat_core::config_dir().join("config.toml")
    );

    // 2. Partial broken fields: valid fields kept, invalid fields fall back to defaults with warnings.
    let partial_path = tmp.path().join("partial.toml");
    fs::write(
        &partial_path,
        r#"
theme = "Nord"
font_family = ""
font_size = "not-a-number"
opacity = 2.5
scrollback_max_bytes = -42
shell = "/bin/zsh"
unknown_top_key = true

[remote]
enabled = "yes"
password = 123456789012
bind_addr = "not an ip addr!!!"
port = 70000
trusted_proxy = "invalid-mode"
trusted_proxy_cidrs = ["10.0.0.0/8", "not-a-cidr", 42]
allow_insecure_http = true
extra_remote_key = "ignored"
"#,
    )
    .expect("write partial config");

    let (partial_cfg, partial_warnings) = load_config_lenient(&partial_path);
    assert_eq!(partial_cfg.theme, "Nord");
    assert_eq!(partial_cfg.font_family, Config::default().font_family);
    assert_eq!(partial_cfg.font_size, Config::default().font_size);
    assert_eq!(partial_cfg.opacity, Config::default().opacity);
    assert_eq!(
        partial_cfg.scrollback_max_bytes,
        Config::default().scrollback_max_bytes
    );
    assert_eq!(partial_cfg.shell.as_deref(), Some("/bin/zsh"));
    assert!(!partial_cfg.remote.enabled);
    assert_eq!(partial_cfg.remote.password, "");
    assert_eq!(partial_cfg.remote.port, 31577);

    let warn_keys: Vec<&str> = partial_warnings.iter().map(|w| w.key.as_str()).collect();
    for expected_key in [
        "font_family",
        "font_size",
        "opacity",
        "scrollback_max_bytes",
        "unknown_top_key",
        "remote.enabled",
        "remote.password",
        "remote.port",
        "remote.extra_remote_key",
    ] {
        assert!(
            warn_keys.contains(&expected_key),
            "expected warning for '{expected_key}', got {warn_keys:?}"
        );
    }
    // Ensure wrong-type password value is never leaked in warnings.
    for w in &partial_warnings {
        assert!(
            !w.message.contains("123456789012"),
            "warning must not leak password value: {w:?}"
        );
    }

    // 3. Syntax-broken TOML: loads defaults + warning, AND update_config_in_place refuses untouched.
    let corrupt_path = tmp.path().join("corrupt.toml");
    let broken_toml = "# keep broken content\ntheme = \"Nord\n[remote\nbad = ===\n";
    fs::write(&corrupt_path, broken_toml).expect("write corrupt config");

    let (corrupt_cfg, corrupt_warnings) = load_config_lenient(&corrupt_path);
    assert_eq!(corrupt_cfg, Config::default());
    assert!(!corrupt_warnings.is_empty());

    let write_res = update_config_in_place(&corrupt_path, ConfigPatch::Theme("Dracula".into()));
    assert!(
        matches!(write_res, Err(ConfigWriteError::SyntaxError(_))),
        "expected SyntaxError, got {write_res:?}"
    );
    assert_eq!(
        fs::read_to_string(&corrupt_path).expect("read corrupt after refused write"),
        broken_toml,
        "syntax-broken config must not be touched"
    );

    // 4. Comment-preserving in-place write-back + Unix 0o600 enforcement when remote.password is set.
    let live_path = tmp.path().join("live.toml");
    let original = "\
# Dorat top-level configuration
theme = \"Nord\" # user favorite theme
font_family = \"Menlo\"
font_size = 13.0 # default size
opacity = 1.0

# Remote access section
[remote]
enabled = false # disabled initially
password = \"s3cr3t-p@ssphrase-2026\"
bind_addr = \"127.0.0.1\"
port = 31577
trusted_proxy = \"xff:1\"
";
    fs::write(&live_path, original).expect("write live config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&live_path, fs::Permissions::from_mode(0o644))
            .expect("set initial 0o644");
    }

    update_config_in_place(&live_path, ConfigPatch::Theme("Dracula".into())).expect("patch theme");
    update_config_in_place(&live_path, ConfigPatch::FontFamily("Cascadia Mono".into()))
        .expect("patch font_family");
    update_config_in_place(&live_path, ConfigPatch::FontSize(14.5)).expect("patch font_size");
    update_config_in_place(&live_path, ConfigPatch::Opacity(0.92)).expect("patch opacity");
    update_config_in_place(&live_path, ConfigPatch::RemoteEnabled(true))
        .expect("patch remote.enabled");

    let updated_text = fs::read_to_string(&live_path).expect("read updated config");
    assert!(updated_text.contains("# Dorat top-level configuration"));
    assert!(updated_text.contains("# user favorite theme"));
    assert!(updated_text.contains("# default size"));
    assert!(updated_text.contains("# Remote access section"));
    assert!(updated_text.contains("# disabled initially"));

    let (reloaded, reload_warnings) = load_config_lenient(&live_path);
    assert!(
        reload_warnings.is_empty(),
        "unexpected warnings after patch: {reload_warnings:?}"
    );
    assert_eq!(reloaded.theme, "Dracula");
    assert_eq!(reloaded.font_family, "Cascadia Mono");
    assert_eq!(reloaded.font_size, 14.5);
    assert!((reloaded.opacity - 0.92).abs() < 1e-5);
    assert!(reloaded.remote.enabled);
    assert_eq!(reloaded.remote.password, "s3cr3t-p@ssphrase-2026");
    assert!(!updated_text.contains("trusted_proxy"));
    assert!(!updated_text.contains("bind_addr"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&live_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "config with non-empty remote.password must have mode 0o600, got {mode:#o}"
        );
    }

    // Ensure no temp files left behind in directory.
    let leftover_tmps: Vec<_> = fs::read_dir(tmp.path())
        .expect("read tmp dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "leftover temp files found: {leftover_tmps:?}"
    );

    // 5. Atomic creation when file & parent directories do not exist yet.
    let nested_path = tmp.path().join("deep/nested/dir/config.toml");
    update_config_in_place(&nested_path, ConfigPatch::Theme("TokyoNight".into()))
        .expect("atomic create missing config");
    let (created_cfg, created_warnings) = load_config_lenient(&nested_path);
    assert!(created_warnings.is_empty());
    assert_eq!(created_cfg.theme, "TokyoNight");

    // 6. Custom Debug redaction on RemoteConfig (and transitively on Config).
    let secret = "top-secret-password-value-999";
    let mut cfg_with_secret = Config::default();
    cfg_with_secret.remote.password = secret.to_string();
    let cfg_dbg = format!("{cfg_with_secret:?}");
    let remote_dbg = format!("{:?}", cfg_with_secret.remote);
    assert!(cfg_dbg.contains("<redacted>"));
    assert!(remote_dbg.contains("<redacted>"));
    assert!(!cfg_dbg.contains(secret));
    assert!(!remote_dbg.contains(secret));

    let empty_remote_dbg = format!("{:?}", RemoteConfig::default());
    assert!(
        empty_remote_dbg.contains("<redacted>"),
        "even empty password should format as <redacted>: {empty_remote_dbg}"
    );
}

#[test]
fn test_ghostty_theme_parser_and_light_dark_resolution() {
    // 1. Verify Ghostty default 256-color palette aligns with color.zig.
    let default_pal = ghostty_default_palette_256();
    assert_eq!(default_pal[0], Rgb::new(0x1D, 0x1F, 0x21));
    assert_eq!(default_pal[1], Rgb::new(0xCC, 0x66, 0x66));
    assert_eq!(default_pal[7], Rgb::new(0xC5, 0xC8, 0xC6));
    assert_eq!(default_pal[8], Rgb::new(0x66, 0x66, 0x66));
    assert_eq!(default_pal[15], Rgb::new(0xEA, 0xEA, 0xEA));
    // 6x6x6 cube checks
    assert_eq!(default_pal[16], Rgb::new(0, 0, 0));
    assert_eq!(default_pal[17], Rgb::new(0, 0, 95));
    assert_eq!(default_pal[21], Rgb::new(0, 0, 255));
    assert_eq!(default_pal[196], Rgb::new(255, 0, 0));
    assert_eq!(default_pal[231], Rgb::new(255, 255, 255));
    // 24-step grayscale ramp checks
    assert_eq!(default_pal[232], Rgb::new(8, 8, 8));
    assert_eq!(default_pal[255], Rgb::new(238, 238, 238));

    // 2. Verify strict sRGB WCAG luminance & contrast matching color.zig (threshold 0.03928, gamma 2.4).
    assert!((wcag_luminance(Rgb::new(0, 0, 0)) - 0.0).abs() < 1e-12);
    assert!((wcag_luminance(Rgb::new(255, 255, 255)) - 1.0).abs() < 1e-12);
    assert!((wcag_contrast(Rgb::new(0, 0, 0), Rgb::new(255, 255, 255)) - 21.0).abs() < 1e-12);
    // Channel 10: 10/255 = 0.039215686 <= 0.03928 -> linear branch
    let c10_expected = (10.0 / 255.0) / 12.92;
    assert!((wcag_luminance(Rgb::new(10, 10, 10)) - c10_expected).abs() < 1e-12);
    // Channel 11: 11/255 = 0.043137255 > 0.03928 -> pow(2.4) branch
    let c11_expected = ((11.0 / 255.0 + 0.055) / 1.055_f64).powf(2.4);
    assert!((wcag_luminance(Rgb::new(11, 11, 11)) - c11_expected).abs() < 1e-12);

    // 3. Parse Ghostty theme syntax: # comments, #RRGGBB, bare RRGGBB, X11 names, palette N=val,
    //    selection-foreground/background cell-foreground/cell-background, unknown keys ignored.
    let sample = r#"
        # Sample Ghostty Theme
        background = #1a1b26
        foreground = c0caf5
        cursor-color = ForestGreen
        cursor-text = medium spring green
        selection-background = cell-foreground
        selection-foreground = cell-background
        palette = 0=#15161e
        palette = 1=red
        palette = 2 = green
        palette = 0x10 = 112233
        palette = 255=gray50
        # Unknown Ghostty config key should be ignored cleanly
        bold-is-bright = true
    "#;
    let parsed = parse_ghostty_theme("Sample", sample).expect("parse sample theme");
    assert_eq!(parsed.name, "Sample");
    assert_eq!(parsed.background, Rgb::new(0x1a, 0x1b, 0x26));
    assert_eq!(parsed.foreground, Rgb::new(0xc0, 0xca, 0xf5));
    assert_eq!(parsed.cursor_color, Some(Rgb::new(34, 139, 34)));
    assert_eq!(parsed.cursor_text, Some(Rgb::new(0, 250, 154)));
    assert_eq!(parsed.selection_background, SelectionColor::CellForeground);
    assert_eq!(parsed.selection_foreground, SelectionColor::CellBackground);
    assert_eq!(parsed.palette[0], Rgb::new(0x15, 0x16, 0x1e));
    assert_eq!(parsed.palette[1], Rgb::new(255, 0, 0));
    assert_eq!(parsed.palette[2], Rgb::new(0, 255, 0)); // X11 green is (0, 255, 0)
    assert_eq!(parsed.palette[16], Rgb::new(0x11, 0x22, 0x33));
    assert_eq!(parsed.palette[255], Rgb::new(127, 127, 127));
    // Unspecified palette entries stay at Ghostty default palette
    assert_eq!(parsed.palette[3], default_pal[3]);
    assert_eq!(parsed.palette[232], default_pal[232]);

    // Invalid theme lines return ThemeError
    assert!(matches!(
        parse_ghostty_theme("BadLine", "not_a_kv_pair"),
        Err(ThemeError::InvalidLine { .. })
    ));
    assert!(matches!(
        parse_ghostty_theme("BadColor", "background = notacolor"),
        Err(ThemeError::InvalidColor { .. })
    ));
    assert!(matches!(
        parse_ghostty_theme("BadPaletteIdx", "palette = 256=#ffffff"),
        Err(ThemeError::InvalidPalette { .. })
    ));

    // 4. All merged Ghostty built-in themes (1250 total, including all 14 curated themes)
    //    parse cleanly, classify into Dark/Light, and satisfy WCAG contrast >= 4.5 for derived chrome.
    assert_eq!(CURATED_THEME_NAMES.len(), 14);
    assert!(
        builtin_theme_count() >= 1248,
        "expected >= 1248 merged Ghostty built-in themes, got {}",
        builtin_theme_count()
    );
    let expected_builtins = CURATED_THEME_NAMES;
    let mut dark_count = 0usize;
    let mut light_count = 0usize;
    for entry in builtin_themes() {
        let theme = entry.to_ghostty_theme();
        if theme.is_dark() {
            dark_count += 1;
        } else {
            light_count += 1;
        }
        let chrome = derive_chrome_palette(&theme);
        let cr_bar_fg = wcag_contrast(chrome.bar_bg, chrome.fg);
        let cr_pop_fg = wcag_contrast(chrome.popover_bg, chrome.fg);
        let cr_tab_fg = wcag_contrast(chrome.tab_active_bg, chrome.fg);
        assert!(
            cr_bar_fg >= 4.5,
            "theme '{}' bar_bg/fg contrast {cr_bar_fg:.2} < 4.5",
            theme.name
        );
        assert!(
            cr_pop_fg >= 4.5,
            "theme '{}' popover_bg/fg contrast {cr_pop_fg:.2} < 4.5",
            theme.name
        );
        assert!(
            cr_tab_fg >= 4.5,
            "theme '{}' tab_active_bg/fg contrast {cr_tab_fg:.2} < 4.5",
            theme.name
        );
    }
    assert!(dark_count > 800, "expected > 800 dark themes, got {dark_count}");
    assert!(light_count > 300, "expected > 300 light themes, got {light_count}");
    for name in expected_builtins {
        let theme = resolve_theme_spec(name, true, &[]);
        assert_eq!(theme.name, *name, "curated built-in theme '{name}' failed to resolve");
    }

    // Bundled font pinning: JetBrains Mono Regular & Bold always come first, then sorted system fonts.
    let ordered_fonts = order_available_fonts(
        vec![
            "Zed Mono".to_string(),
            "Alacritty".to_string(),
            BUNDLED_FONT_BOLD.to_string(),
            "Menlo".to_string(),
            "menlo".to_string(),
            BUNDLED_FONT_REGULAR.to_string(),
        ],
        "Fira Code",
    );
    assert_eq!(
        ordered_fonts,
        vec![
            BUNDLED_FONT_REGULAR.to_string(),
            BUNDLED_FONT_BOLD.to_string(),
            "Alacritty".to_string(),
            "Fira Code".to_string(),
            "Menlo".to_string(),
            "Zed Mono".to_string(),
        ]
    );

    // Extreme backgrounds (pure black, pure white, mid-grays) must also guarantee >= 4.5 contrast
    // across bar_bg, tab_active_bg, and popover_bg, with fg_muted matching fg's polarity!
    for (label, bg) in [
        ("PureBlack", "#000000"),
        ("PureWhite", "#ffffff"),
        ("MidGray70", "#707070"),
        ("MidGray7F", "#7f7f7f"),
        ("MidGray80", "#808080"),
        ("MidGray88", "#888888"),
    ] {
        let t = parse_ghostty_theme(label, &format!("background = {bg}\nforeground = #ffffff\n"))
            .expect("parse extreme theme");
        let chrome = derive_chrome_palette(&t);
        let cr_bar = wcag_contrast(chrome.bar_bg, chrome.fg);
        let cr_tab = wcag_contrast(chrome.tab_active_bg, chrome.fg);
        let cr_pop = wcag_contrast(chrome.popover_bg, chrome.fg);
        let cr_muted = wcag_contrast(chrome.bar_bg, chrome.fg_muted);
        assert!(cr_bar >= 4.5, "extreme theme '{label}' bar_bg/fg contrast {cr_bar:.2} < 4.5");
        assert!(
            cr_tab >= 4.5,
            "extreme theme '{label}' tab_active_bg/fg contrast {cr_tab:.2} < 4.5 (tab={:?}, fg={:?})",
            chrome.tab_active_bg,
            chrome.fg
        );
        assert!(
            cr_pop >= 4.5,
            "extreme theme '{label}' popover_bg/fg contrast {cr_pop:.2} < 4.5 (pop={:?}, fg={:?})",
            chrome.popover_bg,
            chrome.fg
        );
        assert!(
            cr_muted >= 3.0,
            "extreme theme '{label}' bar_bg/fg_muted contrast {cr_muted:.2} < 3.0"
        );
        assert_eq!(
            wcag_luminance(chrome.fg_muted) > wcag_luminance(chrome.bar_bg),
            wcag_luminance(chrome.fg) > wcag_luminance(chrome.bar_bg),
            "extreme theme '{label}' fg_muted polarity must match fg polarity (bar={:?}, fg={:?}, muted={:?})",
            chrome.bar_bg,
            chrome.fg,
            chrome.fg_muted
        );
    }

    // 5. light:...,dark:... resolution, extra_dirs override, absolute path, path traversal guard, list_available_themes.
    let light_theme = resolve_theme_spec("light:Catppuccin Latte,dark:Catppuccin Mocha", false, &[]);
    let dark_theme = resolve_theme_spec("light:Catppuccin Latte,dark:Catppuccin Mocha", true, &[]);
    assert_eq!(light_theme.name, "Catppuccin Latte");
    assert_eq!(dark_theme.name, "Catppuccin Mocha");

    let rev_dark = resolve_theme_spec("dark:TokyoNight, light:TokyoNight Day", true, &[]);
    let rev_light = resolve_theme_spec("dark:TokyoNight, light:TokyoNight Day", false, &[]);
    assert_eq!(rev_dark.name, "TokyoNight");
    assert_eq!(rev_light.name, "TokyoNight Day");

    let tmp = TempDir::new("themes");
    let custom_dir = tmp.path().join("custom_themes");
    fs::create_dir_all(&custom_dir).expect("create custom themes dir");

    // Override built-in "Nord" via extra_dirs
    fs::write(
        custom_dir.join("Nord"),
        "background = #123456\nforeground = #fedcba\n",
    )
    .expect("write custom Nord");
    fs::write(
        custom_dir.join("My Custom Theme"),
        "background = #111111\nforeground = #eeeeee\n",
    )
    .expect("write My Custom Theme");
    fs::write(custom_dir.join(".DS_Store"), "ignored").expect("write hidden file");

    let overridden = resolve_theme_spec("Nord", true, std::slice::from_ref(&custom_dir));
    assert_eq!(overridden.background, Rgb::new(0x12, 0x34, 0x56));
    assert_eq!(overridden.foreground, Rgb::new(0xfe, 0xdc, 0xba));

    // Absolute path takes highest priority
    let abs_theme_path = tmp.path().join("abs_theme");
    fs::write(
        &abs_theme_path,
        "background = #abcdef\nforeground = #010203\n",
    )
    .expect("write abs theme");
    let abs_resolved = resolve_theme_spec(
        abs_theme_path.to_str().expect("utf8 path"),
        true,
        std::slice::from_ref(&custom_dir),
    );
    assert_eq!(abs_resolved.background, Rgb::new(0xab, 0xcd, 0xef));

    // Relative path traversal must NOT escape directory; falls back cleanly to default.
    let traversal = resolve_theme_spec("../abs_theme", true, std::slice::from_ref(&custom_dir));
    assert_eq!(traversal.name, "Catppuccin Mocha");

    // Missing theme falls back to Catppuccin Mocha (dark) / Catppuccin Latte (light).
    assert_eq!(
        resolve_theme_spec("NonExistentThemeXYZ", true, &[]).name,
        "Catppuccin Mocha"
    );
    assert_eq!(
        resolve_theme_spec("NonExistentThemeXYZ", false, &[]).name,
        "Catppuccin Latte"
    );

    // list_available_themes includes all built-ins + custom dir entries, excludes dotfiles, deduplicated & sorted.
    let avail = list_available_themes(std::slice::from_ref(&custom_dir));
    assert!(avail.len() >= 1249);
    for name in expected_builtins {
        assert!(
            avail.iter().any(|x| x == name),
            "missing builtin '{name}' in list_available_themes"
        );
    }
    assert!(avail.iter().any(|x| x == "My Custom Theme"));
    assert!(!avail.iter().any(|x| x == ".DS_Store"));
    let nord_count = avail.iter().filter(|x| x.as_str() == "Nord").count();
    assert_eq!(nord_count, 1, "duplicate theme names must be deduplicated");
}

#[test]
fn test_config_inline_dotted_remote_bom_and_edge_cases() {
    let tmp = TempDir::new("config-edges");

    // 1. UTF-8 BOM, integer font_size/opacity, empty shell, cloudflare/IPv6 bind_addr
    let valid_path = tmp.path().join("valid_edges.toml");
    fs::write(
        &valid_path,
        "\u{FEFF}font_size = 14\nopacity = 1\nshell = \"   \"\nscrollback_max_bytes = 0\n\n[remote]\nbind_addr = \"::1\"\ntrusted_proxy = \"XFF:2\"\n",
    )
    .expect("write valid edges");
    let (cfg, warnings) = load_config_lenient(&valid_path);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(cfg.font_size, 14.0);
    assert_eq!(cfg.opacity, 1.0);
    assert_eq!(cfg.shell, None);
    assert_eq!(cfg.scrollback_max_bytes, 0);
    assert_eq!(cfg.remote.port, 31577);

    // 2. Inline table [remote] preserves password and sets 0o600 on Unix
    let inline_path = tmp.path().join("inline.toml");
    fs::write(
        &inline_path,
        "remote = { enabled = false, password = \"inline-secret-password\" }\n",
    )
    .expect("write inline");
    update_config_in_place(&inline_path, ConfigPatch::RemoteEnabled(true))
        .expect("patch inline remote");
    let (inline_cfg, inline_warns) = load_config_lenient(&inline_path);
    assert!(inline_warns.is_empty());
    assert!(inline_cfg.remote.enabled);
    assert_eq!(inline_cfg.remote.password, "inline-secret-password");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&inline_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3. Dotted key remote.password also enforces 0o600 and preserves password
    let dotted_path = tmp.path().join("dotted.toml");
    fs::write(
        &dotted_path,
        "remote.enabled = false\nremote.password = \"dotted-secret-password\"\n",
    )
    .expect("write dotted");
    update_config_in_place(&dotted_path, ConfigPatch::Theme("Gruvbox Dark".into()))
        .expect("patch dotted");
    let (dotted_cfg, dotted_warns) = load_config_lenient(&dotted_path);
    assert!(dotted_warns.is_empty());
    assert_eq!(dotted_cfg.theme, "Gruvbox Dark");
    assert_eq!(dotted_cfg.remote.password, "dotted-secret-password");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&dotted_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 4. Directory path returns default + warning (never panics)
    let (dir_cfg, dir_warns) = load_config_lenient(tmp.path());
    assert_eq!(dir_cfg, Config::default());
    assert!(!dir_warns.is_empty());
}

#[test]
fn test_chrome_palette_wcag_exhaustive_grays_and_color_parser() {
    use dorat_core::theme::parse_color;

    // Color parser aligned with Ghostty color.zig test cases
    assert_eq!(parse_color("#fff"), Some(Rgb::new(255, 255, 255)));
    assert_eq!(parse_color("#345"), Some(Rgb::new(51, 68, 85)));
    assert_eq!(parse_color("0A0B0C"), Some(Rgb::new(10, 11, 12)));
    assert_eq!(parse_color("#fffffffff"), Some(Rgb::new(255, 255, 255)));
    assert_eq!(parse_color("#ffffffffffff"), Some(Rgb::new(255, 255, 255)));
    assert_eq!(parse_color("rgb:7f/a0a0/0"), Some(Rgb::new(127, 160, 0)));
    assert_eq!(parse_color("rgbi:1.0/0/0"), Some(Rgb::new(255, 0, 0)));
    assert_eq!(parse_color("LawnGreen"), Some(Rgb::new(124, 252, 0)));
    assert_eq!(parse_color(" Forest Green "), Some(Rgb::new(34, 139, 34)));
    assert_eq!(parse_color("aliceblue"), Some(Rgb::new(240, 248, 255)));
    assert_eq!(parse_color("yellowgreen"), Some(Rgb::new(154, 205, 50)));
    assert_eq!(parse_color("gray0"), Some(Rgb::new(0, 0, 0)));
    assert_eq!(parse_color("grey100"), Some(Rgb::new(255, 255, 255)));
    assert_eq!(parse_color("webgreen"), Some(Rgb::new(0, 128, 0)));
    assert_eq!(parse_color("green"), Some(Rgb::new(0, 255, 0)));
    assert_eq!(parse_color("#f_f000000"), None);
    assert_eq!(parse_color("rgb:f_f/0/0"), None);
    assert_eq!(parse_color("nosuchcolor"), None);
    // Multi-byte UTF-8 strings whose byte lengths match 3/6/9/12 must never panic.
    assert_eq!(parse_color("#中"), None);
    assert_eq!(parse_color("#中文"), None);
    assert_eq!(parse_color("#中文测"), None);
    assert_eq!(parse_color("#中文测试"), None);
    assert_eq!(parse_color("中"), None);
    assert_eq!(parse_color("中文"), None);

    // Exhaustive WCAG AA (>= 4.5) check across all 256 gray levels and 8 RGB cube corners
    let mut test_bgs: Vec<Rgb> = (0..=255u8).map(|v| Rgb::new(v, v, v)).collect();
    for r in [0u8, 255] {
        for g in [0u8, 255] {
            for b in [0u8, 255] {
                test_bgs.push(Rgb::new(r, g, b));
            }
        }
    }
    for bg in test_bgs {
        let theme = dorat_core::theme::GhosttyTheme {
            name: "Synthetic".to_string(),
            background: bg,
            foreground: Rgb::new(255, 255, 255),
            cursor_color: None,
            cursor_text: None,
            selection_background: SelectionColor::Default,
            selection_foreground: SelectionColor::Default,
            palette: ghostty_default_palette_256(),
        };
        let chrome = derive_chrome_palette(&theme);
        let cr_bar = wcag_contrast(chrome.bar_bg, chrome.fg);
        let cr_tab = wcag_contrast(chrome.tab_active_bg, chrome.fg);
        let cr_pop = wcag_contrast(chrome.popover_bg, chrome.fg);
        let cr_muted = wcag_contrast(chrome.bar_bg, chrome.fg_muted);
        assert!(
            cr_bar >= 4.5,
            "bar_bg/fg contrast {cr_bar:.3} < 4.5 for bg={bg:?} (bar_bg={:?}, fg={:?})",
            chrome.bar_bg,
            chrome.fg
        );
        assert!(
            cr_tab >= 4.5,
            "tab_active_bg/fg contrast {cr_tab:.3} < 4.5 for bg={bg:?} (tab_active_bg={:?}, fg={:?})",
            chrome.tab_active_bg,
            chrome.fg
        );
        assert!(
            cr_pop >= 4.5,
            "popover_bg/fg contrast {cr_pop:.3} < 4.5 for bg={bg:?} (popover_bg={:?}, fg={:?})",
            chrome.popover_bg,
            chrome.fg
        );
        assert!(
            cr_muted >= 3.0,
            "bar_bg/fg_muted contrast {cr_muted:.3} < 3.0 for bg={bg:?} (bar_bg={:?}, fg_muted={:?})",
            chrome.bar_bg,
            chrome.fg_muted
        );
        assert_eq!(
            wcag_luminance(chrome.fg_muted) > wcag_luminance(chrome.bar_bg),
            wcag_luminance(chrome.fg) > wcag_luminance(chrome.bar_bg),
            "fg_muted polarity mismatch for bg={bg:?} (bar_bg={:?}, fg={:?}, fg_muted={:?})",
            chrome.bar_bg,
            chrome.fg,
            chrome.fg_muted
        );
    }

    // Corrupt theme file in extra_dirs falls back cleanly to built-in theme
    let tmp = TempDir::new("corrupt-theme");
    fs::write(tmp.path().join("Dracula"), "background = totally_invalid\n")
        .expect("write corrupt theme");
    let resolved = resolve_theme_spec("Dracula", true, &[tmp.path().to_path_buf()]);
    assert_eq!(resolved.name, "Dracula");
    assert_eq!(resolved.background, Rgb::new(0x28, 0x2a, 0x36));
}

#[test]
fn test_config_language_and_remote_local_echo_toml_roundtrip() {
    use dorat_core::i18n::{Language, LanguagePreference};

    let tmp = TempDir::new("lang-echo");
    let cfg_path = tmp.path().join("config.toml");

    // Defaults: language = Auto, remote.local_echo = true
    let def = Config::default();
    assert_eq!(def.language, LanguagePreference::Auto);
    assert!(def.remote.local_echo);
    assert!(Language::ALL.contains(&def.resolved_language()));

    // Materialize defaults and verify flat string `language = "auto"` and `local_echo = true`
    update_config_in_place_batch(&cfg_path, &def, &[]).expect("materialize");
    let raw = fs::read_to_string(&cfg_path).expect("read config.toml");
    assert!(
        raw.contains("language = \"auto\""),
        "expected flat language = \"auto\" in:\n{raw}"
    );
    assert!(
        raw.contains("local_echo = true"),
        "expected local_echo = true in:\n{raw}"
    );
    assert!(
        !raw.contains("Fixed"),
        "language must NEVER serialize as nested {{ Fixed = ... }}:\n{raw}"
    );

    // Patch all 9 languages + Auto and local_echo = false
    for lang in Language::ALL {
        update_config_in_place(
            &cfg_path,
            ConfigPatch::Language(LanguagePreference::Fixed(lang)),
        )
        .expect("patch language");
        let text = fs::read_to_string(&cfg_path).unwrap();
        assert!(
            text.contains(&format!("language = \"{}\"", lang.code())),
            "missing flat language code {} in:\n{text}",
            lang.code()
        );
        let (loaded, warns) = load_config_lenient(&cfg_path);
        assert!(warns.is_empty(), "unexpected warns: {warns:?}");
        assert_eq!(loaded.language, LanguagePreference::Fixed(lang));
        assert_eq!(loaded.resolved_language(), lang);
    }

    update_config_in_place(&cfg_path, ConfigPatch::RemoteLocalEcho(false))
        .expect("patch local_echo");
    let (loaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty(), "unexpected warns: {warns:?}");
    assert!(!loaded.remote.local_echo);

    // Direct serde TOML serialization uses flat strings; unknown falls back to Auto
    let serialized = toml::to_string(&loaded).expect("serde toml serialize");
    assert!(serialized.contains("language = \"ru\""));
    assert!(!serialized.contains("Fixed"));
    let deserialized: Config = toml::from_str(&serialized).expect("serde toml deserialize");
    assert_eq!(deserialized.language, LanguagePreference::Fixed(Language::Ru));
    assert!(!deserialized.remote.local_echo);

    let unknown_serde: Config =
        toml::from_str("language = \"tlh-Klingon\"\n").expect("unknown language falls back");
    assert_eq!(unknown_serde.language, LanguagePreference::Auto);
    assert!(unknown_serde.remote.local_echo);

    // Lenient parser warns on invalid language or local_echo and falls back to defaults
    let (lenient_cfg, lenient_warns) = parse_config_lenient(
        "language = \"pt-BR\"\n[remote]\nlocal_echo = \"nope\"\n",
    );
    assert_eq!(lenient_cfg.language, LanguagePreference::Auto);
    assert!(lenient_cfg.remote.local_echo);
    assert!(lenient_warns.iter().any(|w| w.key == "language"));
    assert!(lenient_warns.iter().any(|w| w.key == "remote.local_echo"));
}

#[test]
fn test_config_minimum_contrast_default_roundtrip_and_bounds() {
    let tmp = TempDir::new("min-contrast");
    let cfg_path = tmp.path().join("config.toml");

    // Defaults & crate-root re-exports
    let def = Config::default();
    assert_eq!(DEFAULT_MINIMUM_CONTRAST, 1.0);
    assert_eq!(MIN_MINIMUM_CONTRAST, 1.0);
    assert_eq!(MAX_MINIMUM_CONTRAST, 21.0);
    assert_eq!(dorat_core::DEFAULT_MINIMUM_CONTRAST, 1.0);
    assert_eq!(dorat_core::MIN_MINIMUM_CONTRAST, 1.0);
    assert_eq!(dorat_core::MAX_MINIMUM_CONTRAST, 21.0);
    assert_eq!(def.minimum_contrast, 1.0);

    // Serde default when key is omitted
    let from_empty: Config = toml::from_str("").expect("serde empty config");
    assert_eq!(from_empty.minimum_contrast, 1.0);

    // materialize_missing_defaults writes `minimum_contrast = 1.0`
    update_config_in_place_batch(&cfg_path, &def, &[]).expect("materialize defaults");
    let raw = fs::read_to_string(&cfg_path).expect("read materialized config");
    assert!(
        raw.contains("minimum_contrast = 1.0"),
        "expected materialized `minimum_contrast = 1.0` in:\n{raw}"
    );
    let (loaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(loaded.minimum_contrast, 1.0);

    // apply_patch(ConfigPatch::MinimumContrast(3.0)) persists 3.0 + Debug formatting works
    let patch = ConfigPatch::MinimumContrast(3.0);
    let patch_dbg = format!("{patch:?}");
    assert!(patch_dbg.contains("MinimumContrast") && patch_dbg.contains("3.0"));
    update_config_in_place(&cfg_path, patch).expect("patch minimum_contrast");
    let patched_raw = fs::read_to_string(&cfg_path).expect("read patched config");
    assert!(
        patched_raw.contains("minimum_contrast = 3.0"),
        "expected `minimum_contrast = 3.0` in:\n{patched_raw}"
    );
    let (reloaded, reload_warns) = load_config_lenient(&cfg_path);
    assert!(reload_warns.is_empty(), "unexpected warnings: {reload_warns:?}");
    assert_eq!(reloaded.minimum_contrast, 3.0);

    // apply_patch clamps out-of-range finite values and resets non-finite values to default 1.0
    update_config_in_place(&cfg_path, ConfigPatch::MinimumContrast(0.5)).expect("clamp low");
    assert_eq!(load_config_lenient(&cfg_path).0.minimum_contrast, 1.0);

    update_config_in_place(&cfg_path, ConfigPatch::MinimumContrast(25.0)).expect("clamp high");
    assert_eq!(load_config_lenient(&cfg_path).0.minimum_contrast, 21.0);

    update_config_in_place(&cfg_path, ConfigPatch::MinimumContrast(f32::NAN)).expect("clamp nan");
    assert_eq!(load_config_lenient(&cfg_path).0.minimum_contrast, 1.0);

    update_config_in_place(&cfg_path, ConfigPatch::MinimumContrast(f32::INFINITY))
        .expect("clamp inf");
    assert_eq!(load_config_lenient(&cfg_path).0.minimum_contrast, 1.0);

    // Valid parse edge cases (integer 1, fractional 1.1, upper bound 21.0)
    let (valid_int, w1) = parse_config_lenient("minimum_contrast = 1\n");
    assert!(w1.is_empty());
    assert_eq!(valid_int.minimum_contrast, 1.0);

    let (valid_subtle, w2) = parse_config_lenient("minimum_contrast = 1.1\n");
    assert!(w2.is_empty());
    assert!((valid_subtle.minimum_contrast - 1.1).abs() < 1e-6);

    let (valid_max, w3) = parse_config_lenient("minimum_contrast = 21.0\n");
    assert!(w3.is_empty());
    assert_eq!(valid_max.minimum_contrast, 21.0);

    // Out-of-range, non-finite, and wrong-type inputs emit warning and retain default 1.0
    for invalid_toml in [
        "minimum_contrast = 0.5\n",
        "minimum_contrast = 25.0\n",
        "minimum_contrast = \"abc\"\n",
        "minimum_contrast = nan\n",
        "minimum_contrast = inf\n",
    ] {
        let (cfg, warnings) = parse_config_lenient(invalid_toml);
        assert_eq!(
            cfg.minimum_contrast, 1.0,
            "invalid TOML `{invalid_toml}` must retain default 1.0"
        );
        assert!(
            warnings.iter().any(|w| w.key == "minimum_contrast"),
            "invalid TOML `{invalid_toml}` must emit minimum_contrast warning, got: {warnings:?}"
        );
    }
}

#[test]
fn test_wcag_lut_matches_exact_formula_within_1e12() {
    for c in 0u8..=255 {
        let normalized = f64::from(c) / 255.0;
        let expected_linear = if normalized <= 0.03928 {
            normalized / 12.92
        } else {
            ((normalized + 0.055) / 1.055).powf(2.4)
        };
        let actual = wcag_luminance(Rgb::new(c, c, c));
        assert!(
            (actual - expected_linear).abs() < 1e-12,
            "channel {c}: expected {expected_linear}, got {actual}"
        );
    }

    // Also verify mixed-channel luminance against exact reference formula
    let sample = Rgb::new(10, 11, 200);
    let ref_comp = |c: u8| {
        let n = f64::from(c) / 255.0;
        if n <= 0.03928 {
            n / 12.92
        } else {
            ((n + 0.055) / 1.055).powf(2.4)
        }
    };
    let expected_mixed =
        0.2126 * ref_comp(sample.r) + 0.7152 * ref_comp(sample.g) + 0.0722 * ref_comp(sample.b);
    assert!((wcag_luminance(sample) - expected_mixed).abs() < 1e-12);
}

#[test]
fn test_ensure_minimum_contrast_behaviors() {
    let white = Rgb::new(255, 255, 255);
    let black = Rgb::new(0, 0, 0);
    let dark_bg = Rgb::new(0x1E, 0x1E, 0x2E);
    let dark_low_fg = Rgb::new(0x31, 0x32, 0x44);
    let dark_high_fg = Rgb::new(0x89, 0xB4, 0xFA);
    let light_bg = Rgb::new(0xEF, 0xF1, 0xF5);
    let light_low_fg = Rgb::new(0xCC, 0xD0, 0xDA);
    let light_high_fg = Rgb::new(0x1E, 0x66, 0xF5);

    // 1.0 (and <= 1.0 / non-finite) returns fg unchanged even for identical fg/bg
    assert_eq!(ensure_minimum_contrast(dark_bg, dark_bg, 1.0), dark_bg);
    assert_eq!(ensure_minimum_contrast(light_bg, light_bg, 1.0), light_bg);
    assert_eq!(ensure_minimum_contrast(dark_bg, dark_bg, 0.5), dark_bg);
    assert_eq!(ensure_minimum_contrast(dark_bg, dark_bg, f32::NAN), dark_bg);
    assert_eq!(
        ensure_minimum_contrast(dark_bg, dark_bg, f32::INFINITY),
        dark_bg
    );

    // 1.1 rescues same-color dark-on-dark to white and light-on-light to black
    assert_eq!(ensure_minimum_contrast(dark_bg, dark_bg, 1.1), white);
    assert_eq!(ensure_minimum_contrast(light_bg, light_bg, 1.1), black);

    // 3.0 preserves already-high-contrast colors
    assert!(wcag_contrast(dark_high_fg, dark_bg) >= 3.0);
    assert_eq!(
        ensure_minimum_contrast(dark_high_fg, dark_bg, 3.0),
        dark_high_fg
    );
    assert!(wcag_contrast(light_high_fg, light_bg) >= 3.0);
    assert_eq!(
        ensure_minimum_contrast(light_high_fg, light_bg, 3.0),
        light_high_fg
    );

    // 3.0 snaps low-contrast dark-on-dark to white and light-on-light to black
    assert!(wcag_contrast(dark_low_fg, dark_bg) < 3.0);
    assert_eq!(ensure_minimum_contrast(dark_low_fg, dark_bg, 3.0), white);
    assert!(wcag_contrast(light_low_fg, light_bg) < 3.0);
    assert_eq!(ensure_minimum_contrast(light_low_fg, light_bg, 3.0), black);

    // White/black tie-break uses strictly `white_ratio > black_ratio` (crossover between 117 and 118)
    let gray_117 = Rgb::new(117, 117, 117);
    let gray_118 = Rgb::new(118, 118, 118);
    assert!(wcag_contrast(white, gray_117) > wcag_contrast(black, gray_117));
    assert!(wcag_contrast(white, gray_118) < wcag_contrast(black, gray_118));
    assert_eq!(dorat_core::ensure_minimum_contrast(gray_117, gray_117, 3.0), white);
    assert_eq!(dorat_core::ensure_minimum_contrast(gray_118, gray_118, 3.0), black);

    for v in 0u8..=255 {
        let bg = Rgb::new(v, v, v);
        let expected = if wcag_contrast(white, bg) > wcag_contrast(black, bg) {
            white
        } else {
            black
        };
        assert_eq!(ensure_minimum_contrast(bg, bg, 3.0), expected);
    }
}

#[test]
fn test_no_min_contrast_char_and_nerd_font_symbol_ranges() {
    // All exempt graphics ranges return true for no_min_contrast_char
    for range in [
        0x2500u32..=0x257F,
        0x2580u32..=0x259F,
        0x25A0u32..=0x25FF,
        0x2800u32..=0x28FF,
        0xE0A0u32..=0xE0D7,
        0xEE00u32..=0xEE0B,
        0x1FB00u32..=0x1FBFF,
        0x1CC00u32..=0x1CEBF,
    ] {
        for cp in range {
            let ch = char::from_u32(cp).expect("valid unicode scalar");
            assert!(
                no_min_contrast_char(ch),
                "expected U+{cp:04X} to be exempt from minimum_contrast"
            );
            assert!(dorat_core::no_min_contrast_char(ch));
        }
    }

    // Non-graphics & adjacent out-of-range codepoints return false for no_min_contrast_char
    for ch in [
        'A',
        ' ',
        '中',
        '\u{24FF}',
        '\u{2600}',
        '\u{27FF}',
        '\u{2900}',
        '\u{E09F}',
        '\u{E0D8}',
        '\u{EDFF}',
        '\u{EE0C}',
        '\u{1FAFF}',
        '\u{1FC00}',
        '\u{1CBFF}',
        '\u{1CEC0}',
    ] {
        assert!(
            !no_min_contrast_char(ch),
            "expected U+{:04X} NOT to be exempt from minimum_contrast",
            u32::from(ch)
        );
    }

    // Nerd Font symbol ranges (including astral PUA & IEC power symbols) return true
    for ch in [
        '\u{E000}',
        '\u{E050}',
        '\u{E0AF}',
        '\u{E0C9}',
        '\u{E0D8}',
        '\u{EDFF}',
        '\u{EE0C}',
        '\u{F012}',
        '\u{F8FF}',
        '\u{F0000}',
        '\u{F0001}',
        '\u{FFFFD}',
        '\u{23FB}',
        '\u{23FC}',
        '\u{23FD}',
        '\u{23FE}',
        '\u{2B58}',
    ] {
        assert!(
            is_nerd_font_symbol(ch),
            "expected U+{:04X} to be recognized as Nerd Font symbol",
            u32::from(ch)
        );
        assert!(dorat_core::is_nerd_font_symbol(ch));
    }

    // Explicitly excludes procedural Powerline U+E0B0..=U+E0BF
    for cp in 0xE0B0u32..=0xE0BF {
        let ch = char::from_u32(cp).expect("valid powerline scalar");
        assert!(
            !is_nerd_font_symbol(ch),
            "Powerline U+{cp:04X} must NOT be treated as Nerd Font symbol"
        );
    }

    // Ordinary text and boundary neighbors outside Nerd Font ranges return false
    for ch in [
        'A',
        '─',
        '\u{2588}',
        '\u{D7FF}',
        '\u{F900}',
        '\u{EFFFF}',
        '\u{FFFFE}',
        '\u{23FA}',
        '\u{23FF}',
        '\u{2B57}',
        '\u{2B59}',
    ] {
        assert!(
            !is_nerd_font_symbol(ch),
            "expected U+{:04X} NOT to be recognized as Nerd Font symbol",
            u32::from(ch)
        );
    }
}

#[test]
fn test_ui_font_config_defaults_clamping_and_toml_patch() {
    let tmp = TempDir::new("ui-font");
    let cfg_path = tmp.path().join("config.toml");

    // 1. Constants & Config::default()
    assert_eq!(DEFAULT_UI_FONT_SIZE, 13.0);
    assert_eq!(MIN_UI_FONT_SIZE, 10.0);
    assert_eq!(MAX_UI_FONT_SIZE, 32.0);
    let def = Config::default();
    assert_eq!(def.ui_font_family, default_font_family());
    assert_eq!(def.ui_font_size, DEFAULT_UI_FONT_SIZE);

    // 2. Serde default when omitted
    let from_empty: Config = toml::from_str("").expect("serde empty config");
    assert_eq!(from_empty.ui_font_family, default_font_family());
    assert_eq!(from_empty.ui_font_size, DEFAULT_UI_FONT_SIZE);

    // 3. materialize_missing_defaults writes ui_font_family and ui_font_size
    update_config_in_place_batch(&cfg_path, &def, &[]).expect("materialize defaults");
    let raw = fs::read_to_string(&cfg_path).expect("read materialized config");
    assert!(
        raw.contains(&format!("ui_font_family = \"{}\"", default_font_family())),
        "expected materialized ui_font_family in:\n{raw}"
    );
    assert!(
        raw.contains("ui_font_size = 13"),
        "expected materialized ui_font_size in:\n{raw}"
    );
    let (loaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(loaded.ui_font_family, default_font_family());
    assert_eq!(loaded.ui_font_size, 13.0);

    // 4. Lenient parsing: valid values, finite out-of-range clamping, non-finite & empty fallback
    let (valid_cfg, valid_warns) =
        parse_config_lenient("ui_font_family = \"Inter\"\nui_font_size = 18.5\n");
    assert!(valid_warns.is_empty(), "unexpected warnings: {valid_warns:?}");
    assert_eq!(valid_cfg.ui_font_family, "Inter");
    assert_eq!(valid_cfg.ui_font_size, 18.5);

    let (min_int_cfg, min_int_warns) = parse_config_lenient("ui_font_size = 10\n");
    assert!(min_int_warns.is_empty());
    assert_eq!(min_int_cfg.ui_font_size, 10.0);

    let (max_int_cfg, max_int_warns) = parse_config_lenient("ui_font_size = 32\n");
    assert!(max_int_warns.is_empty());
    assert_eq!(max_int_cfg.ui_font_size, 32.0);

    let (low_cfg, low_warns) = parse_config_lenient("ui_font_size = 6.0\n");
    assert_eq!(low_cfg.ui_font_size, MIN_UI_FONT_SIZE);
    assert!(low_warns.iter().any(|w| w.key == "ui_font_size"));

    let (high_cfg, high_warns) = parse_config_lenient("ui_font_size = 64.0\n");
    assert_eq!(high_cfg.ui_font_size, MAX_UI_FONT_SIZE);
    assert!(high_warns.iter().any(|w| w.key == "ui_font_size"));

    let (huge_cfg, huge_warns) = parse_config_lenient("ui_font_size = 1e300\n");
    assert_eq!(huge_cfg.ui_font_size, MAX_UI_FONT_SIZE);
    assert!(huge_warns.iter().any(|w| w.key == "ui_font_size"));

    for bad_size_toml in [
        "ui_font_size = nan\n",
        "ui_font_size = inf\n",
        "ui_font_size = -inf\n",
        "ui_font_size = \"large\"\n",
    ] {
        let (cfg, warnings) = parse_config_lenient(bad_size_toml);
        assert_eq!(
            cfg.ui_font_size, DEFAULT_UI_FONT_SIZE,
            "invalid `{bad_size_toml}` must fall back to default"
        );
        assert!(
            warnings.iter().any(|w| w.key == "ui_font_size"),
            "invalid `{bad_size_toml}` must warn on ui_font_size, got {warnings:?}"
        );
    }

    for bad_family_toml in ["ui_font_family = \"\"\n", "ui_font_family = \"   \"\n", "ui_font_family = 42\n"] {
        let (cfg, warnings) = parse_config_lenient(bad_family_toml);
        assert_eq!(cfg.ui_font_family, default_font_family());
        assert!(
            warnings.iter().any(|w| w.key == "ui_font_family"),
            "invalid `{bad_family_toml}` must warn on ui_font_family, got {warnings:?}"
        );
    }

    // 5. ConfigPatch Debug + comment-preserving in-place patching + patch clamping
    let commented_path = tmp.path().join("commented.toml");
    fs::write(
        &commented_path,
        "# UI font settings\nui_font_family = \"Menlo\" # keep comment\nui_font_size = 14.0 # keep size comment\n",
    )
    .expect("write commented config");

    let fam_patch = ConfigPatch::UiFontFamily("SF Pro Text".to_string());
    let size_patch = ConfigPatch::UiFontSize(22.5);
    assert!(format!("{fam_patch:?}").contains("UiFontFamily") && format!("{fam_patch:?}").contains("SF Pro Text"));
    assert!(format!("{size_patch:?}").contains("UiFontSize") && format!("{size_patch:?}").contains("22.5"));

    update_config_in_place(&commented_path, fam_patch).expect("patch ui_font_family");
    update_config_in_place(&commented_path, size_patch).expect("patch ui_font_size");
    let patched_text = fs::read_to_string(&commented_path).expect("read patched config");
    assert!(patched_text.contains("# UI font settings"));
    assert!(patched_text.contains("# keep comment"));
    assert!(patched_text.contains("# keep size comment"));

    let (reloaded, reload_warns) = load_config_lenient(&commented_path);
    assert!(reload_warns.is_empty(), "unexpected warnings: {reload_warns:?}");
    assert_eq!(reloaded.ui_font_family, "SF Pro Text");
    assert_eq!(reloaded.ui_font_size, 22.5);

    // Patch clamping & non-finite / empty normalization
    update_config_in_place(&commented_path, ConfigPatch::UiFontSize(4.0)).expect("clamp low");
    assert_eq!(load_config_lenient(&commented_path).0.ui_font_size, MIN_UI_FONT_SIZE);

    update_config_in_place(&commented_path, ConfigPatch::UiFontSize(99.0)).expect("clamp high");
    assert_eq!(load_config_lenient(&commented_path).0.ui_font_size, MAX_UI_FONT_SIZE);

    update_config_in_place(&commented_path, ConfigPatch::UiFontSize(f32::NAN)).expect("reset nan");
    assert_eq!(load_config_lenient(&commented_path).0.ui_font_size, DEFAULT_UI_FONT_SIZE);

    update_config_in_place(&commented_path, ConfigPatch::UiFontSize(f32::INFINITY))
        .expect("reset inf");
    assert_eq!(load_config_lenient(&commented_path).0.ui_font_size, DEFAULT_UI_FONT_SIZE);

    update_config_in_place(&commented_path, ConfigPatch::UiFontFamily("   ".to_string()))
        .expect("normalize blank family");
    let (blank_reloaded, blank_warns) = load_config_lenient(&commented_path);
    assert!(blank_warns.is_empty(), "normalized blank family should reload cleanly: {blank_warns:?}");
    assert_eq!(blank_reloaded.ui_font_family, default_font_family());
}

#[test]
fn test_theme_sprite_exempts_and_nerd_symbol_boundaries() {
    // 1. no_min_contrast_char covers all new sprite ranges and rejects immediate neighbors
    for range in [
        0x25A0u32..=0x25FF,
        0x2800u32..=0x28FF,
        0xE0A0u32..=0xE0D7,
        0xEE00u32..=0xEE0B,
    ] {
        for cp in range {
            let ch = char::from_u32(cp).expect("valid scalar");
            assert!(
                no_min_contrast_char(ch),
                "expected sprite U+{cp:04X} to be exempt from minimum_contrast"
            );
        }
    }
    for cp in [0x24FFu32, 0x2600, 0x27FF, 0x2900, 0xE09F, 0xE0D8, 0xEDFF, 0xEE0C] {
        let ch = char::from_u32(cp).expect("valid scalar");
        assert!(
            !no_min_contrast_char(ch),
            "expected boundary neighbor U+{cp:04X} NOT to be exempt from minimum_contrast"
        );
    }

    // 2. is_nerd_font_symbol excludes ONLY implemented Sprite Font PUA codepoints across all of U+E000..=U+F8FF
    let is_implemented_sprite_pua = |cp: u32| -> bool {
        matches!(
            cp,
            0xE0A0..=0xE0A3
                | 0xE0B0..=0xE0C8
                | 0xE0CA
                | 0xE0CC..=0xE0D2
                | 0xE0D4
                | 0xE0D6..=0xE0D7
                | 0xEE00..=0xEE0B
        )
    };

    for cp in 0xE000u32..=0xF8FF {
        let ch = char::from_u32(cp).expect("valid BMP PUA scalar");
        let expected_nerd = !is_implemented_sprite_pua(cp);
        assert_eq!(
            is_nerd_font_symbol(ch),
            expected_nerd,
            "U+{cp:04X}: expected is_nerd_font_symbol={expected_nerd}"
        );
    }

    // Explicitly double-check critical boundaries: unassigned holes, E0A4..=E0AF, E0D8..=EDFF, EE0C..=F8FF, astral PUA
    for cp in [
        0xE09Fu32, 0xE0A4, 0xE0AF, 0xE0C9, 0xE0CB, 0xE0D3, 0xE0D5, 0xE0D8, 0xEDFF, 0xEE0C,
        0xF8FF, 0xF0000, 0xFFFFD,
    ] {
        let ch = char::from_u32(cp).expect("valid scalar");
        assert!(
            is_nerd_font_symbol(ch),
            "expected U+{cp:04X} to remain a Nerd Font symbol"
        );
    }
    for cp in [
        0xE0A0u32, 0xE0A3, 0xE0B0, 0xE0BF, 0xE0C0, 0xE0C8, 0xE0CA, 0xE0CC, 0xE0D2, 0xE0D4,
        0xE0D6, 0xE0D7, 0xEE00, 0xEE0B,
    ] {
        let ch = char::from_u32(cp).expect("valid scalar");
        assert!(
            !is_nerd_font_symbol(ch),
            "expected implemented Sprite Font U+{cp:04X} to be excluded from is_nerd_font_symbol"
        );
    }
}

#[test]
fn ssh_hosts_validation_and_lenient_parse_skips_invalid_entries() {
    use dorat_core::config::{
        MAX_SSH_HOST_COMMAND_BYTES, MAX_SSH_HOST_TITLE_CHARS, SshHostConfig,
        SshHostValidationError, validate_and_normalize_ssh_host,
    };

    assert_eq!(
        validate_and_normalize_ssh_host("  Prod API  ", "  ssh prod@example.com  "),
        Ok(SshHostConfig {
            title: "Prod API".to_string(),
            command: "ssh prod@example.com".to_string(),
        })
    );
    assert_eq!(
        validate_and_normalize_ssh_host("   ", "ssh a@b"),
        Err(SshHostValidationError::Empty)
    );
    assert_eq!(
        validate_and_normalize_ssh_host("Prod", "   "),
        Err(SshHostValidationError::Empty)
    );
    assert_eq!(
        validate_and_normalize_ssh_host("Prod\nBad", "ssh a@b"),
        Err(SshHostValidationError::InvalidChars)
    );
    assert_eq!(
        validate_and_normalize_ssh_host("Prod", "ssh a@b\rwhoami"),
        Err(SshHostValidationError::InvalidChars)
    );
    assert_eq!(
        validate_and_normalize_ssh_host("Prod", "ssh a@b\0"),
        Err(SshHostValidationError::InvalidChars)
    );
    let long_title = "a".repeat(MAX_SSH_HOST_TITLE_CHARS + 1);
    assert_eq!(
        validate_and_normalize_ssh_host(&long_title, "ssh a@b"),
        Err(SshHostValidationError::TooLong)
    );
    let long_cmd = "x".repeat(MAX_SSH_HOST_COMMAND_BYTES + 1);
    assert_eq!(
        validate_and_normalize_ssh_host("Prod", &long_cmd),
        Err(SshHostValidationError::TooLong)
    );

    let toml_text = format!(
        r#"
[[ssh_hosts]]
title = "  Prod  "
command = "  ssh root@prod  "

[[ssh_hosts]]
title = ""
command = "ssh bad"

[[ssh_hosts]]
title = "Newline"
command = "ssh a\nid"

[[ssh_hosts]]
title = "{long_title}"
command = "ssh long"

[[ssh_hosts]]
title = "Prod"
command = "ssh root@prod-2"
"#
    );
    let (cfg, warnings) = parse_config_lenient(&toml_text);
    assert_eq!(
        cfg.ssh_hosts,
        vec![
            SshHostConfig {
                title: "Prod".to_string(),
                command: "ssh root@prod".to_string(),
            },
            SshHostConfig {
                title: "Prod".to_string(),
                command: "ssh root@prod-2".to_string(),
            },
        ]
    );
    let keys: Vec<&str> = warnings.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(keys, vec!["ssh_hosts[1]", "ssh_hosts[2]", "ssh_hosts[3]"]);

    let (non_array_cfg, non_array_warns) = parse_config_lenient("ssh_hosts = \"not-an-array\"\n");
    assert!(non_array_cfg.ssh_hosts.is_empty());
    assert!(non_array_warns.iter().any(|w| w.key == "ssh_hosts"));
}

#[test]
fn ssh_hosts_update_in_place_preserves_comments_and_clears_empty() {
    use dorat_core::config::SshHostConfig;

    let tmp = TempDir::new("ssh-hosts");
    let cfg_path = tmp.path().join("config.toml");

    // Materializing defaults never emits [[ssh_hosts]] when empty.
    update_config_in_place_batch(&cfg_path, &Config::default(), &[]).unwrap();
    let initial_raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !initial_raw.contains("ssh_hosts"),
        "empty ssh_hosts must never be materialized:\n{initial_raw}"
    );

    let commented = "# top comment\ntheme = \"dark:Catppuccin Mocha\" # keep me\n";
    fs::write(&cfg_path, commented).unwrap();

    let hosts = vec![
        SshHostConfig {
            title: "Staging".to_string(),
            command: "ssh ubuntu@staging".to_string(),
        },
        SshHostConfig {
            title: "Prod".to_string(),
            command: "ssh -i ~/.ssh/id_ed25519 root@prod".to_string(),
        },
    ];
    update_config_in_place_batch(&cfg_path, &Config::default(), &[ConfigPatch::SshHosts(hosts.clone())])
        .unwrap();
    let written = fs::read_to_string(&cfg_path).unwrap();
    assert!(written.contains("# top comment"));
    assert!(written.contains("# keep me"));
    assert!(written.contains("[[ssh_hosts]]"));

    let (reloaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(reloaded.ssh_hosts, hosts);

    // Clearing ssh_hosts removes the key completely.
    update_config_in_place_batch(&cfg_path, &Config::default(), &[ConfigPatch::SshHosts(vec![])])
        .unwrap();
    let cleared = fs::read_to_string(&cfg_path).unwrap();
    assert!(cleared.contains("# top comment"));
    assert!(!cleared.contains("ssh_hosts"));
    let (reloaded_empty, warns_empty) = load_config_lenient(&cfg_path);
    assert!(warns_empty.is_empty());
    assert!(reloaded_empty.ssh_hosts.is_empty());
}

#[test]
fn test_notifications_and_tasks_config_lenient_parse_and_patch() {
    use dorat_core::config::{NotificationPolicy, TaskFamily};

    let def = Config::default();
    assert_eq!(def.notifications.agent_policy, NotificationPolicy::BlockedOnly);
    assert_eq!(def.notifications.task_policy, NotificationPolicy::BlockedOnly);
    assert!(def.notifications.include_prompt_summary);
    assert!(def.tasks.enabled);
    for fam in TaskFamily::ALL {
        assert!(def.tasks.is_family_enabled(fam));
    }

    let bad_toml = r#"
[notifications]
agent_policy = "invalid_policy"
task_policy = "blocked_and_done"
include_prompt_summary = "nope"

[tasks]
enabled = true
tests = false
infra = "invalid"
"#;
    let (cfg, warnings) = parse_config_lenient(bad_toml);
    assert_eq!(cfg.notifications.agent_policy, NotificationPolicy::BlockedOnly);
    assert_eq!(cfg.notifications.task_policy, NotificationPolicy::BlockedAndDone);
    assert!(cfg.notifications.include_prompt_summary);
    assert!(cfg.tasks.enabled);
    assert!(!cfg.tasks.is_family_enabled(TaskFamily::Tests));
    assert!(cfg.tasks.is_family_enabled(TaskFamily::Infra));
    assert!(warnings.iter().any(|w| w.key == "notifications.agent_policy"));
    assert!(warnings.iter().any(|w| w.key == "notifications.include_prompt_summary"));
    assert!(warnings.iter().any(|w| w.key == "tasks.infra"));

    let tmp = TempDir::new("notify-tasks");
    let cfg_path = tmp.path().join("config.toml");
    fs::write(&cfg_path, "# keep comment\n").unwrap();
    update_config_in_place_batch(
        &cfg_path,
        &Config::default(),
        &[
            ConfigPatch::AgentNotificationPolicy(NotificationPolicy::Off),
            ConfigPatch::TaskNotificationPolicy(NotificationPolicy::BlockedAndDone),
            ConfigPatch::IncludePromptSummary(false),
            ConfigPatch::TaskDetectionEnabled(false),
            ConfigPatch::TaskFamilyEnabled(TaskFamily::Builds, false),
        ],
    )
    .unwrap();
    let raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("# keep comment"));
    let (loaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(loaded.notifications.agent_policy, NotificationPolicy::Off);
    assert_eq!(loaded.notifications.task_policy, NotificationPolicy::BlockedAndDone);
    assert!(!loaded.notifications.include_prompt_summary);
    assert!(!loaded.tasks.enabled);
    assert!(!loaded.tasks.is_family_enabled(TaskFamily::Builds));
    assert!(loaded.tasks.is_family_enabled(TaskFamily::Prompts));
}

#[test]
fn test_confirm_close_tab_config_lenient_and_in_place_patch() {
    use dorat_core::config::ConfirmCloseTabMode;

    assert_eq!(Config::default().confirm_close_tab, ConfirmCloseTabMode::RunningProcess);

    let (never_cfg, w1) = parse_config_lenient("confirm_close_tab = \"never\"\n");
    assert!(w1.is_empty());
    assert_eq!(never_cfg.confirm_close_tab, ConfirmCloseTabMode::Never);

    let (always_cfg, w2) = parse_config_lenient("confirm_close_tab = \"always\"\n");
    assert!(w2.is_empty());
    assert_eq!(always_cfg.confirm_close_tab, ConfirmCloseTabMode::Always);

    let (bogus_cfg, w3) = parse_config_lenient("confirm_close_tab = \"bogus\"\n");
    assert_eq!(bogus_cfg.confirm_close_tab, ConfirmCloseTabMode::RunningProcess);
    assert!(w3.iter().any(|w| w.key == "confirm_close_tab"));

    let tmp = TempDir::new("confirm-close");
    let cfg_path = tmp.path().join("config.toml");
    fs::write(&cfg_path, "# confirm guard\nconfirm_close_tab = \"running_process\" # inline\n").unwrap();
    update_config_in_place_batch(
        &cfg_path,
        &Config::default(),
        &[ConfigPatch::ConfirmCloseTab(ConfirmCloseTabMode::Always)],
    )
    .unwrap();
    let raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("# confirm guard"));
    assert!(raw.contains("# inline"));
    let (loaded, warns) = load_config_lenient(&cfg_path);
    assert!(warns.is_empty());
    assert_eq!(loaded.confirm_close_tab, ConfirmCloseTabMode::Always);
}

#[test]
fn config_lenient_parse_and_in_place_patch_power_cursor_scroll() {
    use dorat_core::config::{CursorBlinkMode, CursorStyleConfig, PowerSavingMode};

    let def = Config::default();
    assert_eq!(def.power_saving_mode, PowerSavingMode::Auto);
    assert_eq!(def.cursor_style, CursorStyleConfig::Block);
    assert_eq!(def.cursor_blink, CursorBlinkMode::Off);
    assert!(def.smooth_scroll);

    let alias_toml = r#"
power_saving_mode = "always"
cursor_style = "block_hollow"
cursor_blink = "breathing"
smooth_scroll = false
"#;
    let (cfg, warns) = parse_config_lenient(alias_toml);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert_eq!(cfg.power_saving_mode, PowerSavingMode::Always);
    assert_eq!(cfg.cursor_style, CursorStyleConfig::Hollow);
    assert_eq!(cfg.cursor_blink, CursorBlinkMode::Breathing);
    assert!(!cfg.smooth_scroll);

    let bad_toml = r#"
power_saving_mode = "turbo"
cursor_style = "triangle"
cursor_blink = "strobe"
smooth_scroll = "yes"
"#;
    let (bad_cfg, bad_warns) = parse_config_lenient(bad_toml);
    assert_eq!(bad_cfg.power_saving_mode, PowerSavingMode::Auto);
    assert_eq!(bad_cfg.cursor_style, CursorStyleConfig::Block);
    assert_eq!(bad_cfg.cursor_blink, CursorBlinkMode::Off);
    assert!(bad_cfg.smooth_scroll);
    assert!(bad_warns.iter().any(|w| w.key == "power_saving_mode"));
    assert!(bad_warns.iter().any(|w| w.key == "cursor_style"));
    assert!(bad_warns.iter().any(|w| w.key == "cursor_blink"));
    assert!(bad_warns.iter().any(|w| w.key == "smooth_scroll"));

    let tmp = TempDir::new("power-cursor-scroll");
    let cfg_path = tmp.path().join("config.toml");
    fs::write(&cfg_path, "# power & cursor\n").unwrap();
    update_config_in_place_batch(
        &cfg_path,
        &Config::default(),
        &[
            ConfigPatch::PowerSavingMode(PowerSavingMode::Off),
            ConfigPatch::CursorStyle(CursorStyleConfig::Bar),
            ConfigPatch::CursorBlink(CursorBlinkMode::Blink),
            ConfigPatch::SmoothScroll(false),
        ],
    )
    .unwrap();
    let raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("# power & cursor"));
    let (reloaded, reload_warns) = load_config_lenient(&cfg_path);
    assert!(reload_warns.is_empty());
    assert_eq!(reloaded.power_saving_mode, PowerSavingMode::Off);
    assert_eq!(reloaded.cursor_style, CursorStyleConfig::Bar);
    assert_eq!(reloaded.cursor_blink, CursorBlinkMode::Blink);
    assert!(!reloaded.smooth_scroll);
}

#[test]
fn test_web_theme_payload_and_protocol_sync() {
    use dorat_core::protocol::{PROTOCOL_VERSION, ServerControl, WireFrame};
    use dorat_core::theme::WebThemePayload;

    let dark = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    let dark_payload = dark.to_web_payload("Catppuccin Mocha");
    assert_eq!(dark_payload.name, "Catppuccin Mocha");
    assert!(dark_payload.is_dark);
    assert!(dark_payload.background.starts_with('#'));
    assert_eq!(dark_payload.background.len(), 7);
    assert_eq!(dark_payload.background, dark_payload.background.to_lowercase());
    assert_eq!(dark_payload.foreground, dark_payload.foreground.to_lowercase());
    assert_eq!(dark_payload.cursor, dark_payload.cursor.to_lowercase());
    assert_eq!(dark_payload.cursor_text, dark_payload.cursor_text.to_lowercase());
    assert_eq!(dark_payload.selection_bg, dark_payload.selection_bg.to_lowercase());
    assert_eq!(dark_payload.selection_fg, dark_payload.selection_fg.to_lowercase());
    assert_eq!(dark_payload.palette.len(), 16);
    for entry in &dark_payload.palette {
        assert!(entry.starts_with('#') && entry.len() == 7);
        assert_eq!(entry, &entry.to_lowercase());
    }

    let light = resolve_theme_spec("Catppuccin Latte", false, &[]);
    let light_payload = light.to_web_payload("Catppuccin Latte");
    assert_eq!(light_payload.name, "Catppuccin Latte");
    assert!(!light_payload.is_dark);

    // JSON round-trip of WebThemePayload
    let json = serde_json::to_string(&dark_payload).unwrap();
    let back: WebThemePayload = serde_json::from_str(&json).unwrap();
    assert_eq!(back, dark_payload);

    // Welcome with theme serializes and round-trips cleanly
    let welcome = ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: "vt-test".to_string(),
        server_version: "0.1.7".to_string(),
        server_pid: 123,
        server_instance_id: "inst-1".to_string(),
        resize_pull_scrollback: true,
        scrollback_max_bytes: 1024,
        continuation_max_bytes: 512,
        is_local: false,
        conpty_fallback: false,
        client_id: 9,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: Some("linux".to_string()),
        max_attachment_bytes: None,
        theme: Some(dark_payload.clone()),
        host_config: None,
    };
    let frame = WireFrame::server_control(&welcome).unwrap();
    assert_eq!(frame.parse_server_control().unwrap(), Some(welcome));

    // Welcome with theme: None omits the `theme` field for backwards compatibility
    let welcome_no_theme = ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: "vt-test".to_string(),
        server_version: "0.1.7".to_string(),
        server_pid: 123,
        server_instance_id: "inst-1".to_string(),
        resize_pull_scrollback: true,
        scrollback_max_bytes: 1024,
        continuation_max_bytes: 512,
        is_local: false,
        conpty_fallback: false,
        client_id: 9,
        search_url_template: None,
        auto_attached_tab_id: None,
        server_os: None,
        max_attachment_bytes: None,
        theme: None,
        host_config: None,
    };
    let raw_json = serde_json::to_string(&welcome_no_theme).unwrap();
    assert!(!raw_json.contains("\"theme\""));

    // ThemeChanged round-trips cleanly
    let changed = ServerControl::ThemeChanged {
        theme: light_payload,
    };
    let changed_frame = WireFrame::server_control(&changed).unwrap();
    assert_eq!(changed_frame.parse_server_control().unwrap(), Some(changed));
}

#[test]
fn test_macos_option_as_alt_config_bool_string_canonical_write_and_local_only() {
    use dorat_core::config::MacosOptionAsAlt;
    use dorat_core::protocol::RemoteHostConfig;

    assert_eq!(Config::default().macos_option_as_alt, MacosOptionAsAlt::Left);

    for (raw_val, expected) in [
        ("false", MacosOptionAsAlt::False),
        ("true", MacosOptionAsAlt::True),
        ("\"false\"", MacosOptionAsAlt::False),
        ("\"true\"", MacosOptionAsAlt::True),
        ("\"left\"", MacosOptionAsAlt::Left),
        ("\"right\"", MacosOptionAsAlt::Right),
    ] {
        let toml_src = format!("macos_option_as_alt = {raw_val}\n");
        let (cfg, warns) = parse_config_lenient(&toml_src);
        assert!(warns.is_empty(), "val={raw_val} warns={warns:?}");
        assert_eq!(cfg.macos_option_as_alt, expected, "lenient val={raw_val}");

        let serde_cfg: Config = toml::from_str(&toml_src).expect("serde Config");
        assert_eq!(
            serde_cfg.macos_option_as_alt, expected,
            "serde val={raw_val}"
        );
    }

    let (bad_cfg, bad_warns) = parse_config_lenient("macos_option_as_alt = \"both\"\n");
    assert_eq!(bad_cfg.macos_option_as_alt, MacosOptionAsAlt::Left);
    assert!(bad_warns.iter().any(|w| w.key == "macos_option_as_alt"));

    let serialized = toml::to_string(&Config {
        macos_option_as_alt: MacosOptionAsAlt::Right,
        ..Config::default()
    })
    .unwrap();
    assert!(serialized.contains("macos_option_as_alt = \"right\""));

    let tmp = TempDir::new("macos-opt-alt");
    let cfg_path = tmp.path().join("config.toml");
    update_config_in_place_batch(&cfg_path, &Config::default(), &[]).unwrap();
    let written = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        written.contains("macos_option_as_alt = \"left\""),
        "expected canonical string default in:\n{written}"
    );

    // Existing TOML boolean macos_option_as_alt is normalized to canonical string on in-place save.
    let bool_path = tmp.path().join("bool-opt.toml");
    fs::write(&bool_path, "macos_option_as_alt = true\n").unwrap();
    update_config_in_place_batch(&bool_path, &Config::default(), &[]).unwrap();
    let normalized = fs::read_to_string(&bool_path).unwrap();
    assert!(
        normalized.contains("macos_option_as_alt = \"true\""),
        "expected boolean normalized to string in:\n{normalized}"
    );
    let bool_false_path = tmp.path().join("bool-opt-false.toml");
    fs::write(&bool_false_path, "macos_option_as_alt = false\n").unwrap();
    update_config_in_place_batch(&bool_false_path, &Config::default(), &[]).unwrap();
    let normalized_false = fs::read_to_string(&bool_false_path).unwrap();
    assert!(
        normalized_false.contains("macos_option_as_alt = \"false\""),
        "expected boolean false normalized to string in:\n{normalized_false}"
    );

    // Must not belong to RemoteHostConfig.
    let host_json = serde_json::to_string(&RemoteHostConfig::default()).unwrap();
    assert!(!host_json.contains("macos_option_as_alt"));
}
