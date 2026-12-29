use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::Rgb;
use crate::builtin_themes::{
    DEFAULT_DARK_THEME_NAME, DEFAULT_LIGHT_THEME_NAME, builtin_theme, builtin_theme_names,
};

/// Ghostty default background (`#282C34`) when omitted in a theme file.
const GHOSTTY_DEFAULT_BG: Rgb = Rgb::new(0x28, 0x2C, 0x34);
/// Ghostty default foreground (`#FFFFFF`) when omitted in a theme file.
const GHOSTTY_DEFAULT_FG: Rgb = Rgb::new(0xFF, 0xFF, 0xFF);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SelectionColor {
    #[default]
    Default,
    CellForeground,
    CellBackground,
    Rgb(Rgb),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhosttyTheme {
    pub name: String,
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor_color: Option<Rgb>,
    pub cursor_text: Option<Rgb>,
    pub selection_background: SelectionColor,
    pub selection_foreground: SelectionColor,
    pub palette: [Rgb; 256],
}

impl GhosttyTheme {
    /// Determines whether this theme has a dark background using BT.601 perceived luma.
    pub fn is_dark(&self) -> bool {
        is_dark_rgb(self.background)
    }

    /// Converts this resolved theme into a JSON-serializable web terminal payload.
    ///
    /// Formats all colors as lowercase `#rrggbb` and computes `is_dark` from
    /// `self.background` using BT.709 relative luminance
    /// (`0.2126 * r + 0.7152 * g + 0.0722 * b < 128.0`).
    pub fn to_web_payload(&self, name: &str) -> WebThemePayload {
        let bg = self.background;
        let fg = self.foreground;
        let cursor = self.cursor_color.unwrap_or(fg);
        let cursor_text = self.cursor_text.unwrap_or(bg);
        let selection_bg = match self.selection_background {
            SelectionColor::Rgb(c) => c,
            SelectionColor::CellForeground => fg,
            SelectionColor::CellBackground => bg,
            SelectionColor::Default => blend_rgb(bg, fg, 0.25),
        };
        let selection_fg = match self.selection_foreground {
            SelectionColor::Rgb(c) => c,
            SelectionColor::CellForeground => fg,
            SelectionColor::CellBackground => bg,
            SelectionColor::Default => fg,
        };
        let is_dark =
            0.2126 * f64::from(bg.r) + 0.7152 * f64::from(bg.g) + 0.0722 * f64::from(bg.b) < 128.0;
        WebThemePayload {
            name: name.to_string(),
            is_dark,
            background: rgb_to_hex(bg),
            foreground: rgb_to_hex(fg),
            cursor: rgb_to_hex(cursor),
            cursor_text: rgb_to_hex(cursor_text),
            selection_bg: rgb_to_hex(selection_bg),
            selection_fg: rgb_to_hex(selection_fg),
            palette: std::array::from_fn(|i| rgb_to_hex(self.palette[i])),
        }
    }
}

/// JSON-serializable terminal theme payload synced to remote web clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebThemePayload {
    pub name: String,
    pub is_dark: bool,
    pub background: String,
    pub foreground: String,
    pub cursor: String,
    pub cursor_text: String,
    pub selection_bg: String,
    pub selection_fg: String,
    pub palette: [String; 16],
}

fn rgb_to_hex(rgb: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromePalette {
    pub bar_bg: Rgb,
    pub tab_active_bg: Rgb,
    pub tab_hover_bg: Rgb,
    pub fg: Rgb,
    pub fg_muted: Rgb,
    pub border: Rgb,
    pub popover_bg: Rgb,
    pub accent: Rgb,
    pub danger: Rgb,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ThemeError {
    #[error("line {line}: invalid theme syntax: {detail}")]
    InvalidLine { line: usize, detail: String },
    #[error("line {line}: invalid color '{value}' for key '{key}'")]
    InvalidColor {
        line: usize,
        key: String,
        value: String,
    },
    #[error("line {line}: invalid palette entry '{value}'")]
    InvalidPalette { line: usize, value: String },
}

/// Returns Ghostty's exact default 256-color palette matching
/// `3rd/ghostty/src/terminal/color.zig`.
pub fn ghostty_default_palette_256() -> [Rgb; 256] {
    let mut palette = [Rgb::new(0, 0, 0); 256];

    // Named 16 colors from color.zig Name.default()
    const BASE16: [Rgb; 16] = [
        Rgb::new(0x1D, 0x1F, 0x21), // 0: black
        Rgb::new(0xCC, 0x66, 0x66), // 1: red
        Rgb::new(0xB5, 0xBD, 0x68), // 2: green
        Rgb::new(0xF0, 0xC6, 0x74), // 3: yellow
        Rgb::new(0x81, 0xA2, 0xBE), // 4: blue
        Rgb::new(0xB2, 0x94, 0xBB), // 5: magenta
        Rgb::new(0x8A, 0xBE, 0xB7), // 6: cyan
        Rgb::new(0xC5, 0xC8, 0xC6), // 7: white
        Rgb::new(0x66, 0x66, 0x66), // 8: bright_black
        Rgb::new(0xD5, 0x4E, 0x53), // 9: bright_red
        Rgb::new(0xB9, 0xCA, 0x4A), // 10: bright_green
        Rgb::new(0xE7, 0xC5, 0x47), // 11: bright_yellow
        Rgb::new(0x7A, 0xA6, 0xDA), // 12: bright_blue
        Rgb::new(0xC3, 0x97, 0xD8), // 13: bright_magenta
        Rgb::new(0x70, 0xC0, 0xB1), // 14: bright_cyan
        Rgb::new(0xEA, 0xEA, 0xEA), // 15: bright_white
    ];
    palette[..16].copy_from_slice(&BASE16);

    // 6x6x6 color cube (indices 16..=231)
    let mut idx = 16usize;
    for r in 0..6u8 {
        for g in 0..6u8 {
            for b in 0..6u8 {
                palette[idx] = Rgb::new(
                    if r == 0 { 0 } else { r * 40 + 55 },
                    if g == 0 { 0 } else { g * 40 + 55 },
                    if b == 0 { 0 } else { b * 40 + 55 },
                );
                idx += 1;
            }
        }
    }

    // 24-step grayscale ramp (indices 232..=255)
    for step in 0..24u8 {
        let v = step * 10 + 8;
        palette[232 + step as usize] = Rgb::new(v, v, v);
    }

    palette
}

/// Computes W3C WCAG 2.0 relative luminance in `[0.0, 1.0]` using exact sRGB
/// linearization (`<= 0.03928` linear segment + 2.4 gamma), matching Ghostty's
/// `color.zig`.
pub fn wcag_luminance(rgb: Rgb) -> f64 {
    let r = component_luminance(rgb.r);
    let g = component_luminance(rgb.g);
    let b = component_luminance(rgb.b);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

static SRGB_TO_LINEAR_F64_LUT: OnceLock<[f64; 256]> = OnceLock::new();

fn component_luminance(c: u8) -> f64 {
    let lut = SRGB_TO_LINEAR_F64_LUT.get_or_init(|| {
        std::array::from_fn(|idx| {
            let normalized = idx as f64 / 255.0;
            if normalized <= 0.03928 {
                normalized / 12.92
            } else {
                ((normalized + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    lut[usize::from(c)]
}

/// Computes WCAG 2.0 contrast ratio in `[1.0, 21.0]`.
pub fn wcag_contrast(a: Rgb, b: Rgb) -> f64 {
    let la = wcag_luminance(a);
    let lb = wcag_luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Ensures `fg` meets at least `min_contrast` WCAG 2.0 contrast ratio against `bg`.
///
/// Matches Ghostty's `minimum-contrast` behavior:
/// - Values `<= 1.0` (or non-finite) return `fg` unchanged on a zero-cost fast path.
/// - Colors that already satisfy `wcag_contrast(fg, bg) >= min_contrast` are preserved.
/// - Otherwise selects pure white if it yields strictly higher contrast against `bg`
///   than pure black, else pure black.
pub fn ensure_minimum_contrast(fg: Rgb, bg: Rgb, min_contrast: f32) -> Rgb {
    if !min_contrast.is_finite() || min_contrast <= 1.0 {
        return fg;
    }
    if wcag_contrast(fg, bg) >= f64::from(min_contrast) {
        return fg;
    }
    let white = Rgb::new(255, 255, 255);
    let black = Rgb::new(0, 0, 0);
    if wcag_contrast(white, bg) > wcag_contrast(black, bg) {
        white
    } else {
        black
    }
}

/// Returns `true` for terminal graphics characters that are exempt from
/// `minimum_contrast` adjustment (matching Ghostty's `noMinContrast` and Dorat's
/// procedural Sprite Font blocks):
/// - Box Drawing (`U+2500..=U+257F`)
/// - Block Elements (`U+2580..=U+259F`)
/// - Geometric Shapes (`U+25A0..=U+25FF`)
/// - Braille Patterns (`U+2800..=U+28FF`)
/// - Powerline & Powerline Extra (`U+E0A0..=U+E0D7`)
/// - FiraCode / Nerd Font Progress Bars & Spinners (`U+EE00..=U+EE0B`)
/// - Symbols for Legacy Computing (`U+1FB00..=U+1FBFF`)
/// - Symbols for Legacy Computing Supplement (`U+1CC00..=U+1CEBF`)
pub fn no_min_contrast_char(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x2500..=0x257F
            | 0x2580..=0x259F
            | 0x25A0..=0x25FF
            | 0x2800..=0x28FF
            | 0xE0A0..=0xE0D7
            | 0xEE00..=0xEE0B
            | 0x1FB00..=0x1FBFF
            | 0x1CC00..=0x1CEBF
    )
}

/// Returns `true` for Nerd Font PUA and IEC power symbol codepoints that should
/// prefer a system-installed `Symbols Nerd Font Mono` / `Symbols Nerd Font`
/// fallback face when missing from the primary font.
///
/// Explicitly excludes ONLY the implemented procedural Sprite Font PUA codepoints:
/// `U+E0A0..=U+E0A3`, `U+E0B0..=U+E0C8`, `U+E0CA`, `U+E0CC..=U+E0D2`, `U+E0D4`,
/// `U+E0D6..=U+E0D7`, and `U+EE00..=U+EE0B`, while keeping `U+E0A4..=U+E0AF`,
/// unassigned holes (`U+E0C9`, `U+E0CB`, `U+E0D3`, `U+E0D5`), and all other PUA
/// ranges as Nerd Font symbols.
pub fn is_nerd_font_symbol(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0xE000..=0xE09F
            | 0xE0A4..=0xE0AF
            | 0xE0C9
            | 0xE0CB
            | 0xE0D3
            | 0xE0D5
            | 0xE0D8..=0xEDFF
            | 0xEE0C..=0xF8FF
            | 0xF0000..=0xFFFFD
            | 0x23FB..=0x23FE
            | 0x2B58
    )
}

/// Parses a Ghostty-format theme document (`key = value`, `#` full-line comments).
pub fn parse_ghostty_theme(name: &str, text: &str) -> Result<GhosttyTheme, ThemeError> {
    let mut theme = GhosttyTheme {
        name: name.to_string(),
        background: GHOSTTY_DEFAULT_BG,
        foreground: GHOSTTY_DEFAULT_FG,
        cursor_color: None,
        cursor_text: None,
        selection_background: SelectionColor::Default,
        selection_foreground: SelectionColor::Default,
        palette: ghostty_default_palette_256(),
    };

    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(ThemeError::InvalidLine {
                line: line_no,
                detail: "expected 'key = value'".to_string(),
            });
        };

        let key = raw_key.trim();
        let val = strip_matching_quotes(raw_val.trim());

        match key {
            "background" => {
                if val.is_empty() {
                    theme.background = GHOSTTY_DEFAULT_BG;
                } else {
                    theme.background =
                        parse_color(val).ok_or_else(|| ThemeError::InvalidColor {
                            line: line_no,
                            key: key.to_string(),
                            value: val.to_string(),
                        })?;
                }
            }
            "foreground" => {
                if val.is_empty() {
                    theme.foreground = GHOSTTY_DEFAULT_FG;
                } else {
                    theme.foreground =
                        parse_color(val).ok_or_else(|| ThemeError::InvalidColor {
                            line: line_no,
                            key: key.to_string(),
                            value: val.to_string(),
                        })?;
                }
            }
            "cursor-color" => {
                theme.cursor_color = parse_optional_cursor_color(val, line_no, key)?;
            }
            "cursor-text" => {
                theme.cursor_text = parse_optional_cursor_color(val, line_no, key)?;
            }
            "selection-background" => {
                theme.selection_background = parse_selection_color(val, line_no, key)?;
            }
            "selection-foreground" => {
                theme.selection_foreground = parse_selection_color(val, line_no, key)?;
            }
            "palette" => {
                if val.is_empty() {
                    theme.palette = ghostty_default_palette_256();
                } else {
                    let (pal_idx, rgb) =
                        parse_palette_entry(val).ok_or_else(|| ThemeError::InvalidPalette {
                            line: line_no,
                            value: val.to_string(),
                        })?;
                    theme.palette[usize::from(pal_idx)] = rgb;
                }
            }
            // Ghostty theme files may include non-palette Ghostty config keys; ignore cleanly.
            _ => {}
        }
    }

    Ok(theme)
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_optional_cursor_color(
    val: &str,
    line: usize,
    key: &str,
) -> Result<Option<Rgb>, ThemeError> {
    if val.is_empty()
        || val.eq_ignore_ascii_case("cell-foreground")
        || val.eq_ignore_ascii_case("cell-background")
    {
        return Ok(None);
    }
    parse_color(val)
        .map(Some)
        .ok_or_else(|| ThemeError::InvalidColor {
            line,
            key: key.to_string(),
            value: val.to_string(),
        })
}

fn parse_selection_color(
    val: &str,
    line: usize,
    key: &str,
) -> Result<SelectionColor, ThemeError> {
    if val.is_empty() {
        return Ok(SelectionColor::Default);
    }
    if val.eq_ignore_ascii_case("cell-foreground") {
        return Ok(SelectionColor::CellForeground);
    }
    if val.eq_ignore_ascii_case("cell-background") {
        return Ok(SelectionColor::CellBackground);
    }
    parse_color(val)
        .map(SelectionColor::Rgb)
        .ok_or_else(|| ThemeError::InvalidColor {
            line,
            key: key.to_string(),
            value: val.to_string(),
        })
}

fn parse_palette_entry(val: &str) -> Option<(u8, Rgb)> {
    let (raw_idx, raw_color) = val.split_once('=')?;
    let idx = parse_u8_base0(raw_idx.trim())?;
    let color = parse_color(raw_color)?;
    Some((idx, color))
}

fn parse_u8_base0(s: &str) -> Option<u8> {
    if s.is_empty() || s.contains('_') {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16).ok()
    } else if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        u8::from_str_radix(oct, 8).ok()
    } else if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        u8::from_str_radix(bin, 2).ok()
    } else {
        s.parse::<u8>().ok()
    }
}

/// Parses a Ghostty-compatible color string:
/// - `#rgb`, `#rrggbb`, `#rrrgggbbb`, `#rrrrggggbbbb`
/// - X11 color names (case-insensitive, spaces ignored, plus `gray0..100` / `grey0..100`)
/// - bare `rgb` or `rrggbb`
/// - `rgb:h/h/h` and `rgbi:f/f/f`
pub fn parse_color(value: &str) -> Option<Rgb> {
    let input = value.trim_matches([' ', '\t']);
    if input.is_empty() {
        return None;
    }

    if let Some(hex) = input.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            3 => Some(Rgb::new(
                parse_hex_channel(&hex[0..1])?,
                parse_hex_channel(&hex[1..2])?,
                parse_hex_channel(&hex[2..3])?,
            )),
            6 => Some(Rgb::new(
                parse_hex_channel(&hex[0..2])?,
                parse_hex_channel(&hex[2..4])?,
                parse_hex_channel(&hex[4..6])?,
            )),
            9 => Some(Rgb::new(
                parse_hex_channel(&hex[0..3])?,
                parse_hex_channel(&hex[3..6])?,
                parse_hex_channel(&hex[6..9])?,
            )),
            12 => Some(Rgb::new(
                parse_hex_channel(&hex[0..4])?,
                parse_hex_channel(&hex[4..8])?,
                parse_hex_channel(&hex[8..12])?,
            )),
            _ => None,
        };
    }

    if let Some(rgb) = lookup_x11_color(input) {
        return Some(rgb);
    }

    if input.is_ascii() {
        match input.len() {
            3 => {
                if let (Some(r), Some(g), Some(b)) = (
                    parse_hex_channel(&input[0..1]),
                    parse_hex_channel(&input[1..2]),
                    parse_hex_channel(&input[2..3]),
                ) {
                    return Some(Rgb::new(r, g, b));
                }
            }
            6 => {
                if let (Some(r), Some(g), Some(b)) = (
                    parse_hex_channel(&input[0..2]),
                    parse_hex_channel(&input[2..4]),
                    parse_hex_channel(&input[4..6]),
                ) {
                    return Some(Rgb::new(r, g, b));
                }
            }
            _ => {}
        }
    }

    if let Some(rest) = input.strip_prefix("rgb:") {
        let mut parts = rest.split('/');
        let r = parse_hex_channel(parts.next()?)?;
        let g = parse_hex_channel(parts.next()?)?;
        let b = parse_hex_channel(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        return Some(Rgb::new(r, g, b));
    }

    if let Some(rest) = input.strip_prefix("rgbi:") {
        let mut parts = rest.split('/');
        let r = parse_intensity_channel(parts.next()?)?;
        let g = parse_intensity_channel(parts.next()?)?;
        let b = parse_intensity_channel(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        return Some(Rgb::new(r, g, b));
    }

    None
}

fn parse_hex_channel(s: &str) -> Option<u8> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(s, 16).ok()?;
    let divisor = match s.len() {
        1 => 0xF,
        2 => 0xFF,
        3 => 0xFFF,
        4 => 0xFFFF,
        _ => return None,
    };
    Some(((val * 255) / divisor) as u8)
}

fn parse_intensity_channel(s: &str) -> Option<u8> {
    if s.is_empty() {
        return None;
    }
    let f: f64 = s.parse().ok()?;
    if !f.is_finite() || !(0.0..=1.0).contains(&f) {
        return None;
    }
    Some((f * 255.0).clamp(0.0, 255.0) as u8)
}

/// Resolves a theme specification (either a single theme name/path or `light:<a>,dark:<b>`)
/// using the exact lookup priority:
/// 1. Absolute path
/// 2. `extra_dirs`
/// 3. `config_dir()/themes`
/// 4. `$XDG_CONFIG_HOME/ghostty/themes`
/// 5. `~/.config/ghostty/themes`
/// 6. macOS Ghostty theme paths (on macOS)
/// 7. 14 built-in themes
/// 8. Default fallback (`Catppuccin Mocha` for dark, `Catppuccin Latte` for light)
pub fn resolve_theme_spec(spec: &str, is_dark: bool, extra_dirs: &[PathBuf]) -> GhosttyTheme {
    let selected = select_theme_from_spec(spec, is_dark);

    if !selected.is_empty() {
        let candidate_path = Path::new(selected);
        if candidate_path.is_absolute() {
            if let Some(theme) = load_theme_file(candidate_path, None) {
                return theme;
            }
        } else {
            // Only scan theme directories when the theme name is a single safe path component.
            if is_safe_theme_name(selected) {
                for dir in theme_search_dirs(extra_dirs) {
                    let path = dir.join(selected);
                    if let Some(theme) = load_theme_file(&path, Some(selected)) {
                        return theme;
                    }
                }
            }

            if let Some(theme) = builtin_theme(selected) {
                return theme;
            }
        }
    }

    default_fallback_theme(is_dark)
}

/// Resolves a theme specification strictly, returning an error if a non-empty theme path or
/// name cannot be found, read, or parsed (used by explicit `ReloadConfig`).
pub fn try_resolve_theme_spec(
    spec: &str,
    is_dark: bool,
    extra_dirs: &[PathBuf],
) -> Result<GhosttyTheme, String> {
    let selected = select_theme_from_spec(spec, is_dark);
    if selected.is_empty() {
        return Ok(default_fallback_theme(is_dark));
    }
    let candidate_path = Path::new(selected);
    if candidate_path.is_absolute() {
        let content = fs::read_to_string(candidate_path)
            .map_err(|e| format!("failed to read theme {selected}: {e}"))?;
        let name = candidate_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| selected.to_string());
        return parse_ghostty_theme(&name, &content)
            .map_err(|e| format!("failed to parse theme {selected}: {e}"));
    }
    if is_safe_theme_name(selected) {
        for dir in theme_search_dirs(extra_dirs) {
            let path = dir.join(selected);
            if path.is_file() {
                let content = fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read theme {selected}: {e}"))?;
                return parse_ghostty_theme(selected, &content)
                    .map_err(|e| format!("failed to parse theme {selected}: {e}"));
            }
        }
    }
    builtin_theme(selected).ok_or_else(|| format!("theme not found: {selected}"))
}

/// Lists all discoverable theme names across `extra_dirs`, user/Ghostty theme directories,
/// and all built-in Ghostty themes (sorted and deduplicated).
pub fn list_available_themes(extra_dirs: &[PathBuf]) -> Vec<String> {
    let mut names = BTreeSet::new();

    for name in builtin_theme_names() {
        names.insert(name.to_string());
    }

    for dir in theme_search_dirs(extra_dirs) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if file_name.is_empty() || file_name.starts_with('.') {
                continue;
            }
            names.insert(file_name);
        }
    }

    names.into_iter().collect()
}

/// Resolves a batch of theme names in O(dirs + names) time by scanning filesystem search
/// directories once instead of probing disk per theme. Returns `(resolved_theme, is_disk_theme)`.
pub fn resolve_themes_batch(
    names: &[String],
    extra_dirs: &[PathBuf],
) -> Vec<(GhosttyTheme, bool)> {
    let mut disk_paths: HashMap<String, PathBuf> = HashMap::new();
    for dir in theme_search_dirs(extra_dirs) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if file_name.is_empty() || file_name.starts_with('.') {
                continue;
            }
            // Earlier search directories take precedence, matching `resolve_theme_spec`.
            disk_paths.entry(file_name).or_insert(path);
        }
    }

    names
        .iter()
        .map(|name| {
            let selected = select_theme_from_spec(name, true);
            if !selected.is_empty() {
                let candidate_path = Path::new(selected);
                if candidate_path.is_absolute() {
                    if let Some(theme) = load_theme_file(candidate_path, None) {
                        return (theme, true);
                    }
                } else {
                    if is_safe_theme_name(selected)
                        && let Some(path) = disk_paths.get(selected)
                        && let Some(theme) = load_theme_file(path, Some(selected))
                    {
                        return (theme, true);
                    }
                    if let Some(theme) = builtin_theme(selected) {
                        return (theme, false);
                    }
                }
            }
            (default_fallback_theme(true), false)
        })
        .collect()
}

fn select_theme_from_spec(spec: &str, is_dark: bool) -> &str {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return "";
    }

    // Check if this is a light:/dark: pair specification.
    // On Windows, a drive letter like "C:\..." has ':' at index 1 and is not a light/dark pair.
    let mut light: Option<&str> = None;
    let mut dark: Option<&str> = None;
    let mut all_prefixed = true;

    for part in trimmed.split(',') {
        let p = part.trim();
        if let Some(v) = strip_ascii_prefix(p, "light:") {
            light = Some(v.trim());
        } else if let Some(v) = strip_ascii_prefix(p, "dark:") {
            dark = Some(v.trim());
        } else {
            all_prefixed = false;
            break;
        }
    }

    if all_prefixed && (light.is_some() || dark.is_some()) {
        if is_dark {
            return dark.or(light).unwrap_or("");
        } else {
            return light.or(dark).unwrap_or("");
        }
    }

    trimmed
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn is_safe_theme_name(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn load_theme_file(path: &Path, explicit_name: Option<&str>) -> Option<GhosttyTheme> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let name = explicit_name
        .map(str::to_string)
        .or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    parse_ghostty_theme(&name, &content).ok()
}

/// External filesystem paths associated with a theme specification for hot-reload watching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemeWatchTargets {
    /// Standard/extra theme search directories that currently exist on disk.
    pub search_dirs: Vec<PathBuf>,
    /// Specific external theme files referenced by `spec` (light or dark branch) that exist on disk.
    pub theme_files: Vec<PathBuf>,
    /// Parent directories of absolute-path themes referenced by `spec` that exist on disk.
    pub absolute_file_parents: Vec<PathBuf>,
    /// Basenames of absolute-path themes referenced by `spec`.
    pub absolute_file_names: Vec<OsString>,
}

/// Resolves all existing external theme directories and files associated with `spec`
/// across both light and dark branches for hot-reload file watching.
pub fn resolve_theme_watch_targets(spec: &str, extra_dirs: &[PathBuf]) -> ThemeWatchTargets {
    let mut targets = ThemeWatchTargets::default();
    let all_dirs = theme_search_dirs(extra_dirs);

    for dir in &all_dirs {
        if dir.is_dir() {
            push_unique_dir(&mut targets.search_dirs, dir.clone());
        }
    }

    let mut selected_entries = Vec::new();
    for is_dark in [false, true] {
        let sel = select_theme_from_spec(spec, is_dark);
        if !sel.is_empty() && !selected_entries.contains(&sel) {
            selected_entries.push(sel);
        }
    }

    for selected in selected_entries {
        let candidate_path = Path::new(selected);
        if candidate_path.is_absolute() {
            if candidate_path.is_file() {
                push_unique_dir(&mut targets.theme_files, candidate_path.to_path_buf());
            }
            if let Some(parent) = candidate_path.parent()
                && !parent.as_os_str().is_empty()
                && parent.is_dir()
            {
                push_unique_dir(&mut targets.absolute_file_parents, parent.to_path_buf());
            }
            if let Some(fname) = candidate_path.file_name()
                && !targets.absolute_file_names.iter().any(|n| n == fname)
            {
                targets.absolute_file_names.push(fname.to_os_string());
            }
        } else if is_safe_theme_name(selected) {
            for dir in &all_dirs {
                let path = dir.join(selected);
                if path.is_file() {
                    push_unique_dir(&mut targets.theme_files, path);
                }
            }
        }
    }

    targets
}

/// Returns ordered directories searched when resolving a named Ghostty theme.
pub fn theme_search_dirs(extra_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    for dir in extra_dirs {
        push_unique_dir(&mut dirs, dir.clone());
    }

    // dorat user themes directory
    push_unique_dir(&mut dirs, crate::config_dir().join("themes"));

    // $XDG_CONFIG_HOME/ghostty/themes
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            push_unique_dir(&mut dirs, PathBuf::from(trimmed).join("ghostty").join("themes"));
        }
    }

    // ~/.config/ghostty/themes
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            push_unique_dir(
                &mut dirs,
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("ghostty")
                    .join("themes"),
            );

            #[cfg(target_os = "macos")]
            {
                push_unique_dir(
                    &mut dirs,
                    PathBuf::from(trimmed)
                        .join("Library")
                        .join("Application Support")
                        .join("com.mitchellh.ghostty")
                        .join("themes"),
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                push_unique_dir(
                    &mut dirs,
                    PathBuf::from(trimmed)
                        .join(".config")
                        .join("ghostty")
                        .join("themes"),
                );
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                push_unique_dir(
                    &mut dirs,
                    PathBuf::from(trimmed).join("ghostty").join("themes"),
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        push_unique_dir(
            &mut dirs,
            PathBuf::from("/Applications/Ghostty.app/Contents/Resources/ghostty/themes"),
        );
    }

    dirs
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

fn default_fallback_theme(is_dark: bool) -> GhosttyTheme {
    let name = if is_dark {
        DEFAULT_DARK_THEME_NAME
    } else {
        DEFAULT_LIGHT_THEME_NAME
    };
    builtin_theme(name).unwrap_or_else(|| GhosttyTheme {
        name: name.to_string(),
        background: GHOSTTY_DEFAULT_BG,
        foreground: GHOSTTY_DEFAULT_FG,
        cursor_color: None,
        cursor_text: None,
        selection_background: SelectionColor::Default,
        selection_foreground: SelectionColor::Default,
        palette: ghostty_default_palette_256(),
    })
}

/// Derives a coordinated, high-contrast chrome palette from `theme`.
///
/// Follows `3rd/tildaz/src/chrome_palette.zig`'s contrast-preserving linear-light
/// anchor transform (`C = k * bg + A` for dark themes, `C = (bg - A) / k` for light
/// themes) with direction-preserving headroom capping and an explicit WCAG AA (`>= 4.5`)
/// guarantee for `bar_bg`/`fg`, `popover_bg`/`fg`, and `tab_active_bg`/`fg`.
pub fn derive_chrome_palette(theme: &GhosttyTheme) -> ChromePalette {
    let dark = is_dark_rgb(theme.background);
    let bg = linear_of(theme.background);

    // Anchors tuned on pure-black reference (aligned with tildaz/src/ui_metrics.zig).
    const ANCHOR_BAR_BG: Rgb = Rgb::new(33, 35, 38);
    const ANCHOR_POPOVER_BG: Rgb = Rgb::new(42, 44, 49);
    const ANCHOR_HOVER_BG: Rgb = Rgb::new(60, 61, 64);
    const ANCHOR_BORDER: Rgb = Rgb::new(79, 79, 84);
    const ANCHOR_FG: Rgb = Rgb::new(235, 235, 240);
    const ANCHOR_FG_MUTED: Rgb = Rgb::new(166, 166, 173);

    let bar_lin = clamp_channels(target_linear(bg, linear_of(ANCHOR_BAR_BG), dark));
    let on_chrome = |anchor: Rgb| -> Rgb {
        linear_to_rgb(cap_toward(bar_lin, target_linear(bg, linear_of(anchor), dark)))
    };

    let bar_bg = linear_to_rgb(bar_lin);
    let mut tab_active_bg = theme.background;
    let tab_hover_bg = on_chrome(ANCHOR_HOVER_BG);
    let mut popover_bg = on_chrome(ANCHOR_POPOVER_BG);
    let border = on_chrome(ANCHOR_BORDER);

    let white = Rgb::new(255, 255, 255);
    let black = Rgb::new(0, 0, 0);

    let mut fg = on_chrome(ANCHOR_FG);
    if wcag_contrast(bar_bg, fg) < 4.5
        || wcag_contrast(tab_active_bg, fg) < 4.5
        || wcag_contrast(popover_bg, fg) < 4.5
    {
        let white_bar = wcag_contrast(bar_bg, white);
        let black_bar = wcag_contrast(bar_bg, black);
        let white_ok_all = white_bar >= 4.5
            && wcag_contrast(tab_active_bg, white) >= 4.5
            && wcag_contrast(popover_bg, white) >= 4.5;
        let black_ok_all = black_bar >= 4.5
            && wcag_contrast(tab_active_bg, black) >= 4.5
            && wcag_contrast(popover_bg, black) >= 4.5;

        fg = match (white_ok_all, black_ok_all) {
            (true, false) => white,
            (false, true) => black,
            _ if white_bar >= black_bar => white,
            _ => black,
        };
    }

    // Derive polarity from `fg`'s actual luminance relative to `bar_bg`, not `theme.background`.
    let fg_is_light = wcag_luminance(fg) > wcag_luminance(bar_bg);

    if wcag_contrast(tab_active_bg, fg) < 4.5 {
        tab_active_bg = ensure_min_contrast(fg, tab_active_bg, 4.5, !fg_is_light);
    }
    if wcag_contrast(popover_bg, fg) < 4.5 {
        popover_bg = ensure_min_contrast(fg, popover_bg, 4.5, !fg_is_light);
    }

    let raw_muted = on_chrome(ANCHOR_FG_MUTED);
    let muted_same_polarity = (wcag_luminance(raw_muted) > wcag_luminance(bar_bg)) == fg_is_light;
    let muted_seed = if muted_same_polarity {
        raw_muted
    } else {
        blend_rgb(bar_bg, fg, 0.65)
    };
    let fg_muted = ensure_min_contrast(bar_bg, muted_seed, 3.0, fg_is_light);
    let accent = ensure_min_contrast(bar_bg, theme.palette[4], 3.5, fg_is_light);
    let danger = ensure_min_contrast(bar_bg, theme.palette[1], 3.5, fg_is_light);

    ChromePalette {
        bar_bg,
        tab_active_bg,
        tab_hover_bg,
        fg,
        fg_muted,
        border,
        popover_bg,
        accent,
        danger,
    }
}

fn is_dark_rgb(rgb: Rgb) -> bool {
    let luma = u32::from(rgb.r) * 299 + u32::from(rgb.g) * 587 + u32::from(rgb.b) * 114;
    luma < 128_000
}

fn srgb_to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(v: f64) -> f64 {
    let c = v.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn linear_of(c: Rgb) -> [f64; 3] {
    [
        srgb_to_linear(f64::from(c.r) / 255.0),
        srgb_to_linear(f64::from(c.g) / 255.0),
        srgb_to_linear(f64::from(c.b) / 255.0),
    ]
}

fn linear_to_rgb(l: [f64; 3]) -> Rgb {
    Rgb::new(
        (linear_to_srgb(l[0]) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(l[1]) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(l[2]) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn linear_luminance(l: [f64; 3]) -> f64 {
    0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2]
}

fn target_linear(bg: [f64; 3], anchor: [f64; 3], dark: bool) -> [f64; 3] {
    let k = 1.0 + linear_luminance(anchor) / 0.05;
    if dark {
        [
            k * bg[0] + anchor[0],
            k * bg[1] + anchor[1],
            k * bg[2] + anchor[2],
        ]
    } else {
        [
            (bg[0] - anchor[0]) / k,
            (bg[1] - anchor[1]) / k,
            (bg[2] - anchor[2]) / k,
        ]
    }
}

fn cap_toward(chrome: [f64; 3], target: [f64; 3]) -> [f64; 3] {
    let mut s = 1.0_f64;
    for i in 0..3 {
        let d = target[i] - chrome[i];
        if d > 0.0 && chrome[i] + d > 1.0 {
            s = s.min((1.0 - chrome[i]) / d);
        }
        if d < 0.0 && chrome[i] + d < 0.0 {
            s = s.min(-chrome[i] / d);
        }
    }
    if s <= 0.0 {
        return clamp_channels(target);
    }
    [
        (chrome[0] + s * (target[0] - chrome[0])).clamp(0.0, 1.0),
        (chrome[1] + s * (target[1] - chrome[1])).clamp(0.0, 1.0),
        (chrome[2] + s * (target[2] - chrome[2])).clamp(0.0, 1.0),
    ]
}

fn clamp_channels(v: [f64; 3]) -> [f64; 3] {
    [
        v[0].clamp(0.0, 1.0),
        v[1].clamp(0.0, 1.0),
        v[2].clamp(0.0, 1.0),
    ]
}

fn blend_rgb(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    Rgb::new(
        (f64::from(a.r) * (1.0 - t) + f64::from(b.r) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f64::from(a.g) * (1.0 - t) + f64::from(b.g) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f64::from(a.b) * (1.0 - t) + f64::from(b.b) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
    )
}

fn ensure_min_contrast(bg: Rgb, candidate: Rgb, min_contrast: f64, prefer_light: bool) -> Rgb {
    if wcag_contrast(bg, candidate) >= min_contrast {
        return candidate;
    }

    let white = Rgb::new(255, 255, 255);
    let black = Rgb::new(0, 0, 0);
    let primary_goal = if prefer_light { white } else { black };
    let goal = if wcag_contrast(bg, primary_goal) >= min_contrast {
        primary_goal
    } else if wcag_contrast(bg, white) >= wcag_contrast(bg, black) {
        white
    } else {
        black
    };

    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    let mut best = goal;
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        let blended = blend_rgb(candidate, goal, mid);
        if wcag_contrast(bg, blended) >= min_contrast {
            best = blended;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// X11 Named Colors (sourced from X.Org rgb.txt via Ghostty's res/rgb.txt, MIT)
// ---------------------------------------------------------------------------

fn lookup_x11_color(raw: &str) -> Option<Rgb> {
    if raw.len() > 32 || !raw.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 32];
    let mut len = 0usize;
    for &b in raw.as_bytes() {
        if b == b' ' {
            continue;
        }
        buf[len] = b.to_ascii_lowercase();
        len += 1;
    }
    let norm = std::str::from_utf8(&buf[..len]).ok()?;

    if let Some(rest) = norm.strip_prefix("gray").or_else(|| norm.strip_prefix("grey"))
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        let idx: usize = rest.parse().ok()?;
        if let Some(&v) = X11_GRAY_RAMP.get(idx) {
            return Some(Rgb::new(v, v, v));
        }
        return None;
    }

    X11_COLORS
        .binary_search_by_key(&norm, |(name, _)| *name)
        .ok()
        .map(|idx| X11_COLORS[idx].1)
}

const X11_GRAY_RAMP: [u8; 101] = [
    0, 3, 5, 8, 10, 13, 15, 18, 20, 23, 26, 28, 31, 33, 36, 38, 41, 43, 46, 48, 51, 54, 56, 59, 61,
    64, 66, 69, 71, 74, 77, 79, 82, 84, 87, 89, 92, 94, 97, 99, 102, 105, 107, 110, 112, 115, 117,
    120, 122, 125, 127, 130, 133, 135, 138, 140, 143, 145, 148, 150, 153, 156, 158, 161, 163, 166,
    168, 171, 173, 176, 179, 181, 184, 186, 189, 191, 194, 196, 199, 201, 204, 207, 209, 212, 214,
    217, 219, 222, 224, 227, 229, 232, 235, 237, 240, 242, 245, 247, 250, 252, 255,
];

/// Sorted spaceless lowercase X11 base color table matching `3rd/ghostty/src/terminal/res/rgb.txt`.
const X11_COLORS: &[(&str, Rgb)] = &[
    ("aliceblue", Rgb::new(240, 248, 255)),
    ("antiquewhite", Rgb::new(250, 235, 215)),
    ("aqua", Rgb::new(0, 255, 255)),
    ("aquamarine", Rgb::new(127, 255, 212)),
    ("azure", Rgb::new(240, 255, 255)),
    ("beige", Rgb::new(245, 245, 220)),
    ("bisque", Rgb::new(255, 228, 196)),
    ("black", Rgb::new(0, 0, 0)),
    ("blanchedalmond", Rgb::new(255, 235, 205)),
    ("blue", Rgb::new(0, 0, 255)),
    ("blueviolet", Rgb::new(138, 43, 226)),
    ("brown", Rgb::new(165, 42, 42)),
    ("burlywood", Rgb::new(222, 184, 135)),
    ("cadetblue", Rgb::new(95, 158, 160)),
    ("chartreuse", Rgb::new(127, 255, 0)),
    ("chocolate", Rgb::new(210, 105, 30)),
    ("coral", Rgb::new(255, 127, 80)),
    ("cornflowerblue", Rgb::new(100, 149, 237)),
    ("cornsilk", Rgb::new(255, 248, 220)),
    ("crimson", Rgb::new(220, 20, 60)),
    ("cyan", Rgb::new(0, 255, 255)),
    ("darkblue", Rgb::new(0, 0, 139)),
    ("darkcyan", Rgb::new(0, 139, 139)),
    ("darkgoldenrod", Rgb::new(184, 134, 11)),
    ("darkgray", Rgb::new(169, 169, 169)),
    ("darkgreen", Rgb::new(0, 100, 0)),
    ("darkgrey", Rgb::new(169, 169, 169)),
    ("darkkhaki", Rgb::new(189, 183, 107)),
    ("darkmagenta", Rgb::new(139, 0, 139)),
    ("darkolivegreen", Rgb::new(85, 107, 47)),
    ("darkorange", Rgb::new(255, 140, 0)),
    ("darkorchid", Rgb::new(153, 50, 204)),
    ("darkred", Rgb::new(139, 0, 0)),
    ("darksalmon", Rgb::new(233, 150, 122)),
    ("darkseagreen", Rgb::new(143, 188, 143)),
    ("darkslateblue", Rgb::new(72, 61, 139)),
    ("darkslategray", Rgb::new(47, 79, 79)),
    ("darkslategrey", Rgb::new(47, 79, 79)),
    ("darkturquoise", Rgb::new(0, 206, 209)),
    ("darkviolet", Rgb::new(148, 0, 211)),
    ("deeppink", Rgb::new(255, 20, 147)),
    ("deepskyblue", Rgb::new(0, 191, 255)),
    ("dimgray", Rgb::new(105, 105, 105)),
    ("dimgrey", Rgb::new(105, 105, 105)),
    ("dodgerblue", Rgb::new(30, 144, 255)),
    ("firebrick", Rgb::new(178, 34, 34)),
    ("floralwhite", Rgb::new(255, 250, 240)),
    ("forestgreen", Rgb::new(34, 139, 34)),
    ("fuchsia", Rgb::new(255, 0, 255)),
    ("gainsboro", Rgb::new(220, 220, 220)),
    ("ghostwhite", Rgb::new(248, 248, 255)),
    ("gold", Rgb::new(255, 215, 0)),
    ("goldenrod", Rgb::new(218, 165, 32)),
    ("gray", Rgb::new(190, 190, 190)),
    ("green", Rgb::new(0, 255, 0)),
    ("greenyellow", Rgb::new(173, 255, 47)),
    ("grey", Rgb::new(190, 190, 190)),
    ("honeydew", Rgb::new(240, 255, 240)),
    ("hotpink", Rgb::new(255, 105, 180)),
    ("indianred", Rgb::new(205, 92, 92)),
    ("indigo", Rgb::new(75, 0, 130)),
    ("ivory", Rgb::new(255, 255, 240)),
    ("khaki", Rgb::new(240, 230, 140)),
    ("lavender", Rgb::new(230, 230, 250)),
    ("lavenderblush", Rgb::new(255, 240, 245)),
    ("lawngreen", Rgb::new(124, 252, 0)),
    ("lemonchiffon", Rgb::new(255, 250, 205)),
    ("lightblue", Rgb::new(173, 216, 230)),
    ("lightcoral", Rgb::new(240, 128, 128)),
    ("lightcyan", Rgb::new(224, 255, 255)),
    ("lightgoldenrod", Rgb::new(238, 221, 130)),
    ("lightgoldenrodyellow", Rgb::new(250, 250, 210)),
    ("lightgray", Rgb::new(211, 211, 211)),
    ("lightgreen", Rgb::new(144, 238, 144)),
    ("lightgrey", Rgb::new(211, 211, 211)),
    ("lightpink", Rgb::new(255, 182, 193)),
    ("lightsalmon", Rgb::new(255, 160, 122)),
    ("lightseagreen", Rgb::new(32, 178, 170)),
    ("lightskyblue", Rgb::new(135, 206, 250)),
    ("lightslateblue", Rgb::new(132, 112, 255)),
    ("lightslategray", Rgb::new(119, 136, 153)),
    ("lightslategrey", Rgb::new(119, 136, 153)),
    ("lightsteelblue", Rgb::new(176, 196, 222)),
    ("lightyellow", Rgb::new(255, 255, 224)),
    ("lime", Rgb::new(0, 255, 0)),
    ("limegreen", Rgb::new(50, 205, 50)),
    ("linen", Rgb::new(250, 240, 230)),
    ("magenta", Rgb::new(255, 0, 255)),
    ("maroon", Rgb::new(176, 48, 96)),
    ("mediumaquamarine", Rgb::new(102, 205, 170)),
    ("mediumblue", Rgb::new(0, 0, 205)),
    ("mediumorchid", Rgb::new(186, 85, 211)),
    ("mediumpurple", Rgb::new(147, 112, 219)),
    ("mediumseagreen", Rgb::new(60, 179, 113)),
    ("mediumslateblue", Rgb::new(123, 104, 238)),
    ("mediumspringgreen", Rgb::new(0, 250, 154)),
    ("mediumturquoise", Rgb::new(72, 209, 204)),
    ("mediumvioletred", Rgb::new(199, 21, 133)),
    ("midnightblue", Rgb::new(25, 25, 112)),
    ("mintcream", Rgb::new(245, 255, 250)),
    ("mistyrose", Rgb::new(255, 228, 225)),
    ("moccasin", Rgb::new(255, 228, 181)),
    ("navajowhite", Rgb::new(255, 222, 173)),
    ("navy", Rgb::new(0, 0, 128)),
    ("navyblue", Rgb::new(0, 0, 128)),
    ("oldlace", Rgb::new(253, 245, 230)),
    ("olive", Rgb::new(128, 128, 0)),
    ("olivedrab", Rgb::new(107, 142, 35)),
    ("orange", Rgb::new(255, 165, 0)),
    ("orangered", Rgb::new(255, 69, 0)),
    ("orchid", Rgb::new(218, 112, 214)),
    ("palegoldenrod", Rgb::new(238, 232, 170)),
    ("palegreen", Rgb::new(152, 251, 152)),
    ("paleturquoise", Rgb::new(175, 238, 238)),
    ("palevioletred", Rgb::new(219, 112, 147)),
    ("papayawhip", Rgb::new(255, 239, 213)),
    ("peachpuff", Rgb::new(255, 218, 185)),
    ("peru", Rgb::new(205, 133, 63)),
    ("pink", Rgb::new(255, 192, 203)),
    ("plum", Rgb::new(221, 160, 221)),
    ("powderblue", Rgb::new(176, 224, 230)),
    ("purple", Rgb::new(160, 32, 240)),
    ("rebeccapurple", Rgb::new(102, 51, 153)),
    ("red", Rgb::new(255, 0, 0)),
    ("rosybrown", Rgb::new(188, 143, 143)),
    ("royalblue", Rgb::new(65, 105, 225)),
    ("saddlebrown", Rgb::new(139, 69, 19)),
    ("salmon", Rgb::new(250, 128, 114)),
    ("sandybrown", Rgb::new(244, 164, 96)),
    ("seagreen", Rgb::new(46, 139, 87)),
    ("seashell", Rgb::new(255, 245, 238)),
    ("sienna", Rgb::new(160, 82, 45)),
    ("silver", Rgb::new(192, 192, 192)),
    ("skyblue", Rgb::new(135, 206, 235)),
    ("slateblue", Rgb::new(106, 90, 205)),
    ("slategray", Rgb::new(112, 128, 144)),
    ("slategrey", Rgb::new(112, 128, 144)),
    ("snow", Rgb::new(255, 250, 250)),
    ("springgreen", Rgb::new(0, 255, 127)),
    ("steelblue", Rgb::new(70, 130, 180)),
    ("tan", Rgb::new(210, 180, 140)),
    ("teal", Rgb::new(0, 128, 128)),
    ("thistle", Rgb::new(216, 191, 216)),
    ("tomato", Rgb::new(255, 99, 71)),
    ("turquoise", Rgb::new(64, 224, 208)),
    ("violet", Rgb::new(238, 130, 238)),
    ("violetred", Rgb::new(208, 32, 144)),
    ("webgray", Rgb::new(128, 128, 128)),
    ("webgreen", Rgb::new(0, 128, 0)),
    ("webgrey", Rgb::new(128, 128, 128)),
    ("webmaroon", Rgb::new(128, 0, 0)),
    ("webpurple", Rgb::new(128, 0, 128)),
    ("wheat", Rgb::new(245, 222, 179)),
    ("white", Rgb::new(255, 255, 255)),
    ("whitesmoke", Rgb::new(245, 245, 245)),
    ("x11gray", Rgb::new(190, 190, 190)),
    ("x11green", Rgb::new(0, 255, 0)),
    ("x11grey", Rgb::new(190, 190, 190)),
    ("x11maroon", Rgb::new(176, 48, 96)),
    ("x11purple", Rgb::new(160, 32, 240)),
    ("yellow", Rgb::new(255, 255, 0)),
    ("yellowgreen", Rgb::new(154, 205, 50)),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_color_table_is_strictly_sorted() {
        for pair in X11_COLORS.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "X11_COLORS out of order: '{}' >= '{}'",
                pair[0].0,
                pair[1].0
            );
        }
    }
}
