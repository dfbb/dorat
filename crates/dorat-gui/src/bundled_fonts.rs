//! Embedded JetBrains Mono Regular & Bold TrueType font binaries.
//!
//! Bundled directly into the `dorat` binary so macOS (CoreText) and Windows (DirectWrite)
//! render crisp monospace text out-of-the-box without requiring system font installation,
//! while delegating CJK & Emoji glyphs to the operating system's default fallback chain.

use dorat_core::config::{BUNDLED_FONT_BOLD, BUNDLED_FONT_REGULAR};

/// Embedded `JetBrainsMono-Regular.ttf` bytes (SIL Open Font License 1.1).
pub const JETBRAINS_MONO_REGULAR_TTF: &[u8] =
    include_bytes!("../../../assets/fonts/JetBrainsMono-Regular.ttf");

/// Embedded `JetBrainsMono-Bold.ttf` bytes (SIL Open Font License 1.1).
pub const JETBRAINS_MONO_BOLD_TTF: &[u8] =
    include_bytes!("../../../assets/fonts/JetBrainsMono-Bold.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundledFontVariant {
    Regular,
    Bold,
}

impl BundledFontVariant {
    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Regular => BUNDLED_FONT_REGULAR,
            Self::Bold => BUNDLED_FONT_BOLD,
        }
    }
}

fn normalize_font_key(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Returns `Some(variant)` if `requested` names one of the bundled JetBrains Mono fonts
/// (also mapping bare `"JetBrains Mono"` to `BundledFontVariant::Regular`).
pub fn match_bundled_font(requested: &str) -> Option<BundledFontVariant> {
    match normalize_font_key(requested.trim()).as_str() {
        "jetbrainsmonoregular" | "jetbrainsmono" => Some(BundledFontVariant::Regular),
        "jetbrainsmonobold" => Some(BundledFontVariant::Bold),
        _ => None,
    }
}
