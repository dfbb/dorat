use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;

pub use dorat_client::Endpoint;

pub mod bundled_fonts;
pub mod coordinator;
pub mod glyph_atlas;
pub mod icons_atlas;
pub mod single_instance;
pub mod win_chrome;
pub mod window_state;

pub use single_instance::{
    SingleInstanceBindError, SingleInstanceCmd, SingleInstanceServer, try_notify_existing_gui,
};

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

/// Callback invoked off the GUI main thread when switching from remote mode back to local mode,
/// starting or connecting to the local `dorat server` and returning its `Endpoint`.
pub type LocalServerStarter = Arc<dyn Fn() -> Result<Endpoint, String> + Send + Sync>;

#[derive(Clone)]
pub enum GuiEndpoint {
    Local {
        state_dir: PathBuf,
    },
    Remote {
        url: dorat_core::security::NormalizedRemoteUrl,
        password: String,
    },
}

impl fmt::Debug for GuiEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { state_dir } => f
                .debug_struct("Local")
                .field("state_dir", state_dir)
                .finish(),
            Self::Remote { url, password: _ } => f
                .debug_struct("Remote")
                .field("url", url)
                .field("password", &"[REDACTED]")
                .finish(),
        }
    }
}

#[derive(Clone)]
pub struct GuiLaunchOpts {
    pub endpoint: GuiEndpoint,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    /// Directory storing `window.json` and per-tab history (`~/.dorat/history/` by default).
    /// Populated by `crates/dorat/src/main.rs` via `dorat_core::ipc_path::history_dir(None)`.
    pub history_dir: PathBuf,
    /// Optional local daemon bootstrapper used when switching from remote mode to local mode.
    pub ensure_local_server: Option<LocalServerStarter>,
}

impl fmt::Debug for GuiLaunchOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuiLaunchOpts")
            .field("endpoint", &self.endpoint)
            .field("config_path", &self.config_path)
            .field("state_dir", &self.state_dir)
            .field("history_dir", &self.history_dir)
            .field("ensure_local_server", &self.ensure_local_server.is_some())
            .finish()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gui_endpoint_debug_redacts_remote_password() {
        let url = dorat_core::security::normalize_remote_host("https://demo.trycloudflare.com", false)
            .expect("valid https url");
        let secret = "SuperSecretGuiPassword_0123456789";
        let ep = GuiEndpoint::Remote {
            url,
            password: secret.to_string(),
        };
        let rendered = format!("{ep:?}");
        assert!(
            rendered.contains("[REDACTED]"),
            "GuiEndpoint::Remote Debug must mask password: {rendered}"
        );
        assert!(
            !rendered.contains(secret),
            "GuiEndpoint::Remote Debug must never leak password: {rendered}"
        );
        assert!(
            rendered.contains("https://demo.trycloudflare.com"),
            "GuiEndpoint::Remote Debug should preserve url: {rendered}"
        );

        let local = GuiEndpoint::Local {
            state_dir: PathBuf::from("/tmp/dorat-state"),
        };
        let local_rendered = format!("{local:?}");
        assert!(local_rendered.contains("Local"));
        assert!(local_rendered.contains("/tmp/dorat-state"));

        let opts = GuiLaunchOpts {
            endpoint: ep,
            config_path: PathBuf::from("/tmp/config.toml"),
            state_dir: PathBuf::from("/tmp/dorat-state"),
            history_dir: PathBuf::from("/tmp/dorat-history"),
            ensure_local_server: Some(Arc::new(|| {
                Ok(Endpoint::Local {
                    state_dir: PathBuf::from("/tmp/dorat-state"),
                })
            })),
        };
        let opts_rendered = format!("{opts:?}");
        assert!(
            opts_rendered.contains("[REDACTED]"),
            "GuiLaunchOpts Debug must redact remote password: {opts_rendered}"
        );
        assert!(
            !opts_rendered.contains(secret),
            "GuiLaunchOpts Debug must never leak remote password: {opts_rendered}"
        );
        assert!(
            opts_rendered.contains("ensure_local_server: true"),
            "GuiLaunchOpts Debug must report ensure_local_server flag: {opts_rendered}"
        );
    }
}
