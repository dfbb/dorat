use std::path::PathBuf;
use thiserror::Error;

pub mod icons_atlas;
pub mod win_chrome;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Debug, Clone)]
pub enum GuiEndpoint {
    Local {
        state_dir: PathBuf,
    },
    Remote {
        url: dorat_core::security::NormalizedRemoteUrl,
        password: String,
    },
}

#[derive(Debug, Clone)]
pub struct GuiLaunchOpts {
    pub endpoint: GuiEndpoint,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
}

#[derive(Debug, Error)]
pub enum GuiError {
    #[error("GUI is unsupported on this platform")]
    UnsupportedPlatform,
    #[error("platform initialization error: {0}")]
    Platform(String),
    #[error("client error: {0}")]
    Client(String),
}

pub fn attach_parent_console_if_cli() {
    #[cfg(target_os = "windows")]
    windows::attach_parent_console_if_cli();
}

pub fn run_gui(opts: GuiLaunchOpts) -> Result<(), GuiError> {
    #[cfg(target_os = "macos")]
    {
        macos::run_gui(opts)
    }
    #[cfg(target_os = "windows")]
    {
        windows::run_gui(opts)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = opts;
        Err(GuiError::UnsupportedPlatform)
    }
}
