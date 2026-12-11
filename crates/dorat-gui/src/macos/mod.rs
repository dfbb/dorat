#[cfg(target_os = "macos")]
use crate::{GuiError, GuiLaunchOpts};

#[cfg(target_os = "macos")]
pub fn run_gui(_opts: GuiLaunchOpts) -> Result<(), GuiError> {
    Err(GuiError::Platform("macos GUI not yet wired".to_string()))
}
