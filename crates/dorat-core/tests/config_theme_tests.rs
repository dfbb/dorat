use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::Rgb;
use dorat_core::builtin_themes::BUILTIN_THEMES;
use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, RemoteConfig, default_config_path, load_config_lenient,
    update_config_in_place,
};
use dorat_core::theme::{
    SelectionColor, ThemeError, derive_chrome_palette, ghostty_default_palette_256,
    list_available_themes, parse_ghostty_theme, resolve_theme_spec, wcag_contrast, wcag_luminance,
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

    // 4. All 14 built-in themes parse cleanly and satisfy WCAG contrast >= 4.5 for derived chrome.
    assert_eq!(BUILTIN_THEMES.len(), 14);
    let expected_builtins = [
        "Catppuccin Mocha",
        "Catppuccin Latte",
        "TokyoNight",
        "TokyoNight Day",
        "Dracula",
        "Gruvbox Dark",
        "Gruvbox Light",
        "Nord",
        "One Half Dark",
        "Rose Pine",
        "Rose Pine Dawn",
        "Solarized Dark",
        "Solarized Light",
        "Kanagawa Wave",
    ];
    for name in expected_builtins {
        let theme = resolve_theme_spec(name, true, &[]);
        assert_eq!(theme.name, name, "built-in theme '{name}' failed to resolve");
        let chrome = derive_chrome_palette(&theme);
        let cr_bar_fg = wcag_contrast(chrome.bar_bg, chrome.fg);
        let cr_pop_fg = wcag_contrast(chrome.popover_bg, chrome.fg);
        let cr_tab_fg = wcag_contrast(chrome.tab_active_bg, chrome.fg);
        assert!(
            cr_bar_fg >= 4.5,
            "theme '{name}' bar_bg/fg contrast {cr_bar_fg:.2} < 4.5"
        );
        assert!(
            cr_pop_fg >= 4.5,
            "theme '{name}' popover_bg/fg contrast {cr_pop_fg:.2} < 4.5"
        );
        assert!(
            cr_tab_fg >= 4.5,
            "theme '{name}' tab_active_bg/fg contrast {cr_tab_fg:.2} < 4.5"
        );
    }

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

    // list_available_themes includes all 14 built-ins + custom dir entries, excludes dotfiles, deduplicated & sorted.
    let avail = list_available_themes(std::slice::from_ref(&custom_dir));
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
    use dorat_core::config::{parse_config_lenient, update_config_in_place_batch};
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
