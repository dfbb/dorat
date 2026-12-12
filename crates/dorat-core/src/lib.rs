pub mod builtin_themes;
pub mod config;
pub mod grid;
pub mod history_format;
pub mod icons;
pub mod ipc_path;
pub mod keybindings;
pub mod protocol;
pub mod ring;
pub mod security;
pub mod theme;
pub mod workspace;

pub use ipc_path::{config_dir, history_dir, local_ipc_endpoint, state_dir};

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
