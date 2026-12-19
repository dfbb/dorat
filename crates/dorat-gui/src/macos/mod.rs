//! macOS native AppKit multi-window shell, CoreText font/emoji atlas, and Metal `IOSurface`
//! GPU renderer.

pub mod font;
pub mod metal;
pub mod notifications;
pub mod power;
pub mod window;

use crate::{GuiError, GuiLaunchOpts};

pub fn run_gui(opts: GuiLaunchOpts) -> Result<(), GuiError> {
    window::run_gui(opts)
}
