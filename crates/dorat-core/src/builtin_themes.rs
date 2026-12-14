//! Built-in Ghostty-format themes.
//!
//! Includes all Ghostty themes from MIT-licensed `mbadolato/iTerm2-Color-Schemes`
//! (`ghostty/`), plus preserved legacy curated aliases (`Solarized Dark`, `Solarized Light`),
//! packed in a compact zlib-compressed binary table (`assets/themes/ghostty-themes.bin.zlib`).

use std::io::Read;
use std::sync::OnceLock;

use flate2::read::ZlibDecoder;

use crate::Rgb;
use crate::theme::{GhosttyTheme, SelectionColor, ghostty_default_palette_256};

pub const DEFAULT_DARK_THEME_NAME: &str = "Catppuccin Mocha";
pub const DEFAULT_LIGHT_THEME_NAME: &str = "Catppuccin Latte";

/// The 14 originally curated built-in themes displayed by default in the Theme Browser
/// before clicking "More" to reveal the full merged Ghostty theme catalog.
pub const CURATED_THEME_NAMES: &[&str] = &[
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

const PACKED_THEMES_ZLIB: &[u8] = include_bytes!("../../../assets/themes/ghostty-themes.bin.zlib");

/// Decoded compact representation of a single built-in Ghostty theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinThemeEntry {
    pub name: String,
    pub palette_16: [Rgb; 16],
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor_color: Option<Rgb>,
    pub cursor_text: Option<Rgb>,
    pub selection_background: Option<Rgb>,
    pub selection_foreground: Option<Rgb>,
}

impl BuiltinThemeEntry {
    pub fn to_ghostty_theme(&self) -> GhosttyTheme {
        let mut palette = ghostty_default_palette_256();
        palette[..16].copy_from_slice(&self.palette_16);
        GhosttyTheme {
            name: self.name.clone(),
            background: self.background,
            foreground: self.foreground,
            cursor_color: self.cursor_color,
            cursor_text: self.cursor_text,
            selection_background: self
                .selection_background
                .map(SelectionColor::Rgb)
                .unwrap_or(SelectionColor::Default),
            selection_foreground: self
                .selection_foreground
                .map(SelectionColor::Rgb)
                .unwrap_or(SelectionColor::Default),
            palette,
        }
    }
}

fn decode_packed_themes(compressed: &[u8]) -> Vec<BuiltinThemeEntry> {
    let mut decoder = ZlibDecoder::new(compressed);
    let mut raw = Vec::with_capacity(110 * 1024);
    decoder
        .read_to_end(&mut raw)
        .expect("embedded ghostty-themes.bin.zlib must decompress");

    assert!(
        raw.len() >= 9 && &raw[0..4] == b"DRTH" && raw[4] == 1,
        "invalid embedded ghostty-themes header"
    );
    let count = u32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]) as usize;
    let mut entries = Vec::with_capacity(count);
    let mut pos = 9usize;

    let read_rgb = |buf: &[u8], off: &mut usize| -> Rgb {
        let r = buf[*off];
        let g = buf[*off + 1];
        let b = buf[*off + 2];
        *off += 3;
        Rgb::new(r, g, b)
    };

    for _ in 0..count {
        let name_len = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
        pos += 2;
        let name = std::str::from_utf8(&raw[pos..pos + name_len])
            .expect("embedded theme name must be valid UTF-8")
            .to_string();
        pos += name_len;

        let flags = raw[pos];
        pos += 1;

        let mut palette_16 = [Rgb::new(0, 0, 0); 16];
        for slot in &mut palette_16 {
            *slot = read_rgb(&raw, &mut pos);
        }
        let background = read_rgb(&raw, &mut pos);
        let foreground = read_rgb(&raw, &mut pos);
        let cursor_color = if (flags & (1 << 0)) != 0 {
            Some(read_rgb(&raw, &mut pos))
        } else {
            None
        };
        let cursor_text = if (flags & (1 << 1)) != 0 {
            Some(read_rgb(&raw, &mut pos))
        } else {
            None
        };
        let selection_background = if (flags & (1 << 2)) != 0 {
            Some(read_rgb(&raw, &mut pos))
        } else {
            None
        };
        let selection_foreground = if (flags & (1 << 3)) != 0 {
            Some(read_rgb(&raw, &mut pos))
        } else {
            None
        };

        entries.push(BuiltinThemeEntry {
            name,
            palette_16,
            background,
            foreground,
            cursor_color,
            cursor_text,
            selection_background,
            selection_foreground,
        });
    }

    assert_eq!(
        pos,
        raw.len(),
        "trailing bytes in embedded ghostty-themes table"
    );
    entries
}

/// Returns the lazily decoded, lexicographically sorted built-in Ghostty theme table.
pub fn builtin_themes() -> &'static [BuiltinThemeEntry] {
    static THEMES: OnceLock<Vec<BuiltinThemeEntry>> = OnceLock::new();
    THEMES.get_or_init(|| decode_packed_themes(PACKED_THEMES_ZLIB))
}

/// Returns the total number of built-in themes.
pub fn builtin_theme_count() -> usize {
    builtin_themes().len()
}

/// Returns `true` if `name` is one of the 14 originally curated built-in themes.
pub fn is_curated_builtin_theme(name: &str) -> bool {
    let trimmed = name.trim();
    CURATED_THEME_NAMES
        .iter()
        .any(|&curated| curated.eq_ignore_ascii_case(trimmed))
}

/// Returns the curated sort rank (`0..14`) if `name` is one of the original curated themes.
pub fn curated_builtin_theme_rank(name: &str) -> Option<usize> {
    let trimmed = name.trim();
    CURATED_THEME_NAMES
        .iter()
        .position(|&curated| curated.eq_ignore_ascii_case(trimmed))
}

/// Iterates over all built-in theme names (sorted ascending).
pub fn builtin_theme_names() -> impl Iterator<Item = &'static str> {
    builtin_themes().iter().map(|entry| entry.name.as_str())
}

/// Finds a built-in theme entry by exact name first (O(log N)), then ASCII case-insensitive match.
pub fn find_builtin_theme_entry(name: &str) -> Option<&'static BuiltinThemeEntry> {
    let trimmed = name.trim();
    let table = builtin_themes();
    if let Ok(idx) = table.binary_search_by(|entry| entry.name.as_str().cmp(trimmed)) {
        return Some(&table[idx]);
    }
    table
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(trimmed))
}

/// Loads a built-in theme by name.
pub fn builtin_theme(name: &str) -> Option<GhosttyTheme> {
    find_builtin_theme_entry(name).map(BuiltinThemeEntry::to_ghostty_theme)
}
