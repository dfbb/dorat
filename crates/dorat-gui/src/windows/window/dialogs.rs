//! Native Win32 OS interaction helpers: clipboard, HDROP, bell, DWM frame, and shell open.

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use dorat_client::ClipboardPayload;
use dorat_core::attachment::{MAX_CLIPBOARD_RAW_BYTES, MAX_DROP_BATCH_FILES};
use windows::Win32::Foundation::{GlobalFree, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_OK, SPI_GETWHEELSCROLLLINES, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW,
};
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR, s, w};

use super::{
    CF_DIB_FMT, CF_DIBV5_FMT, CF_HDROP_FMT, CF_UNICODETEXT_FMT, PNG_CLIPBOARD_FORMAT,
    with_state_mut,
};

pub(super) fn write_clipboard_text(hwnd: HWND, text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            let ptr = GlobalLock(hglobal);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr as *mut u16, utf16.len());
                let _ = GlobalUnlock(hglobal);
                let handle = windows::Win32::Foundation::HANDLE(hglobal.0);
                if SetClipboardData(CF_UNICODETEXT_FMT, Some(handle)).is_err() {
                    let _ = GlobalFree(Some(hglobal));
                }
            } else {
                let _ = GlobalFree(Some(hglobal));
            }
        }
        let _ = CloseClipboard();
    }
}

/// RAII guard for `WM_DROPFILES` `HDROP` handles (`DragFinish` guaranteed on drop).
/// Never use on clipboard `CF_HDROP` handles (which are owned by the clipboard).
pub(super) struct HdropGuard(pub(super) HDROP);

impl Drop for HdropGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                DragFinish(self.0);
            }
        }
    }
}

pub(super) fn read_hdrop_paths(hdrop: HDROP) -> Vec<PathBuf> {
    if hdrop.0.is_null() {
        return Vec::new();
    }
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) } as usize;
    let capped = count.min(MAX_DROP_BATCH_FILES);
    let mut paths = Vec::with_capacity(capped);
    for idx in 0..capped {
        let needed = unsafe { DragQueryFileW(hdrop, idx as u32, None) } as usize;
        if needed == 0 {
            continue;
        }
        let mut buf = vec![0u16; needed + 1];
        let written = (unsafe { DragQueryFileW(hdrop, idx as u32, Some(&mut buf)) } as usize)
            .min(buf.len());
        if written > 0 {
            paths.push(PathBuf::from(OsString::from_wide(&buf[..written])));
        }
    }
    paths
}

fn png_clipboard_format() -> u32 {
    *PNG_CLIPBOARD_FORMAT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
}

pub(super) fn system_wheel_scroll_lines() -> u32 {
    let mut lines: u32 = 3;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some(&mut lines as *mut u32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    if !ok {
        return 3;
    }
    if lines == u32::MAX {
        // WHEEL_PAGESCROLL: clamp to a bounded multi-line step.
        10
    } else {
        lines.clamp(1, 20)
    }
}

unsafe fn copy_clipboard_hglobal_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    let hglobal = windows::Win32::Foundation::HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 || size > max_bytes {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) } as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(bytes)
}

/// Copies the highest-priority clipboard payload while the Win32 clipboard is open, and
/// IMMEDIATELY calls `CloseClipboard()` before returning so PNG/DIB decoding and I/O never
/// hold the global system clipboard lock.
pub(super) fn apply_win_paste_clipboard(hwnd: HWND, escaped: bool) {
    let Some(payload) = read_clipboard_payload(hwnd) else {
        return;
    };
    unsafe {
        with_state_mut(hwnd, |state| {
            state.coord.request_bypass_frame_pace();
            if let Some(rt) = &state.runtime {
                rt.handle_clipboard_paste(payload, escaped);
            }
        });
    }
}

pub(super) fn win_clipboard_has_content(hwnd: HWND) -> bool {
    let png_fmt = png_clipboard_format();
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok()
            || (png_fmt != 0 && IsClipboardFormatAvailable(png_fmt).is_ok())
            || IsClipboardFormatAvailable(CF_DIBV5_FMT).is_ok()
            || IsClipboardFormatAvailable(CF_DIB_FMT).is_ok()
        {
            return true;
        }
        if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT).is_err() {
            return false;
        }
        if OpenClipboard(Some(hwnd)).is_err() {
            return true;
        }
        let non_empty = (|| -> bool {
            let Ok(handle) = GetClipboardData(CF_UNICODETEXT_FMT) else {
                return false;
            };
            let hglobal = windows::Win32::Foundation::HGLOBAL(handle.0);
            if GlobalSize(hglobal) < std::mem::size_of::<u16>() {
                return false;
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return false;
            }
            let first = *ptr;
            let _ = GlobalUnlock(hglobal);
            first != 0
        })();
        let _ = CloseClipboard();
        non_empty
    }
}

fn read_clipboard_payload(hwnd: HWND) -> Option<ClipboardPayload> {
    let png_fmt = png_clipboard_format();
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let result = (|| -> Option<ClipboardPayload> {
            // 1. Explorer-copied files (`CF_HDROP`, never call `DragFinish` on clipboard handle!).
            if IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok()
                && let Ok(handle) = GetClipboardData(CF_HDROP_FMT)
            {
                let paths = read_hdrop_paths(HDROP(handle.0));
                if !paths.is_empty() {
                    return Some(ClipboardPayload::Files(paths));
                }
            }

            // 2. Unicode text (`CF_UNICODETEXT`, always preferred over images when present).
            if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT).is_ok()
                && let Ok(handle) = GetClipboardData(CF_UNICODETEXT_FMT)
            {
                let hglobal = windows::Win32::Foundation::HGLOBAL(handle.0);
                let byte_size = GlobalSize(hglobal);
                let max_u16 = (byte_size / std::mem::size_of::<u16>()).min(4 * 1024 * 1024);
                let ptr = GlobalLock(hglobal) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while len < max_u16 && *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(hglobal);
                    if !text.is_empty() {
                        return Some(ClipboardPayload::Text(text));
                    }
                }
            }

            // 3. Registered `"PNG"` clipboard image (copied bounded by `MAX_CLIPBOARD_RAW_BYTES`).
            if png_fmt != 0
                && IsClipboardFormatAvailable(png_fmt).is_ok()
                && let Some(bytes) = copy_clipboard_hglobal_bytes(png_fmt, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(ClipboardPayload::Png(bytes));
            }

            // 4. `CF_DIBV5` (preferred for alpha channel), then `CF_DIB` (decoded off UI thread).
            if IsClipboardFormatAvailable(CF_DIBV5_FMT).is_ok()
                && let Some(bytes) =
                    copy_clipboard_hglobal_bytes(CF_DIBV5_FMT, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(ClipboardPayload::Dib(bytes));
            }
            if IsClipboardFormatAvailable(CF_DIB_FMT).is_ok()
                && let Some(bytes) =
                    copy_clipboard_hglobal_bytes(CF_DIB_FMT, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(ClipboardPayload::Dib(bytes));
            }

            None
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Rings the standard Win32 alert beep via `user32.dll::MessageBeep`.
pub(super) fn system_bell() {
    type MessageBeepFn = unsafe extern "system" fn(u32) -> BOOL;
    unsafe {
        if let Ok(module) = GetModuleHandleW(w!("user32.dll"))
            && let Some(proc) = GetProcAddress(module, s!("MessageBeep"))
        {
            let f: MessageBeepFn = std::mem::transmute(proc);
            let _ = f(MB_OK.0);
        }
    }
}

/// Calls `DwmExtendFrameIntoClientArea` (`{0, 0, 1, 0}`) via `dwmapi.dll` so native DWM drop
/// shadow and minimal 1px fused top border work without requiring the optional `Win32_UI_Controls`
/// feature in `windows`.
pub(super) fn extend_dwm_frame_top_1px(hwnd: HWND) {
    #[repr(C)]
    struct Margins {
        cx_left_width: i32,
        cx_right_width: i32,
        cy_top_height: i32,
        cy_bottom_height: i32,
    }
    type DwmExtendFn = unsafe extern "system" fn(HWND, *const Margins) -> HRESULT;

    unsafe {
        if let Ok(module) = LoadLibraryW(w!("dwmapi.dll"))
            && let Some(proc) = GetProcAddress(module, s!("DwmExtendFrameIntoClientArea"))
        {
            let f: DwmExtendFn = std::mem::transmute(proc);
            let margins = Margins {
                cx_left_width: 0,
                cx_right_width: 0,
                cy_top_height: 1,
                cy_bottom_height: 0,
            };
            let _ = f(hwnd, &margins);
        }
    }
}

/// Opens `config.toml` with the system default editor via `ShellExecuteW` from `shell32.dll`
/// (resolved dynamically so `Win32_UI_Shell` does not need to be added to `Cargo.toml`).
pub(super) fn open_path_in_shell(hwnd: HWND, path: &Path) {
    type ShellExecuteWFn = unsafe extern "system" fn(
        HWND,
        PCWSTR,
        PCWSTR,
        PCWSTR,
        PCWSTR,
        i32,
    ) -> isize;

    let path_str = path.to_string_lossy();
    let wide_path: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
    let wide_open: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        if let Ok(module) = LoadLibraryW(w!("shell32.dll"))
            && let Some(proc) = GetProcAddress(module, PCSTR(s!("ShellExecuteW").as_ptr()))
        {
            let f: ShellExecuteWFn = std::mem::transmute(proc);
            let rc = f(
                hwnd,
                PCWSTR(wide_open.as_ptr()),
                PCWSTR(wide_path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL.0,
            );
            if rc > 32 {
                return;
            }
        }
    }

    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", &path_str])
        .spawn();
}
