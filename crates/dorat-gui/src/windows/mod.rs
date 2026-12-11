//! Windows native GUI entry point (`dorat-gui::windows`):
//! - Console attachment for CLI subcommands when linked with the Windows GUI subsystem
//! - Per-Monitor V2 DPI awareness & COM apartment initialization
//! - Event-driven Win32 message loop supporting single-process multi-window management.

pub mod d3d11;
pub mod font;
pub mod window;

use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, TranslateMessage,
};

use crate::{GuiError, GuiLaunchOpts};

/// Attaches to the parent console process when `dorat.exe` runs under the Windows GUI subsystem,
/// ensuring CLI output (`dorat --version`, `dorat server status|stop`) is visible in cmd/PowerShell.
pub fn attach_parent_console_if_cli() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

struct ComGuard {
    initialized: bool,
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Runs the native Windows Win32 + DirectComposition + Direct3D 11 GUI event loop.
pub fn run_gui(opts: GuiLaunchOpts) -> Result<(), GuiError> {
    // Enable Per-Monitor V2 DPI awareness before creating any HWND.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // Initialize single-threaded COM apartment (required by DirectComposition / ShellExecuteW).
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _com_guard = ComGuard {
        initialized: com_hr.is_ok(),
    };

    window::register_window_class()?;
    window::set_launch_opts(opts.clone());
    window::spawn_window(opts)?;

    // Event-driven Win32 message loop: blocks in `GetMessageW` for ~0% CPU when idle.
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}
