pub mod attachment;
pub mod builtin_themes;
pub mod config;
pub mod fixed_url;
pub mod grid;
pub mod history_crypto;
pub mod history_format;
pub mod i18n;
pub mod icons;
pub mod ipc_path;
pub mod keybindings;
pub mod power;
pub mod protocol;
pub mod remote_store;
pub mod ring;
pub mod security;
pub mod theme;
pub mod workspace;

pub use config::{DEFAULT_MINIMUM_CONTRAST, MAX_MINIMUM_CONTRAST, MIN_MINIMUM_CONTRAST};
pub use ipc_path::{config_dir, history_dir, local_ipc_endpoint, state_dir, user_home_dir};
pub use theme::{ensure_minimum_contrast, is_nerd_font_symbol, no_min_contrast_char};

/// Compile-time application build version (e.g. `0.1.0+<git_short_sha>`), used to detect
/// when a newly built `dorat` GUI attaches to an older already-running `dorat server`.
pub const DORAT_BUILD_VERSION: &str = env!("DORAT_BUILD_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_f32_rgba(self, alpha: f32) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            alpha,
        ]
    }
}
