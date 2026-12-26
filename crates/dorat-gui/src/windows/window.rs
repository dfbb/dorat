//! Native Win32 multi-window shell with permanent `WS_EX_NOREDIRECTIONBITMAP` DirectComposition
//! presentation, custom fused titlebar (`WM_NCCALCSIZE`, `WM_NCHITTEST` -> `HTMAXBUTTON` for Win11
//! Snap Layouts), live modal-resize repainting, Per-Monitor V2 DPI updates, Win32 IME positioning,
//! keyboard/mouse forwarding to `ClientRuntime`, clipboard & config-file shell integration.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dorat_client::{
    ChromeLayout, ChromeViewState, ClientAction, ClientRuntime, Endpoint,
    HitTarget, PlatformChrome, RenderKey, SceneFrame, SnappedGrid, TERMINAL_BOTTOM_PADDING_PT,
    TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TopBarMetrics, min_desktop_window_size,
};
use dorat_core::attachment::{MAX_CLIPBOARD_RAW_BYTES, MAX_DROP_BATCH_FILES};
use dorat_core::config::{Config, PowerSavingMode, load_config_lenient};
use dorat_core::history_format::{WindowGeometry, load_window_geometry, save_window_geometry};
use dorat_core::i18n::{StrKey, tf};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods};
use dorat_core::power::{PowerPolicyState, PowerTier};
use dorat_core::protocol::ClientKind;
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::theme::resolve_theme_spec;
use dorat_vt::{KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput};
use windows::Win32::Foundation::{
    GlobalFree, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT, ScreenToClient,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR,
    IME_COMPOSITION_STRING, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
    ImmSetCandidateWindow, ImmSetCompositionWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_DBLCLKS, CW_USEDEFAULT, CreateIconFromResourceEx, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyWindow, GWLP_USERDATA, GetClientRect, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowRect, HICON, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IMAGE_ICON,
    IsIconic, IsWindowVisible, IsZoomed, KillTimer, LR_DEFAULTCOLOR, LoadCursorW, LoadImageW,
    MB_OK, MINMAXINFO, MONITORINFOF_PRIMARY, NCCALCSIZE_PARAMS, PBT_APMPOWERSTATUSCHANGE,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PostMessageW, PostQuitMessage, RegisterClassExW,
    SC_CLOSE, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SHOW_WINDOW_CMD, SIZE_MAXIMIZED,
    SIZE_MINIMIZED, SIZE_RESTORED, SM_CXICON, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CXSMICON,
    SM_CYICON, SM_CYSIZEFRAME, SM_CYSMICON, SPI_GETWHEELSCROLLLINES, SW_MAXIMIZE, SW_MINIMIZE,
    SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SYSTEM_METRICS_INDEX, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, WM_ACTIVATE, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR,
    WM_CLOSE, WM_CREATE, WM_DESTROY, WM_DPICHANGED, WM_DROPFILES, WM_ENTERSIZEMOVE, WM_ERASEBKGND,
    WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE,
    WM_NCCREATE, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
    WM_PAINT, WM_POWERBROADCAST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS,
    WM_SETICON, WM_SIZE, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    WNDCLASSEXW, WS_EX_NOREDIRECTIONBITMAP, WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR, s, w};

use crate::icons_atlas::{
    APP_ICON_ICO, APP_ICON_PNG_128, app_icon_png_for_workspace, resolve_workspace_app_icon_index,
};
use crate::single_instance::SingleInstanceCmd;
use crate::win_chrome::{
    HTCLIENT, HTCLOSE, HTMAXBUTTON, HTMINBUTTON, WinRect, WinWheelScrollAction,
    classify_nc_hit_test, classify_win_wheel_scroll, compute_maximize_client_rect,
    vk_to_ghostty_key, win32_vk_to_key_code,
};
use crate::window_state::{MonitorWorkArea, clamp_geometry_to_monitors, open_external_url};
use crate::windows::d3d11::{D3d11Renderer, PresentOutcome};
use crate::windows::font::{enumerate_all_fonts, enumerate_monospace_fonts};
use crate::windows::{notifications, power};
use crate::{GuiEndpoint, GuiError, GuiLaunchOpts};

const WINDOW_CLASS_NAME: PCWSTR = w!("DoratMainWindowClass");
const WM_WAKE: u32 = WM_APP + 1;
const WM_SINGLE_INSTANCE: u32 = WM_APP + 2;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const TIMER_WAKE_RETRY: usize = 1;
const TIMER_SYNC_HOLD: usize = 2;
const TIMER_OCCLUSION: usize = 3;
const TIMER_SAVE_GEOMETRY: usize = 4;
const TIMER_STATUS_ANIM: usize = 5;
const TIMER_POWER_DEBOUNCE: usize = 6;
const TIMER_FRAME_PACE: usize = 7;
const WAKE_RETRY_MS: u32 = 16;
const OCCLUSION_POLL_MS: u32 = 250;
const SAVE_GEOMETRY_DEBOUNCE_MS: u32 = 500;
const CF_DIB_FMT: u32 = 8;
const CF_UNICODETEXT_FMT: u32 = 13;
const CF_HDROP_FMT: u32 = 15;
const CF_DIBV5_FMT: u32 = 17;
const WHEEL_DELTA_I32: i32 = 120;
const DEFAULT_WIN_W_DIP: f32 = 1040.0;
const DEFAULT_WIN_H_DIP: f32 = 680.0;

static SINGLE_INSTANCE_QUEUE: OnceLock<Mutex<VecDeque<SingleInstanceCmd>>> = OnceLock::new();
static PRIMARY_WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);
static PNG_CLIPBOARD_FORMAT: OnceLock<u32> = OnceLock::new();

thread_local! {
    static CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
    static LAUNCH_OPTS: RefCell<Option<GuiLaunchOpts>> = const { RefCell::new(None) };
    static ACTIVE_WINDOWS: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn single_instance_cmd_for_endpoint(ep: &GuiEndpoint) -> SingleInstanceCmd {
    match ep {
        GuiEndpoint::Local { .. } => SingleInstanceCmd::Activate,
        GuiEndpoint::Remote { url, password } => SingleInstanceCmd::ConnectRemote {
            url: url.clone(),
            password: password.clone(),
        },
    }
}

pub(crate) fn enqueue_single_instance_cmd(cmd: SingleInstanceCmd) {
    let queue = SINGLE_INSTANCE_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(cmd);
    let raw = PRIMARY_WINDOW_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let target = HWND(raw as *mut c_void);
        unsafe {
            let _ = PostMessageW(Some(target), WM_SINGLE_INSTANCE, WPARAM(0), LPARAM(0));
        }
    }
}

fn focus_window(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn set_launch_opts(opts: GuiLaunchOpts) {
    LAUNCH_OPTS.with(|slot| *slot.borrow_mut() = Some(opts));
}

/// Loads the application's large (`hIcon`) and small (`hIconSm`) Win32 icons from the PE
/// `RT_GROUP_ICON` resource (ID `1`, embedded by `crates/dorat/build.rs`), falling back to
/// in-memory decoding of `APP_ICON_ICO` when running as a bare/test binary without `.res` linked.
fn load_app_icons(hinstance: HINSTANCE) -> (HICON, HICON) {
    let cx_big = unsafe { GetSystemMetrics(SM_CXICON) };
    let cy_big = unsafe { GetSystemMetrics(SM_CYICON) };
    let cx_sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let cy_sm = unsafe { GetSystemMetrics(SM_CYSMICON) };

    let big_w = if cx_big > 0 { cx_big } else { 32 };
    let big_h = if cy_big > 0 { cy_big } else { 32 };
    let sm_w = if cx_sm > 0 { cx_sm } else { 16 };
    let sm_h = if cy_sm > 0 { cy_sm } else { 16 };

    let icon_big = load_icon_from_resource_or_ico(hinstance, big_w, big_h);
    let icon_sm = load_icon_from_resource_or_ico(hinstance, sm_w, sm_h);
    (icon_big, icon_sm)
}

fn load_icon_from_resource_or_ico(hinstance: HINSTANCE, target_w: i32, target_h: i32) -> HICON {
    // Win32 `MAKEINTRESOURCEW(1)` references `RT_GROUP_ICON` ID `1` embedded by `crates/dorat/build.rs`.
    let res_id = PCWSTR(std::ptr::without_provenance::<u16>(1));
    if let Ok(handle) = unsafe {
        LoadImageW(
            Some(hinstance),
            res_id,
            IMAGE_ICON,
            target_w,
            target_h,
            LR_DEFAULTCOLOR,
        )
    } && !handle.is_invalid()
    {
        return HICON(handle.0);
    }

    load_icon_from_ico_bytes(APP_ICON_ICO, target_w, target_h).unwrap_or_default()
}

fn load_icon_from_ico_bytes(ico: &[u8], target_w: i32, target_h: i32) -> Option<HICON> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut best_slice: Option<&[u8]> = None;
    let mut best_key: Option<(u8, i32, i32)> = None;

    for idx in 0..count {
        let off = 6 + idx * 16;
        let w = if ico[off] == 0 { 256 } else { i32::from(ico[off]) };
        let h = if ico[off + 1] == 0 {
            256
        } else {
            i32::from(ico[off + 1])
        };
        let bytes_in_res =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]])
                as usize;
        let img_offset =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]])
                as usize;
        let Some(end) = img_offset.checked_add(bytes_in_res) else {
            continue;
        };
        if bytes_in_res == 0 || end > ico.len() {
            continue;
        }

        // Priority: 0 = exact match, 1 = smallest entry >= target (clean downscale),
        // 2 = closest smaller entry (preferring larger dimensions).
        let diff = (w - target_w).abs() + (h - target_h).abs();
        let key = if w == target_w && h == target_h {
            (0u8, 0, -w)
        } else if w >= target_w && h >= target_h {
            (1u8, diff, w)
        } else {
            (2u8, diff, -w)
        };

        if best_key.is_none_or(|cur| key < cur) {
            best_key = Some(key);
            best_slice = Some(&ico[img_offset..end]);
        }
    }

    let img_data = best_slice?;
    let icon = unsafe {
        CreateIconFromResourceEx(
            img_data,
            true,
            0x0003_0000,
            target_w,
            target_h,
            LR_DEFAULTCOLOR,
        )
        .ok()?
    };
    if icon.is_invalid() {
        None
    } else {
        Some(icon)
    }
}

fn create_hicon_from_png(png: &[u8], target_w: i32, target_h: i32) -> Option<HICON> {
    let icon = unsafe {
        CreateIconFromResourceEx(png, true, 0x0003_0000, target_w, target_h, LR_DEFAULTCOLOR)
            .ok()?
    };
    if icon.is_invalid() { None } else { Some(icon) }
}

fn icon_metric_for_dpi(metric: SYSTEM_METRICS_INDEX, dpi: u32, fallback: i32) -> i32 {
    let eff_dpi = if dpi > 0 { dpi } else { 96 };
    let dpi_val = unsafe { GetSystemMetricsForDpi(metric, eff_dpi) };
    if dpi_val > 0 {
        return dpi_val;
    }
    let sys_val = unsafe { GetSystemMetrics(metric) };
    if sys_val > 0 { sys_val } else { fallback }
}

fn create_dpi_workspace_hicons(icon_idx: u8, dpi: u32) -> (Option<HICON>, Option<HICON>) {
    let big_w = icon_metric_for_dpi(SM_CXICON, dpi, 32);
    let big_h = icon_metric_for_dpi(SM_CYICON, dpi, 32);
    let sm_w = icon_metric_for_dpi(SM_CXSMICON, dpi, 16);
    let sm_h = icon_metric_for_dpi(SM_CYSMICON, dpi, 16);

    if icon_idx == 0 {
        let big = load_icon_from_ico_bytes(APP_ICON_ICO, big_w, big_h)
            .or_else(|| create_hicon_from_png(APP_ICON_PNG_128, big_w, big_h));
        let small = load_icon_from_ico_bytes(APP_ICON_ICO, sm_w, sm_h)
            .or_else(|| create_hicon_from_png(APP_ICON_PNG_128, sm_w, sm_h));
        (big, small)
    } else {
        let png = app_icon_png_for_workspace(Some(icon_idx));
        let big = create_hicon_from_png(png.as_ref(), big_w, big_h);
        let small = create_hicon_from_png(png.as_ref(), sm_w, sm_h);
        (big, small)
    }
}

/// Synchronizes the Win32 window & taskbar icons (`ICON_BIG` / `ICON_SMALL`) with the active
/// workspace preset icon at the window's current DPI.
///
/// MUST be called strictly OUTSIDE any `RefCell<WindowState>` borrow so reentrant Win32
/// `SendMessageW(WM_SETICON)` dispatch can never trip a borrow conflict, and previous `HICON`
/// handles are destroyed only AFTER `WM_SETICON` replaces them.
fn sync_window_taskbar_icon(hwnd: HWND) {
    let desired = unsafe {
        with_state_ref(hwnd, |state| {
            let active_icon = state
                .runtime
                .as_ref()
                .and_then(|rt| rt.active_workspace_icon_index());
            let target_idx = resolve_workspace_app_icon_index(active_icon);
            let dpi = if state.dpi > 0 { state.dpi } else { 96 };
            if state.current_app_icon_idx == Some(target_idx) && state.current_dpi == dpi {
                None
            } else {
                Some((target_idx, dpi))
            }
        })
        .flatten()
    };
    let Some((target_idx, dpi)) = desired else {
        return;
    };

    let (new_big, new_small) = create_dpi_workspace_hicons(target_idx, dpi);
    if new_big.is_none() && new_small.is_none() {
        return;
    }

    if let Some(hbig) = new_big {
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(hbig.0 as isize)),
            );
        }
    }
    if let Some(hsm) = new_small {
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(hsm.0 as isize)),
            );
        }
    }

    let replaced = unsafe {
        with_state_mut(hwnd, |state| {
            let prev_big = new_big.and_then(|h| state.icon_big.replace(h));
            let prev_small = new_small.and_then(|h| state.icon_small.replace(h));
            state.current_app_icon_idx = Some(target_idx);
            state.current_dpi = dpi;
            (prev_big, prev_small)
        })
    };

    match replaced {
        Some((prev_big, prev_small)) => {
            if let Some(old) = prev_big {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
            if let Some(old) = prev_small {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
        }
        None => {
            // Window was destroyed while constructing icons; free newly created handles.
            if let Some(h) = new_big {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
            if let Some(h) = new_small {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }
    }
}

fn apply_switch_to_remote(hwnd: HWND, url: NormalizedRemoteUrl, password: String) {
    let runtime = unsafe {
        with_state_mut(hwnd, |state| {
            state.opts.endpoint = GuiEndpoint::Remote {
                url: url.clone(),
                password: password.clone(),
            };
            state.runtime.clone()
        })
        .flatten()
    };
    if let Some(rt) = runtime {
        rt.switch_to_remote(url, password);
    }
    sync_window_taskbar_icon(hwnd);
}

fn apply_switch_to_local(hwnd: HWND) {
    let info = unsafe {
        with_state_ref(hwnd, |state| {
            Some((
                state.runtime.clone()?,
                state.opts.ensure_local_server.clone(),
                state.opts.state_dir.clone(),
            ))
        })
        .flatten()
    };
    let Some((runtime, starter, state_dir)) = info else {
        return;
    };

    let rt_bg = Arc::clone(&runtime);
    let spawn_res = std::thread::Builder::new()
        .name("dorat-local-start".to_string())
        .spawn(move || {
            let result = match starter {
                Some(start_fn) => start_fn(),
                None => Ok(Endpoint::Local { state_dir }),
            };
            match result {
                Ok(ep) => {
                    rt_bg.switch_to_local(ep);
                }
                Err(msg) => {
                    let lang = rt_bg.resolved_language();
                    let summary = tf(lang, StrKey::RemoteErrStartLocalFailed, &[("detail", &msg)]);
                    rt_bg.set_remote_connect_error(summary, String::new(), false);
                }
            }
        });
    if let Err(e) = spawn_res {
        let lang = runtime.resolved_language();
        let detail = e.to_string();
        let summary = tf(
            lang,
            StrKey::RemoteErrStartLocalFailed,
            &[("detail", &detail)],
        );
        runtime.set_remote_connect_error(summary, String::new(), false);
    }
}

fn dispatch_single_instance_cmds(hwnd: HWND) {
    let cmds: Vec<SingleInstanceCmd> = SINGLE_INSTANCE_QUEUE
        .get()
        .map(|q| {
            q.lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain(..)
                .collect()
        })
        .unwrap_or_default();
    for cmd in cmds {
        match cmd {
            SingleInstanceCmd::Activate => {
                focus_window(hwnd);
            }
            SingleInstanceCmd::ConnectRemote { url, password } => {
                focus_window(hwnd);
                apply_switch_to_remote(hwnd, url, password);
            }
        }
    }
}

pub fn register_window_class() -> Result<(), GuiError> {
    let already = CLASS_REGISTERED.with(|flag| *flag.borrow());
    if already {
        return Ok(());
    }

    let hinstance = current_hinstance()?;
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let (icon_big, icon_sm) = load_app_icons(hinstance);

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: icon_big,
        hCursor: cursor,
        hbrBackground: Default::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: WINDOW_CLASS_NAME,
        hIconSm: icon_sm,
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(GuiError::Platform("RegisterClassExW failed".to_string()));
    }

    CLASS_REGISTERED.with(|flag| *flag.borrow_mut() = true);
    Ok(())
}

struct CreateInit {
    state: Option<Box<RefCell<WindowState>>>,
}

pub fn spawn_window(opts: GuiLaunchOpts) -> Result<HWND, GuiError> {
    // Strict single-window foreground GUI: never create a 2nd window when one already exists.
    let existing = ACTIVE_WINDOWS.with(|list| list.borrow().first().copied());
    if let Some(raw) = existing {
        let hwnd = HWND(raw as *mut c_void);
        focus_window(hwnd);
        return Ok(hwnd);
    }

    let hinstance = current_hinstance()?;
    let (config, _warnings) = load_config_lenient(&opts.config_path);
    let geom_path = opts.history_dir.join("window.json");
    let saved_geom = match load_window_geometry(&geom_path) {
        Ok(opt) => opt,
        Err(err) => {
            tracing::warn!(
                path = %geom_path.display(),
                error = %err,
                "ignoring corrupt or invalid window.json"
            );
            None
        }
    };
    let cascade_index = ACTIVE_WINDOWS.with(|list| list.borrow().len());

    // Ownership transfer slot: `WM_NCCREATE` moves `Box<RefCell<WindowState>>` into
    // `GWLP_USERDATA`; if creation fails before `WM_NCCREATE`, `init` drops it cleanly.
    let mut init = CreateInit {
        state: Some(Box::new(RefCell::new(WindowState::new(opts, config)))),
    };

    // Always create with WS_EX_NOREDIRECTIONBITMAP so DirectComposition owns presentation
    // permanently and dynamic `opacity` changes in Settings never recreate HWND.
    // Keep initially hidden until D3D11 + DirectComposition render the first frame cleanly.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            WINDOW_CLASS_NAME,
            w!("dorat"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            DEFAULT_WIN_W_DIP as i32,
            DEFAULT_WIN_H_DIP as i32,
            None,
            None,
            Some(hinstance),
            Some(&mut init as *mut CreateInit as *const c_void),
        )
    };

    let hwnd = match hwnd {
        Ok(h) if !h.is_invalid() => h,
        Ok(_) => {
            return Err(GuiError::Platform(
                "CreateWindowExW returned invalid HWND".to_string(),
            ));
        }
        Err(e) => {
            return Err(GuiError::Platform(format!("CreateWindowExW failed: {e}")));
        }
    };

    // Initialize DWM frame extension, D3D11/DirectComposition renderer, and ClientRuntime.
    let init_res = unsafe {
        with_state_mut(hwnd, |state| state.initialize_after_create(hwnd)).unwrap_or_else(|| {
            Err(GuiError::Platform(
                "window state missing after CreateWindowExW".to_string(),
            ))
        })
    };

    if let Err(err) = init_res {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(err);
    }

    ACTIVE_WINDOWS.with(|list| list.borrow_mut().push(hwnd.0 as isize));
    PRIMARY_WINDOW_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

    let mut show_cmd = SW_SHOW;
    if let Some(saved) = saved_geom {
        let (min_w_px, min_h_px) = unsafe {
            with_state_ref(hwnd, |state| state.min_track_size_px()).unwrap_or((640, 400))
        };
        let monitors = enumerate_monitor_work_areas();
        let clamped = clamp_geometry_to_monitors(
            &saved,
            &monitors,
            f64::from(min_w_px),
            f64::from(min_h_px),
            cascade_index,
        );
        unsafe {
            with_state_mut(hwnd, |state| {
                state.last_normal_rect =
                    Some((clamped.x, clamped.y, clamped.width, clamped.height));
            });
            let _ = SetWindowPos(
                hwnd,
                None,
                clamped.x.round() as i32,
                clamped.y.round() as i32,
                clamped.width.round() as i32,
                clamped.height.round() as i32,
                SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        enforce_min_window_size_if_needed(hwnd);
        if clamped.maximized {
            show_cmd = SW_MAXIMIZE;
        }
    } else {
        // Ensure initial window meets the desktop 80×25 minimum at current DPI & font size.
        enforce_min_window_size_if_needed(hwnd);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }

    unsafe {
        let _ = ShowWindow(hwnd, show_cmd);
        with_state_mut(hwnd, |state| {
            state.geometry_ready = true;
            let _ = state.capture_current_geometry();
        });
    }

    sync_window_taskbar_icon(hwnd);
    dispatch_single_instance_cmds(hwnd);

    Ok(hwnd)
}

fn current_hinstance() -> Result<HINSTANCE, GuiError> {
    let module: HMODULE = unsafe {
        GetModuleHandleW(None)
            .map_err(|e| GuiError::Platform(format!("GetModuleHandleW failed: {e}")))?
    };
    Ok(HINSTANCE(module.0))
}

/// Safe scoped helpers for borrowing `Box<RefCell<WindowState>>` stored in `GWLP_USERDATA`.
/// Callers MUST drop the borrow (exit the closure) before invoking any reentrant Win32 API.
unsafe fn with_state_mut<R>(hwnd: HWND, f: impl FnOnce(&mut WindowState) -> R) -> Option<R> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WindowState> };
    if ptr.is_null() {
        return None;
    }
    let cell = unsafe { &*ptr };
    match cell.try_borrow_mut() {
        Ok(mut guard) => Some(f(&mut guard)),
        Err(_) => {
            tracing::warn!("skipped reentrant mutable borrow of WindowState");
            None
        }
    }
}

unsafe fn with_state_ref<R>(hwnd: HWND, f: impl FnOnce(&WindowState) -> R) -> Option<R> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WindowState> };
    if ptr.is_null() {
        return None;
    }
    let cell = unsafe { &*ptr };
    match cell.try_borrow() {
        Ok(guard) => Some(f(&guard)),
        Err(_) => {
            tracing::warn!("skipped reentrant shared borrow of WindowState");
            None
        }
    }
}

fn kill_window_timers(hwnd: HWND) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_WAKE_RETRY);
        let _ = KillTimer(Some(hwnd), TIMER_SYNC_HOLD);
        let _ = KillTimer(Some(hwnd), TIMER_OCCLUSION);
        let _ = KillTimer(Some(hwnd), TIMER_SAVE_GEOMETRY);
        let _ = KillTimer(Some(hwnd), TIMER_STATUS_ANIM);
        let _ = KillTimer(Some(hwnd), TIMER_POWER_DEBOUNCE);
        let _ = KillTimer(Some(hwnd), TIMER_FRAME_PACE);
    }
}

fn enumerate_monitor_work_areas() -> Vec<MonitorWorkArea> {
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<(bool, MonitorWorkArea)>) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
            let area = MonitorWorkArea::new(
                f64::from(mi.rcWork.left),
                f64::from(mi.rcWork.top),
                f64::from(mi.rcWork.right - mi.rcWork.left),
                f64::from(mi.rcWork.bottom - mi.rcWork.top),
            );
            if area.is_valid() {
                let is_primary = (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
                list.push((is_primary, area));
            }
        }
        BOOL(1)
    }

    let mut raw: Vec<(bool, MonitorWorkArea)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut raw as *mut Vec<(bool, MonitorWorkArea)> as isize),
        );
    }
    raw.sort_by_key(|(is_primary, _)| !*is_primary);
    raw.into_iter().map(|(_, area)| area).collect()
}

fn apply_client_cursor(hand: bool) {
    unsafe {
        let cursor_id = if hand { IDC_HAND } else { IDC_ARROW };
        if let Ok(cursor) = LoadCursorW(None, cursor_id) {
            let _ = SetCursor(Some(cursor));
        }
    }
}

/// Enlarges the window (if not maximized) when its current client area is smaller than the
/// desktop `80×25` minimum track size (e.g. after a font size increase, DPI change, or exit
/// banner appearing). Must be called OUTSIDE any `RefCell<WindowState>` borrow.
fn enforce_min_window_size_if_needed(hwnd: HWND) {
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return;
    }
    let target = unsafe {
        with_state_ref(hwnd, |state| {
            let (min_w_px, min_h_px) = state.min_track_size_px();
            let cur_w = state.phys_w as i32;
            let cur_h = state.phys_h as i32;
            if cur_w < min_w_px || cur_h < min_h_px {
                Some((cur_w.max(min_w_px), cur_h.max(min_h_px)))
            } else {
                None
            }
        })
        .flatten()
    };
    if let Some((target_w, target_h)) = target {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                target_w,
                target_h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

enum NotificationOp {
    Deliver {
        title: String,
        subtitle: Option<String>,
        body: String,
        slot_id: Option<String>,
    },
    Withdraw(Vec<String>),
}

#[derive(Default)]
struct WakeDeferred {
    open_new_window: bool,
    close_self: bool,
    quit_all: bool,
    minimize_self: bool,
    enforce_min_size: bool,
    request_font_list: bool,
    request_all_font_list: bool,
    cursor_update: Option<bool>,
    bell: bool,
    notification_ops: Vec<NotificationOp>,
    clipboard_texts: Vec<String>,
    open_paths: Vec<PathBuf>,
    open_local_paths: Vec<PathBuf>,
    external_urls: Vec<String>,
    switch_to_local: bool,
    switch_to_remote: Option<(NormalizedRemoteUrl, String)>,
    park_remote: bool,
}

enum KeyDeferred {
    None,
    CopyClipboard(String),
    PasteClipboard { text_only: bool },
}

#[derive(Clone, Copy)]
enum MouseDeferred {
    None,
    SetCapture,
    ReleaseCapture,
}

struct NcUpDeferred {
    handled: bool,
    show_cmd: Option<SHOW_WINDOW_CMD>,
    post_close: bool,
}

struct WindowState {
    opts: GuiLaunchOpts,
    config: Config,
    font_preview: Option<String>,
    preview_ui_font_family: Option<String>,
    committed_cell_dip: (f32, f32),
    preview_resized_dirty: bool,
    hwnd: HWND,
    dpi: u32,
    dpi_scale: f32,
    phys_w: u32,
    phys_h: u32,
    renderer: Option<D3d11Renderer>,
    runtime: Option<Arc<ClientRuntime>>,
    wake_pending: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    current_app_icon_idx: Option<u8>,
    icon_big: Option<HICON>,
    icon_small: Option<HICON>,
    current_dpi: u32,

    submitted_gen: u64,
    submitted_key: Option<RenderKey>,
    needs_surface_repaint: bool,
    occlusion_timer_armed: bool,
    sync_hold_timer_armed: bool,
    status_anim_timer_armed: bool,
    power_debounce_timer_armed: bool,
    frame_pace_timer_armed: bool,
    power_policy: PowerPolicyState,
    last_present_at: Option<Instant>,
    bypass_next_frame_pace: bool,
    minimized: bool,
    hand_cursor_active: bool,
    geometry_ready: bool,
    geometry_save_dirty: bool,
    geometry_flushed_on_close: bool,
    quit_confirmed: bool,
    last_normal_rect: Option<(f64, f64, f64, f64)>,

    last_chrome: ChromeLayout,
    last_snapped_grid: SnappedGrid,
    last_cursor_dip: (f32, f32, f32, f32),
    last_mouse_px: (f32, f32),
    in_size_move: bool,
    focused: bool,
    mouse_buttons_down: u8,
    terminal_mouse_captured: bool,
    new_tab_press_captured: bool,
    pressed_caption_btn: Option<isize>,
    tracking_nc_mouse: bool,
    tracking_client_mouse: bool,

    ime_preedit: Option<String>,
    pending_high_surrogate: Option<u16>,
    suppress_next_char: bool,
    last_keydown_ghostty: i32,
    last_keydown_unshifted: u32,
    wheel_accum: i32,
    dragging_tab_id: Option<String>,
}

impl WindowState {
    fn new(opts: GuiLaunchOpts, config: Config) -> Self {
        let power_saving_mode = config.power_saving_mode;
        let topbar_metrics = TopBarMetrics::for_ui_font_size(config.ui_font_size, false);
        let default_chrome = ChromeLayout::compute(
            PlatformChrome::Windows,
            DEFAULT_WIN_W_DIP,
            DEFAULT_WIN_H_DIP,
            &ChromeViewState {
                config: config.clone(),
                metrics: topbar_metrics,
                ..ChromeViewState::default()
            },
        );
        Self {
            opts,
            config,
            font_preview: None,
            preview_ui_font_family: None,
            committed_cell_dip: (8.0, 16.0),
            preview_resized_dirty: false,
            hwnd: HWND::default(),
            dpi: 96,
            dpi_scale: 1.0,
            phys_w: DEFAULT_WIN_W_DIP as u32,
            phys_h: DEFAULT_WIN_H_DIP as u32,
            renderer: None,
            runtime: None,
            wake_pending: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            current_app_icon_idx: None,
            icon_big: None,
            icon_small: None,
            current_dpi: 96,
            submitted_gen: 0,
            submitted_key: None,
            needs_surface_repaint: true,
            occlusion_timer_armed: false,
            sync_hold_timer_armed: false,
            status_anim_timer_armed: false,
            power_debounce_timer_armed: false,
            frame_pace_timer_armed: false,
            power_policy: PowerPolicyState::new(
                power_saving_mode,
                power::read_system_power_snapshot(),
            ),
            last_present_at: None,
            bypass_next_frame_pace: true,
            minimized: false,
            hand_cursor_active: false,
            geometry_ready: false,
            geometry_save_dirty: false,
            geometry_flushed_on_close: false,
            quit_confirmed: false,
            last_normal_rect: None,
            last_chrome: default_chrome,
            last_snapped_grid: SnappedGrid::default(),
            last_cursor_dip: (0.0, topbar_metrics.height_pt, 8.0, 16.0),
            last_mouse_px: (0.0, 0.0),
            in_size_move: false,
            focused: true,
            mouse_buttons_down: 0,
            terminal_mouse_captured: false,
            new_tab_press_captured: false,
            pressed_caption_btn: None,
            tracking_nc_mouse: false,
            tracking_client_mouse: false,
            ime_preedit: None,
            pending_high_surrogate: None,
            suppress_next_char: false,
            last_keydown_ghostty: 0,
            last_keydown_unshifted: 0,
            wheel_accum: 0,
            dragging_tab_id: None,
        }
    }

    fn active_font_family(&self) -> &str {
        self.font_preview
            .as_deref()
            .unwrap_or(self.config.font_family.as_str())
    }

    fn active_ui_font_family(&self) -> &str {
        self.preview_ui_font_family
            .as_deref()
            .unwrap_or(self.config.ui_font_family.as_str())
    }

    fn sync_ui_font_metrics_to_runtime(&self) {
        if let (Some(renderer), Some(rt)) = (&self.renderer, &self.runtime) {
            rt.set_ui_font_metrics_table(renderer.ui_font_advance_metrics());
        }
    }

    fn capture_current_geometry(&mut self) -> Option<WindowGeometry> {
        if !self.geometry_ready {
            return None;
        }
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        if !is_maximized && !self.minimized {
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
                let w = f64::from(rc.right - rc.left);
                let h = f64::from(rc.bottom - rc.top);
                let x = f64::from(rc.left);
                let y = f64::from(rc.top);
                if w > 0.0 && h > 0.0 && x > -30_000.0 && y > -30_000.0 {
                    self.last_normal_rect = Some((x, y, w, h));
                }
            }
        }
        let (x, y, width, height) = self.last_normal_rect?;
        Some(WindowGeometry {
            x,
            y,
            width,
            height,
            maximized: is_maximized,
            screen_hint: None,
        })
    }

    fn schedule_geometry_save(&mut self) {
        if !self.geometry_ready {
            return;
        }
        let _ = self.capture_current_geometry();
        self.geometry_save_dirty = true;
        unsafe {
            let _ = SetTimer(
                Some(self.hwnd),
                TIMER_SAVE_GEOMETRY,
                SAVE_GEOMETRY_DEBOUNCE_MS,
                None,
            );
        }
    }

    fn flush_geometry_save(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_SAVE_GEOMETRY);
        }
        self.geometry_save_dirty = false;
        let Some(geom) = self.capture_current_geometry() else {
            return;
        };
        let path = self.opts.history_dir.join("window.json");
        if let Err(err) = save_window_geometry(&path, &geom) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to save window.json"
            );
        }
    }

    fn initialize_after_create(&mut self, hwnd: HWND) -> Result<(), GuiError> {
        self.hwnd = hwnd;
        self.refresh_dpi_and_client_rect();

        // Extend 1px DWM frame into client area for native shadow & minimal fused top border.
        extend_dwm_frame_top_1px(hwnd);
        self.apply_dwm_dark_mode();
        // Enable native OS file drag-and-drop (Track 3: WM_DROPFILES).
        unsafe {
            DragAcceptFiles(hwnd, true);
        }

        // Start IPC connection & StateSnapshot sync in parallel with D3D11/DirectWrite init so
        // the very first rendered frame already has workspaces and tabs loaded.
        let (endpoint, client_kind) = build_client_endpoint(&self.opts.endpoint);
        let wake_hwnd_raw = hwnd.0 as isize;
        let wake_pending = Arc::clone(&self.wake_pending);
        let alive = Arc::clone(&self.alive);
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            if !wake_pending.swap(true, Ordering::SeqCst) {
                let target = HWND(wake_hwnd_raw as *mut c_void);
                let res = unsafe { PostMessageW(Some(target), WM_WAKE, WPARAM(0), LPARAM(0)) };
                if res.is_err() {
                    // Never allow `wake_pending` to lock permanently `true` if the Win32 queue
                    // rejects `PostMessageW`; immediately clear and arm a 16ms retry timer.
                    wake_pending.store(false, Ordering::SeqCst);
                    if alive.load(Ordering::SeqCst) {
                        unsafe {
                            let _ = SetTimer(Some(target), TIMER_WAKE_RETRY, WAKE_RETRY_MS, None);
                        }
                    }
                }
            }
        });

        let runtime = Arc::new(
            ClientRuntime::spawn_with_state_dir(
                endpoint,
                client_kind,
                self.opts.config_path.clone(),
                self.opts.state_dir.clone(),
                self.config.clone(),
                waker,
            )
            .map_err(|e| GuiError::Client(e.to_string()))?,
        );

        let renderer = D3d11Renderer::new_with_ui_font(
            hwnd,
            self.phys_w,
            self.phys_h,
            self.dpi_scale,
            &self.config.font_family,
            self.config.font_size,
            &self.config.ui_font_family,
            self.config.ui_font_size,
        )?;
        let initial_metrics = renderer.font_metrics();
        let ui_m = renderer.ui_font_advance_metrics();
        self.committed_cell_dip = (initial_metrics.cell_w_dip, initial_metrics.cell_h_dip);
        self.renderer = Some(renderer);

        runtime.set_ui_font_metrics_table(ui_m);
        let (view_px, cell_px) = self.terminal_metrics_px();
        runtime.on_window_resize(view_px, cell_px);
        self.runtime = Some(runtime);
        self.reconcile_power_immediate();

        self.needs_surface_repaint = true;
        let _ = self.render_if_needed(true);
        Ok(())
    }

    fn refresh_dpi_and_client_rect(&mut self) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        self.dpi = if dpi > 0 { dpi } else { 96 };
        self.dpi_scale = (self.dpi as f32 / 96.0).max(0.5);

        let mut rc = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rc) }.is_ok() {
            self.phys_w = (rc.right - rc.left).max(1) as u32;
            self.phys_h = (rc.bottom - rc.top).max(1) as u32;
        }
    }

    fn win_size_dip(&self) -> (f32, f32) {
        (
            (self.phys_w as f32 / self.dpi_scale).max(1.0),
            (self.phys_h as f32 / self.dpi_scale).max(1.0),
        )
    }

    fn cell_size_dip(&self) -> (f32, f32) {
        self.renderer
            .as_ref()
            .map(|r| {
                let m = r.font_metrics();
                (m.cell_w_dip, m.cell_h_dip)
            })
            .unwrap_or((8.0, 16.0))
    }

    fn committed_cell_size_dip(&self) -> (f32, f32) {
        if self.font_preview.is_some() {
            self.committed_cell_dip
        } else {
            self.cell_size_dip()
        }
    }

    fn has_exit_banner(&self) -> bool {
        self.runtime.as_ref().map_or(
            self.last_chrome.exit_banner.is_some(),
            |rt| rt.active_tab_has_exit_banner(),
        )
    }

    /// Computes the exact minimum physical window track size `(width_px, height_px)` enforcing
    /// `80×25` unscaled desktop terminal cells plus chrome, padding, and optional exit banner.
    fn min_track_size_px(&self) -> (i32, i32) {
        let (cell_w_pt, cell_h_pt) = self.committed_cell_size_dip();
        let (min_w_pt, min_h_pt) = min_desktop_window_size(
            TopBarMetrics::for_ui_font_size(self.config.ui_font_size, false),
            cell_w_pt,
            cell_h_pt,
            self.has_exit_banner(),
        );
        let min_w_px = ((min_w_pt * self.dpi_scale).ceil() as i32).max(100);
        let min_h_px = ((min_h_pt * self.dpi_scale).ceil() as i32).max(100);
        (min_w_px, min_h_px)
    }

    /// Computes the exact logical terminal viewport `(w_dip, h_dip)` consistent with
    /// `ChromeLayout::compute`: subtracts top bar, optional exit banner, top/bottom padding,
    /// and left/right side padding.
    fn terminal_viewport_dip_for_banner(&self, has_exit_banner: bool) -> (f32, f32) {
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let topbar = TopBarMetrics::for_ui_font_size(self.config.ui_font_size, false);
        let bar_h = topbar.height_pt;
        let banner_h = if has_exit_banner {
            topbar.exit_banner_h_pt
        } else {
            0.0
        };
        let term_w_dip = (win_w_dip - TERMINAL_SIDE_PADDING_PT * 2.0).max(1.0);
        let term_h_dip = (win_h_dip
            - bar_h
            - banner_h
            - TERMINAL_TOP_PADDING_PT
            - TERMINAL_BOTTOM_PADDING_PT)
            .max(1.0);
        (term_w_dip, term_h_dip)
    }

    fn terminal_metrics_px_for_banner(&self, has_exit_banner: bool) -> ((f32, f32), (f32, f32)) {
        let (term_w_dip, term_h_dip) = self.terminal_viewport_dip_for_banner(has_exit_banner);
        let view_w_px = (term_w_dip * self.dpi_scale).max(1.0);
        let view_h_px = (term_h_dip * self.dpi_scale).max(1.0);
        let (cell_w_px, cell_h_px) = self
            .renderer
            .as_ref()
            .map(|r| {
                let m = r.font_metrics();
                (m.cell_w_px, m.cell_h_px)
            })
            .unwrap_or((8.0 * self.dpi_scale, 16.0 * self.dpi_scale));
        ((view_w_px, view_h_px), (cell_w_px, cell_h_px))
    }

    fn terminal_metrics_px(&self) -> ((f32, f32), (f32, f32)) {
        self.terminal_metrics_px_for_banner(self.has_exit_banner())
    }

    fn apply_dwm_dark_mode(&self) {
        let theme = resolve_theme_spec(&self.config.theme, true, &[]);
        let dark_val: BOOL = BOOL(if theme.is_dark() { 1 } else { 0 });
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const BOOL as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
        }
    }

    fn arm_occlusion_timer(&mut self) {
        if !self.occlusion_timer_armed {
            let id = unsafe { SetTimer(Some(self.hwnd), TIMER_OCCLUSION, OCCLUSION_POLL_MS, None) };
            if id != 0 {
                self.occlusion_timer_armed = true;
            }
        }
    }

    fn disarm_occlusion_timer(&mut self) {
        if self.occlusion_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_OCCLUSION);
            }
            self.occlusion_timer_armed = false;
        }
    }

    fn arm_sync_hold_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 1000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_SYNC_HOLD, clamped, None) };
        if id != 0 {
            self.sync_hold_timer_armed = true;
        }
    }

    fn disarm_sync_hold_timer(&mut self) {
        if self.sync_hold_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_SYNC_HOLD);
            }
            self.sync_hold_timer_armed = false;
        }
    }

    fn arm_status_anim_timer(&mut self, interval_ms: u32) {
        let clamped = interval_ms.clamp(1, 1000);
        // P0-2: Unconditionally call `SetTimer` to re-anchor the single-shot wakeup interval so
        // typing (cursor_blink_epoch reset), `+` long-press, and smooth scroll never miss a beat.
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_STATUS_ANIM, clamped, None) };
        if id != 0 {
            self.status_anim_timer_armed = true;
        }
    }

    fn disarm_status_anim_timer(&mut self) {
        if self.status_anim_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_STATUS_ANIM);
            }
            self.status_anim_timer_armed = false;
        }
    }

    fn arm_power_debounce_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 5_000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_POWER_DEBOUNCE, clamped, None) };
        if id != 0 {
            self.power_debounce_timer_armed = true;
        }
    }

    fn disarm_power_debounce_timer(&mut self) {
        if self.power_debounce_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_POWER_DEBOUNCE);
            }
            self.power_debounce_timer_armed = false;
        }
    }

    fn arm_frame_pace_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 1000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME_PACE, clamped, None) };
        if id != 0 {
            self.frame_pace_timer_armed = true;
        }
    }

    fn disarm_frame_pace_timer(&mut self) {
        if self.frame_pace_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_FRAME_PACE);
            }
            self.frame_pace_timer_armed = false;
        }
    }

    fn is_window_hidden_or_iconic(&self) -> bool {
        if self.minimized || self.occlusion_timer_armed {
            return true;
        }
        if self.hwnd.0.is_null() {
            return false;
        }
        unsafe { IsIconic(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() }
    }

    fn effective_power_tier(&self) -> PowerTier {
        if self.config.power_saving_mode == PowerSavingMode::Off {
            return PowerTier::Full;
        }
        if self.is_window_hidden_or_iconic() {
            return PowerTier::Saver;
        }
        self.power_policy.tier()
    }

    fn sync_power_tier_to_runtime(&mut self) {
        let tier = self.effective_power_tier();
        if let Some(rt) = &self.runtime
            && rt.power_tier() != tier
        {
            rt.set_power_tier(tier);
        }
        if tier.targets().min_frame_interval_ms == 0 {
            self.disarm_frame_pace_timer();
        }
    }

    fn sync_power_debounce_timer(&mut self, deadline: Option<Instant>, now: Instant) {
        match deadline {
            Some(dl) => {
                let ms = dl
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, 5_000) as u32;
                self.arm_power_debounce_timer(ms);
            }
            None => self.disarm_power_debounce_timer(),
        }
    }

    fn reconcile_power_immediate(&mut self) {
        let snap = power::read_system_power_snapshot();
        let _ = self.power_policy.apply_immediate(snap);
        self.disarm_power_debounce_timer();
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    fn handle_power_status_change(&mut self) {
        let now = Instant::now();
        let snap = power::read_system_power_snapshot();
        let upd = self.power_policy.update_snapshot(snap, now);
        self.sync_power_debounce_timer(upd.debounce_deadline, now);
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    fn handle_power_debounce_timer(&mut self) {
        self.disarm_power_debounce_timer();
        let now = Instant::now();
        let upd = self.power_policy.flush_debounce(now);
        self.sync_power_debounce_timer(upd.debounce_deadline, now);
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    fn sync_status_anim_timer(&mut self) {
        let desired_ms = if self.minimized || self.occlusion_timer_armed {
            self.runtime
                .as_ref()
                .and_then(|rt| rt.next_modal_timer_delay_ms())
                .map(|ms| ms.clamp(1, 1000) as u32)
        } else {
            self.runtime
                .as_ref()
                .and_then(|rt| rt.next_animation_delay_ms())
                .map(|ms| ms.clamp(1, 1000) as u32)
        };
        match desired_ms {
            Some(ms) => self.arm_status_anim_timer(ms),
            None => self.disarm_status_anim_timer(),
        }
    }

    fn rebuild_renderer(&mut self) -> bool {
        // Release the existing DirectComposition target FIRST so `CreateTargetForHwnd` does not
        // fail with `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED`.
        self.renderer = None;
        self.refresh_dpi_and_client_rect();
        let font_family = self.active_font_family().to_string();
        let ui_font_family = self.active_ui_font_family().to_string();
        match D3d11Renderer::new_with_ui_font(
            self.hwnd,
            self.phys_w,
            self.phys_h,
            self.dpi_scale,
            &font_family,
            self.config.font_size,
            &ui_font_family,
            self.config.ui_font_size,
        ) {
            Ok(renderer) => {
                let ui_m = renderer.ui_font_advance_metrics();
                self.renderer = Some(renderer);
                if let Some(rt) = &self.runtime {
                    rt.set_ui_font_metrics_table(ui_m);
                }
                self.needs_surface_repaint = true;
                if self.font_preview.is_some() {
                    self.preview_resized_dirty = true;
                } else {
                    self.committed_cell_dip = self.cell_size_dip();
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.on_window_resize(view_px, cell_px);
                    }
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to rebuild D3D11 renderer");
                false
            }
        }
    }

    /// Two-phase non-destructive scene preparation & presentation.
    ///
    /// Advances `submitted_gen`/`submitted_key` and clears `needs_surface_repaint` ONLY when
    /// `D3d11Renderer::render()` returns `Ok(PresentOutcome::Presented)`. Returns `true` when
    /// an abnormal-exit banner newly appeared so the caller can enforce the updated min height
    /// outside the `RefCell` borrow.
    fn render_if_needed(&mut self, force: bool) -> bool {
        if self.minimized || (!force && self.occlusion_timer_armed) {
            if force {
                self.needs_surface_repaint = true;
            }
            self.disarm_frame_pace_timer();
            self.sync_status_anim_timer();
            return false;
        }

        let bypass_pace = std::mem::take(&mut self.bypass_next_frame_pace) || force;
        let force_render = force || self.needs_surface_repaint;
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let (cell_w_dip, cell_h_dip) = self.cell_size_dip();
        let preedit = self.ime_preedit.as_deref();
        let now = Instant::now();

        let min_frame_interval_ms = self.effective_power_tier().targets().min_frame_interval_ms;
        let pace_delay_ms = if !bypass_pace && min_frame_interval_ms > 0 {
            self.last_present_at.and_then(|last| {
                let target = Duration::from_millis(min_frame_interval_ms);
                let elapsed = now.saturating_duration_since(last);
                if elapsed < target {
                    Some((target - elapsed).as_millis().clamp(1, 1000) as u32)
                } else {
                    None
                }
            })
        } else {
            None
        };

        let (prepared, sync_deadline, skipped_clean, deferred_by_pace) = {
            let Some(rt) = &self.runtime else {
                self.disarm_frame_pace_timer();
                self.disarm_status_anim_timer();
                return false;
            };
            if !force_render {
                let key = rt.make_render_key_at(
                    PlatformChrome::Windows,
                    win_w_dip,
                    win_h_dip,
                    self.dpi_scale,
                    cell_w_dip,
                    cell_h_dip,
                    preedit,
                    now,
                );
                if !rt.has_pending_render(self.submitted_gen, self.submitted_key.as_ref(), &key) {
                    (None, None, true, false)
                } else if pace_delay_ms.is_some() {
                    (None, None, false, true)
                } else {
                    let prepared = rt.prepare_scene_at(
                        PlatformChrome::Windows,
                        win_w_dip,
                        win_h_dip,
                        self.dpi_scale,
                        cell_w_dip,
                        cell_h_dip,
                        preedit,
                        self.submitted_gen,
                        self.submitted_key.as_ref(),
                        false,
                        now,
                    );
                    let deadline = if prepared.is_none() {
                        rt.sync_hold_deadline_at(now)
                    } else {
                        None
                    };
                    (prepared, deadline, false, false)
                }
            } else if pace_delay_ms.is_some() {
                (None, None, false, true)
            } else {
                let prepared = rt.prepare_scene_at(
                    PlatformChrome::Windows,
                    win_w_dip,
                    win_h_dip,
                    self.dpi_scale,
                    cell_w_dip,
                    cell_h_dip,
                    preedit,
                    self.submitted_gen,
                    self.submitted_key.as_ref(),
                    true,
                    now,
                );
                let deadline = if prepared.is_none() {
                    rt.sync_hold_deadline_at(now)
                } else {
                    None
                };
                (prepared, deadline, false, false)
            }
        };

        if deferred_by_pace {
            if let Some(ms) = pace_delay_ms {
                self.arm_frame_pace_timer(ms);
            }
            self.sync_status_anim_timer();
            return false;
        }

        if skipped_clean {
            self.disarm_frame_pace_timer();
            self.sync_status_anim_timer();
            return false;
        }

        let Some(prepared) = prepared else {
            if let Some(deadline) = sync_deadline {
                let ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, 1000) as u32;
                self.arm_sync_hold_timer(ms);
            }
            self.sync_status_anim_timer();
            return false;
        };

        self.disarm_sync_hold_timer();

        let had_banner = self.last_chrome.exit_banner.is_some();
        self.last_chrome = prepared.scene.chrome.clone();
        self.last_snapped_grid = prepared.scene.terminal_snapped_grid;
        let now_banner = self.last_chrome.exit_banner.is_some();
        let banner_appeared = !had_banner && now_banner;
        if had_banner != now_banner && self.font_preview.is_none() {
            let (view_px, cell_px) = self.terminal_metrics_px_for_banner(now_banner);
            if let Some(rt) = &self.runtime {
                rt.on_window_resize(view_px, cell_px);
            }
        }
        self.update_cursor_anchor_from_scene(&prepared.scene);

        if self.renderer.is_none() && !self.rebuild_renderer() {
            self.needs_surface_repaint = true;
            self.arm_occlusion_timer();
            self.disarm_frame_pace_timer();
            self.sync_power_tier_to_runtime();
            self.disarm_status_anim_timer();
            return banner_appeared;
        }

        let outcome = self
            .renderer
            .as_mut()
            .expect("renderer ensured above")
            .render(&prepared.scene);

        match outcome {
            Ok(PresentOutcome::Presented) => {
                self.submitted_gen = prepared.dirty_gen;
                self.submitted_key = Some(prepared.key);
                self.needs_surface_repaint = false;
                self.last_present_at = Some(Instant::now());
                self.disarm_frame_pace_timer();
                self.disarm_occlusion_timer();
                self.sync_power_tier_to_runtime();
                self.sync_status_anim_timer();
            }
            Ok(PresentOutcome::Occluded) => {
                self.needs_surface_repaint = true;
                self.disarm_frame_pace_timer();
                self.arm_occlusion_timer();
                self.sync_power_tier_to_runtime();
                self.sync_status_anim_timer();
            }
            Ok(PresentOutcome::DeviceLost) | Err(_) => {
                if let Err(err) = outcome {
                    tracing::warn!(error = %err, "D3D11 frame render failed; rebuilding renderer");
                } else {
                    tracing::warn!("D3D11 device lost during Present; rebuilding renderer");
                }
                self.needs_surface_repaint = true;
                self.disarm_occlusion_timer();
                if self.rebuild_renderer() {
                    let retry = self
                        .renderer
                        .as_mut()
                        .expect("rebuilt renderer present")
                        .render(&prepared.scene);
                    match retry {
                        Ok(PresentOutcome::Presented) => {
                            self.submitted_gen = prepared.dirty_gen;
                            self.submitted_key = Some(prepared.key);
                            self.needs_surface_repaint = false;
                            self.last_present_at = Some(Instant::now());
                            self.disarm_frame_pace_timer();
                            self.disarm_occlusion_timer();
                            self.sync_power_tier_to_runtime();
                            self.sync_status_anim_timer();
                        }
                        Ok(PresentOutcome::Occluded) => {
                            self.needs_surface_repaint = true;
                            self.disarm_frame_pace_timer();
                            self.arm_occlusion_timer();
                            self.sync_power_tier_to_runtime();
                            self.disarm_status_anim_timer();
                        }
                        Ok(PresentOutcome::DeviceLost) | Err(_) => {
                            if let Err(err) = retry {
                                tracing::warn!(
                                    error = %err,
                                    "D3D11 retry render after rebuild failed"
                                );
                            }
                            self.needs_surface_repaint = true;
                            self.disarm_frame_pace_timer();
                            self.arm_occlusion_timer();
                            self.sync_power_tier_to_runtime();
                            self.disarm_status_anim_timer();
                        }
                    }
                } else {
                    self.disarm_frame_pace_timer();
                    self.arm_occlusion_timer();
                    self.sync_power_tier_to_runtime();
                    self.disarm_status_anim_timer();
                }
            }
        }

        banner_appeared
    }

    fn update_cursor_anchor_from_scene(&mut self, scene: &SceneFrame) {
        if let Some(rect) = scene.ime_cursor_rect {
            self.last_cursor_dip = (rect.x, rect.y, rect.w.max(2.0), rect.h.max(12.0));
        } else {
            let vp = scene.chrome.terminal_viewport;
            let tf = scene.terminal_viewport_transform;
            let scaled_cw = (tf.cell_w * tf.scale).max(2.0);
            let scaled_ch = (tf.cell_h * tf.scale).max(12.0);
            self.last_cursor_dip = (vp.x + tf.offset_x, vp.y + tf.offset_y, scaled_cw, scaled_ch);
        }
    }

    fn apply_font_preview_local(
        &mut self,
        preview_opt: Option<String>,
        deferred: &mut WakeDeferred,
    ) {
        match preview_opt {
            Some(font_name) => {
                if self.font_preview.is_none() {
                    self.committed_cell_dip = self.cell_size_dip();
                    self.preview_resized_dirty = false;
                }
                if self.font_preview.as_deref() == Some(font_name.as_str()) {
                    return;
                }
                self.font_preview = Some(font_name);
                let target_family = self.active_font_family().to_string();
                if let Some(renderer) = &mut self.renderer
                    && let Err(err) = renderer.update_font(
                        &target_family,
                        self.config.font_size,
                        self.dpi_scale,
                    )
                {
                    tracing::warn!(
                        font_family = %target_family,
                        error = %err,
                        "failed to update DirectWrite font for preview"
                    );
                }
                // Preview must NOT resize the window or emit ResizeTab.
                self.needs_surface_repaint = true;
            }
            None => {
                let was_previewing = self.font_preview.take().is_some();
                let resized_during_preview = std::mem::take(&mut self.preview_resized_dirty);
                if !was_previewing {
                    return;
                }
                let target_family = self.active_font_family().to_string();
                let font_ok = match &mut self.renderer {
                    Some(renderer) => renderer
                        .update_font(&target_family, self.config.font_size, self.dpi_scale)
                        .is_ok(),
                    None => false,
                };
                if !font_ok {
                    tracing::warn!(
                        font_family = %target_family,
                        "failed to restore DirectWrite font after preview; rebuilding renderer"
                    );
                    let _ = self.rebuild_renderer();
                }
                self.committed_cell_dip = self.cell_size_dip();
                if resized_during_preview {
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.on_window_resize(view_px, cell_px);
                    }
                    deferred.enforce_min_size = true;
                }
                self.needs_surface_repaint = true;
            }
        }
    }

    fn apply_ui_font_preview_local(&mut self, preview_opt: Option<String>) {
        match preview_opt {
            Some(font_name) => {
                if self.preview_ui_font_family.as_deref() == Some(font_name.as_str()) {
                    return;
                }
                self.preview_ui_font_family = Some(font_name);
                let target_family = self.active_ui_font_family().to_string();
                let ui_ok = match &mut self.renderer {
                    Some(renderer) => {
                        let res = renderer.update_ui_font(
                            &target_family,
                            self.config.ui_font_size,
                            self.dpi_scale,
                        );
                        if let Err(err) = &res {
                            tracing::warn!(
                                ui_font_family = %target_family,
                                error = %err,
                                "failed to update DirectWrite UI font for preview"
                            );
                        }
                        res.is_ok()
                    }
                    None => false,
                };
                if ui_ok {
                    self.sync_ui_font_metrics_to_runtime();
                }
                // UI font preview must NEVER resize the window or emit terminal ResizeTab.
                self.needs_surface_repaint = true;
            }
            None => {
                if self.preview_ui_font_family.take().is_none() {
                    return;
                }
                let target_family = self.active_ui_font_family().to_string();
                let ui_ok = match &mut self.renderer {
                    Some(renderer) => renderer
                        .update_ui_font(&target_family, self.config.ui_font_size, self.dpi_scale)
                        .is_ok(),
                    None => false,
                };
                if !ui_ok {
                    tracing::warn!(
                        ui_font_family = %target_family,
                        "failed to restore DirectWrite UI font after preview; rebuilding renderer"
                    );
                    let _ = self.rebuild_renderer();
                } else {
                    self.sync_ui_font_metrics_to_runtime();
                }
                self.needs_surface_repaint = true;
            }
        }
    }

    fn handle_wake(&mut self) -> WakeDeferred {
        // Dekker-safe SeqCst store BEFORE draining actions and reading monotonic `dirty_gen`.
        self.wake_pending.store(false, Ordering::SeqCst);
        let actions = match &self.runtime {
            Some(rt) => rt.poll_actions(),
            None => Vec::new(),
        };

        let mut deferred = WakeDeferred::default();
        let mut font_preview_update: Option<Option<String>> = None;
        let mut ui_font_preview_update: Option<Option<String>> = None;
        let mut new_config: Option<Config> = None;

        for action in actions {
            match action {
                ClientAction::Redraw => {
                    // Abolished `Redraw` gate: `render_if_needed(false)` unconditionally checks
                    // `needs_surface_repaint || runtime.has_pending_render(...)`.
                }
                ClientAction::OpenNewWindow => {
                    deferred.open_new_window = true;
                }
                ClientAction::CopyClipboard(text) => {
                    deferred.clipboard_texts.push(text);
                }
                ClientAction::OpenConfigFile(path) => {
                    deferred.open_paths.push(path);
                }
                ClientAction::OpenExternalUrl(url) => {
                    deferred.external_urls.push(url);
                }
                ClientAction::OpenLocalPath(path) => {
                    deferred.open_local_paths.push(path);
                }
                ClientAction::RequestFontList => {
                    deferred.request_font_list = true;
                }
                ClientAction::RequestAllFontList => {
                    deferred.request_all_font_list = true;
                }
                ClientAction::SetFontPreview(opt) => {
                    font_preview_update = Some(opt);
                }
                ClientAction::SetUiFontPreview(opt) => {
                    ui_font_preview_update = Some(opt);
                }
                ClientAction::SetCursorHand(hand) => {
                    self.hand_cursor_active = hand;
                    deferred.cursor_update = Some(hand);
                }
                ClientAction::MinimizeWindow => {
                    deferred.minimize_self = true;
                }
                ClientAction::Bell => {
                    deferred.bell = true;
                }
                ClientAction::Notify {
                    tab_id: _,
                    title,
                    subtitle,
                    body,
                    slot_id,
                } => {
                    tracing::info!(%title, %body, slot_id = ?slot_id, "desktop notification");
                    deferred.notification_ops.push(NotificationOp::Deliver {
                        title,
                        subtitle,
                        body,
                        slot_id,
                    });
                }
                ClientAction::WithdrawNotifications(slots) => {
                    if !slots.is_empty() {
                        deferred
                            .notification_ops
                            .push(NotificationOp::Withdraw(slots));
                    }
                }
                ClientAction::ConfigChanged(cfg) => {
                    new_config = Some(cfg);
                }
                ClientAction::CloseWindow => {
                    deferred.close_self = true;
                }
                ClientAction::QuitGuiOnly | ClientAction::QuitAllDone => {
                    deferred.quit_all = true;
                }
                ClientAction::SwitchToLocalMode => {
                    deferred.switch_to_local = true;
                }
                ClientAction::SwitchToRemoteMode { url, password } => {
                    deferred.switch_to_remote = Some((url, password));
                }
                ClientAction::ParkRemoteTransport => {
                    deferred.park_remote = true;
                }
                ClientAction::RebuildNativeMenus => {
                    // Windows has no native OS menu bar; no-op.
                }
            }
        }

        if let Some(new_cfg) = new_config {
            let clear_preview = matches!(font_preview_update, Some(None));
            if clear_preview {
                font_preview_update = None;
            }
            let clear_ui_preview = matches!(ui_font_preview_update, Some(None));
            if clear_ui_preview {
                ui_font_preview_update = None;
            }
            let family_changed = new_cfg.font_family != self.config.font_family;
            let size_changed = (new_cfg.font_size - self.config.font_size).abs() > 0.01;
            let clearing_preview = clear_preview || family_changed;
            let was_previewing = clearing_preview && self.font_preview.is_some();
            let had_preview_resize =
                clearing_preview && std::mem::take(&mut self.preview_resized_dirty);
            if clearing_preview {
                self.font_preview = None;
            }
            let font_changed = was_previewing || family_changed || size_changed;

            let ui_family_changed = new_cfg.ui_font_family != self.config.ui_font_family;
            let ui_size_changed = (new_cfg.ui_font_size - self.config.ui_font_size).abs() > 0.01;
            let clearing_ui_preview = clear_ui_preview || ui_family_changed;
            let was_ui_previewing = clearing_ui_preview && self.preview_ui_font_family.is_some();
            if clearing_ui_preview {
                self.preview_ui_font_family = None;
            }
            let ui_font_changed = was_ui_previewing || ui_family_changed || ui_size_changed;

            let theme_changed = new_cfg.theme != self.config.theme;
            let power_mode_changed = new_cfg.power_saving_mode != self.config.power_saving_mode;
            self.config = new_cfg;
            if power_mode_changed {
                let _ = self.power_policy.set_mode(self.config.power_saving_mode);
                self.sync_power_tier_to_runtime();
                self.sync_status_anim_timer();
            }

            let mut rebuilt_renderer = false;
            let mut needs_viewport_reconcile = false;
            if font_changed {
                let active_family = self.active_font_family().to_string();
                let font_ok = match &mut self.renderer {
                    Some(renderer) => renderer
                        .update_font(&active_family, self.config.font_size, self.dpi_scale)
                        .is_ok(),
                    None => false,
                };
                if !font_ok {
                    tracing::warn!(
                        "failed to reload DirectWrite font/atlas; rebuilding D3D11 renderer"
                    );
                    rebuilt_renderer = self.rebuild_renderer();
                }
                if self.font_preview.is_none() {
                    self.committed_cell_dip = self.cell_size_dip();
                    needs_viewport_reconcile = true;
                } else {
                    self.preview_resized_dirty = true;
                }
            } else if had_preview_resize && self.font_preview.is_none() {
                self.committed_cell_dip = self.cell_size_dip();
                needs_viewport_reconcile = true;
            }

            if ui_font_changed && !rebuilt_renderer {
                let active_ui_family = self.active_ui_font_family().to_string();
                let ui_ok = match &mut self.renderer {
                    Some(renderer) => renderer
                        .update_ui_font(
                            &active_ui_family,
                            self.config.ui_font_size,
                            self.dpi_scale,
                        )
                        .is_ok(),
                    None => false,
                };
                if !ui_ok {
                    tracing::warn!(
                        "failed to reload DirectWrite UI font/atlas; rebuilding D3D11 renderer"
                    );
                    let _ = self.rebuild_renderer();
                } else {
                    self.sync_ui_font_metrics_to_runtime();
                }
            }

            if ui_size_changed {
                if self.font_preview.is_none() {
                    needs_viewport_reconcile = true;
                } else {
                    self.preview_resized_dirty = true;
                }
            }

            if needs_viewport_reconcile {
                let (view_px, cell_px) = self.terminal_metrics_px();
                if let Some(rt) = &self.runtime {
                    rt.on_window_resize(view_px, cell_px);
                }
                deferred.enforce_min_size = true;
            }
            if theme_changed {
                self.apply_dwm_dark_mode();
            }
            // Opacity / theme / font / UI font changes always trigger a repaint through the
            // two-phase contract without recreating HWND.
            self.needs_surface_repaint = true;
        }

        if let Some(preview_opt) = font_preview_update {
            self.apply_font_preview_local(preview_opt, &mut deferred);
        }
        if let Some(ui_preview_opt) = ui_font_preview_update {
            self.apply_ui_font_preview_local(ui_preview_opt);
        }

        if !deferred.quit_all && !deferred.close_self && self.render_if_needed(false) {
            deferred.enforce_min_size = true;
        }
        deferred
    }

    fn handle_nc_calc_size(&self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if wparam.0 == 0 || lparam.0 == 0 {
            return LRESULT(0);
        }

        let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        if is_maximized {
            let raw = params.rgrc[0];
            let proposed = WinRect::new(raw.left, raw.top, raw.right, raw.bottom);

            let work_area = unsafe {
                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !hmon.is_invalid() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    WinRect::new(
                        mi.rcWork.left,
                        mi.rcWork.top,
                        mi.rcWork.right,
                        mi.rcWork.bottom,
                    )
                } else {
                    WinRect::default()
                }
            };

            let dpi = unsafe { GetDpiForWindow(self.hwnd) };
            let dpi = if dpi > 0 { dpi } else { self.dpi };
            let frame_x = unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) };
            let frame_y = unsafe { GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) };
            let padded_border = unsafe { GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) };

            let inset = compute_maximize_client_rect(
                proposed,
                work_area,
                frame_x,
                frame_y,
                padded_border,
            );
            params.rgrc[0] = RECT {
                left: inset.left,
                top: inset.top,
                right: inset.right,
                bottom: inset.bottom,
            };
        }

        LRESULT(0)
    }

    fn handle_nc_hit_test(&self, lparam: LPARAM) -> LRESULT {
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };

        let client_x = pt.x as f32 / self.dpi_scale;
        let client_y = pt.y as f32 / self.dpi_scale;
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        let border_px_phys = unsafe {
            GetSystemMetricsForDpi(SM_CXSIZEFRAME, self.dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, self.dpi)
        };
        let border_dip = (border_px_phys as f32 / self.dpi_scale).max(5.0);

        let hit = classify_nc_hit_test(
            client_x,
            client_y,
            win_w_dip,
            win_h_dip,
            is_maximized,
            border_dip,
            &self.last_chrome,
        );
        LRESULT(hit)
    }

    fn apply_dpi_change_before_resize(&mut self, new_dpi: u32) {
        if new_dpi > 0 {
            self.dpi = new_dpi;
            self.dpi_scale = (new_dpi as f32 / 96.0).max(0.5);
        }
        let active_family = self.active_font_family().to_string();
        let active_ui_family = self.active_ui_font_family().to_string();
        let fonts_ok = match &mut self.renderer {
            Some(renderer) => {
                renderer
                    .update_font(&active_family, self.config.font_size, self.dpi_scale)
                    .is_ok()
                    && renderer
                        .update_ui_font(
                            &active_ui_family,
                            self.config.ui_font_size,
                            self.dpi_scale,
                        )
                        .is_ok()
            }
            None => false,
        };
        if !fonts_ok {
            tracing::warn!("failed to reload font on DPI change; rebuilding D3D11 renderer");
            let _ = self.rebuild_renderer();
        } else {
            self.sync_ui_font_metrics_to_runtime();
        }
        self.needs_surface_repaint = true;
    }

    fn finish_dpi_change_after_resize(&mut self) -> bool {
        self.refresh_dpi_and_client_rect();
        let resize_ok = match &mut self.renderer {
            Some(renderer) => renderer.resize(self.phys_w, self.phys_h).is_ok(),
            None => false,
        };
        if !resize_ok {
            let _ = self.rebuild_renderer();
        }
        if self.font_preview.is_some() {
            self.preview_resized_dirty = true;
        } else {
            self.committed_cell_dip = self.cell_size_dip();
            let (view_px, cell_px) = self.terminal_metrics_px();
            if let Some(rt) = &self.runtime {
                rt.on_window_resize(view_px, cell_px);
            }
        }
        self.needs_surface_repaint = true;
        self.render_if_needed(true)
    }

    fn handle_size(&mut self, wparam: WPARAM, lparam: LPARAM) -> bool {
        if wparam.0 == SIZE_MINIMIZED as usize {
            self.minimized = true;
            self.needs_surface_repaint = true;
            self.disarm_frame_pace_timer();
            self.sync_power_tier_to_runtime();
            self.sync_status_anim_timer();
            return false;
        }
        let new_w = (lparam.0 & 0xFFFF) as u32;
        let new_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
        if new_w == 0 || new_h == 0 {
            return false;
        }
        let was_minimized = self.minimized;
        self.minimized = false;
        self.phys_w = new_w;
        self.phys_h = new_h;
        self.needs_surface_repaint = true;
        if was_minimized {
            self.reconcile_power_immediate();
        }

        let resize_ok = match &mut self.renderer {
            Some(renderer) => renderer.resize(new_w, new_h).is_ok(),
            None => false,
        };
        if !resize_ok {
            tracing::warn!("D3D11 swap chain resize failed; rebuilding renderer");
            let _ = self.rebuild_renderer();
        }

        // Report consistent padded terminal viewport metrics to ClientRuntime
        // (suppressed during active font preview to avoid spurious ResizeTab).
        if self.font_preview.is_some() {
            self.preview_resized_dirty = true;
        } else {
            let (view_px, cell_px) = self.terminal_metrics_px();
            if let Some(rt) = &self.runtime {
                rt.on_window_resize(view_px, cell_px);
            }
        }
        if wparam.0 == SIZE_MAXIMIZED as usize
            || (wparam.0 == SIZE_RESTORED as usize && !self.in_size_move)
        {
            self.schedule_geometry_save();
        }
        self.render_if_needed(true)
    }

    fn handle_focus(&mut self, focused: bool) -> bool {
        if self.focused == focused {
            return false;
        }
        self.focused = focused;
        self.bypass_next_frame_pace = true;
        let (view_px, mut cell_px) = self.terminal_metrics_px();
        if self.font_preview.is_some() {
            cell_px = (
                (self.committed_cell_dip.0 * self.dpi_scale).max(1.0),
                (self.committed_cell_dip.1 * self.dpi_scale).max(1.0),
            );
        }
        if !focused {
            self.new_tab_press_captured = false;
        }
        if let Some(rt) = &self.runtime {
            if !focused {
                rt.on_modifiers_changed(KeyMods::NONE);
                let _ = rt.cancel_new_tab_press();
            }
            rt.on_focus_change(focused, view_px, cell_px);
        }
        if !focused {
            self.sync_status_anim_timer();
        }
        self.render_if_needed(false)
    }

    fn handle_capture_changed(&mut self) {
        let was_captured = self.terminal_mouse_captured;
        self.terminal_mouse_captured = false;
        self.new_tab_press_captured = false;
        self.mouse_buttons_down = 0;
        self.dragging_tab_id = None;
        self.pressed_caption_btn = None;
        if let Some(rt) = &self.runtime {
            let _ = rt.cancel_new_tab_press();
        }
        self.sync_status_anim_timer();
        if was_captured {
            let (px, py) = self.last_mouse_px;
            self.forward_terminal_mouse(MouseAction::Release, Some(MouseButton::Left), px, py);
        }
    }

    fn handle_ime_start_composition(&mut self) {
        self.update_ime_position();
    }

    fn update_ime_position(&self) {
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.0.is_null() {
                return;
            }
            let (cx_dip, cy_dip, cw_dip, ch_dip) = self.last_cursor_dip;
            let x_px = (cx_dip * self.dpi_scale).round() as i32;
            let y_px = (cy_dip * self.dpi_scale).round() as i32;
            let w_px = (cw_dip * self.dpi_scale).round().max(2.0) as i32;
            let h_px = (ch_dip * self.dpi_scale).round().max(12.0) as i32;

            let comp = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: POINT { x: x_px, y: y_px },
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(himc, &comp);

            let cand = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_EXCLUDE,
                ptCurrentPos: POINT {
                    x: x_px,
                    y: y_px + h_px,
                },
                rcArea: RECT {
                    left: x_px,
                    top: y_px,
                    right: x_px + w_px.max(h_px),
                    bottom: y_px + h_px,
                },
            };
            let _ = ImmSetCandidateWindow(himc, &cand);
            let _ = ImmReleaseContext(self.hwnd, himc);
        }
    }

    fn handle_ime_composition(&mut self, lparam: LPARAM) -> bool {
        let flags = lparam.0 as u32;
        let mut handled = false;
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.0.is_null() {
                return false;
            }

            if (flags & GCS_RESULTSTR.0) != 0 {
                let committed = read_ime_string(himc, GCS_RESULTSTR);
                self.ime_preedit = None;
                if !committed.is_empty()
                    && let Some(rt) = &self.runtime
                    && !rt.handle_text_commit(&committed)
                {
                    let unshifted = committed.chars().next().map_or(0, |c| c as u32);
                    rt.send_key(KeyInput {
                        action: KeyAction::Press,
                        key: 0,
                        mods: Mods(0),
                        consumed_mods: Mods(0),
                        composing: false,
                        utf8: committed,
                        unshifted_codepoint: unshifted,
                    });
                }
                handled = true;
            }

            if (flags & GCS_COMPSTR.0) != 0 {
                let text = read_ime_string(himc, GCS_COMPSTR);
                let consumed_by_ui = self.runtime.as_ref().is_some_and(|rt| {
                    if text.is_empty() {
                        rt.clear_text_preedit()
                    } else {
                        rt.handle_text_preedit(&text)
                    }
                });
                if consumed_by_ui {
                    self.ime_preedit = None;
                } else {
                    self.ime_preedit = if text.is_empty() { None } else { Some(text) };
                }
                handled = true;
            }

            let _ = ImmReleaseContext(self.hwnd, himc);
        }

        if handled {
            self.needs_surface_repaint = true;
            let _ = self.render_if_needed(true);
            self.update_ime_position();
        }
        handled
    }

    fn handle_key_down(&mut self, wparam: WPARAM, lparam: LPARAM) -> (bool, KeyDeferred) {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let is_repeat = ((lparam.0 >> 30) & 1) != 0;
        let mods = current_mods();
        let key_mods = KeyMods::from_ghostty_bits(mods.0);
        let ctrl = key_mods.ctrl;
        let alt = key_mods.alt;

        // Let Windows IME consume VK_PROCESSKEY (0xE5) untouched across terminal and UI text fields.
        if vk == 0xE5 {
            self.suppress_next_char = false;
            return (false, KeyDeferred::None);
        }
        self.bypass_next_frame_pace = true;

        // Pure modifier key press: refresh stationary URL hover highlight/cursor, never dispatch chord.
        if is_modifier_vk(vk) {
            if let Some(rt) = &self.runtime {
                rt.on_modifiers_changed(key_mods);
            }
            return (false, KeyDeferred::None);
        }

        let recording = self
            .runtime
            .as_deref()
            .is_some_and(ClientRuntime::is_recording_shortcut);
        let capturing_text = self
            .runtime
            .as_deref()
            .is_some_and(ClientRuntime::is_capturing_text_input);
        let modal_open = self
            .runtime
            .as_deref()
            .is_some_and(ClientRuntime::has_open_modal);

        // Preserve Windows native Alt+F4 single-window close via OS WM_CLOSE (except while recording).
        if !recording
            && vk == 0x73
            && key_mods.alt
            && !key_mods.ctrl
            && !key_mods.super_key
            && !key_mods.shift
        {
            self.suppress_next_char = false;
            return (false, KeyDeferred::None);
        }

        let key_code = win32_vk_to_key_code(u32::from(vk));

        // 1. Settings shortcut recorder captures every mappable non-modifier keystroke.
        if recording {
            if let Some(code) = key_code
                && let Some(rt) = &self.runtime
            {
                let _ = rt.handle_key_event(key_mods, code, false);
            }
            self.suppress_next_char = !is_non_char_terminal_vk(vk);
            return (true, KeyDeferred::None);
        }

        // 2. Focused UI text field (topbar inline tab rename / modal text input):
        //    Route clipboard shortcuts & editing/navigation keys cleanly while letting printable
        //    WM_CHAR events commit through `runtime.handle_text_commit` (zero PTY leakage).
        if capturing_text {
            let is_altgr = key_mods.ctrl && key_mods.alt;
            let is_paste = key_code.is_some_and(|code| {
                (key_mods.ctrl && !key_mods.alt && !key_mods.super_key && code == KeyCode::Char('v'))
                    || self
                        .runtime
                        .as_ref()
                        .and_then(|rt| rt.match_keybinding(key_mods, code))
                        == Some(KeyActionId::Paste)
            });
            if is_paste {
                self.suppress_next_char = !is_non_char_terminal_vk(vk);
                return (true, KeyDeferred::PasteClipboard { text_only: true });
            }

            let is_copy = key_code.is_some_and(|code| {
                (key_mods.ctrl && !key_mods.alt && !key_mods.super_key && code == KeyCode::Char('c'))
                    || self
                        .runtime
                        .as_ref()
                        .and_then(|rt| rt.match_keybinding(key_mods, code))
                        == Some(KeyActionId::Copy)
            });
            if is_copy {
                let copied = self
                    .runtime
                    .as_deref()
                    .and_then(ClientRuntime::handle_copy_request);
                self.suppress_next_char = !is_non_char_terminal_vk(vk);
                return (
                    true,
                    copied.map_or(KeyDeferred::None, KeyDeferred::CopyClipboard),
                );
            }

            let is_control_or_nav =
                (!is_altgr && (key_mods.ctrl || key_mods.alt || key_mods.super_key))
                    || is_non_char_terminal_vk(vk);
            if is_control_or_nav {
                if let Some(code) = key_code
                    && let Some(rt) = &self.runtime
                {
                    let _ = rt.handle_key_event(key_mods, code, false);
                }
                self.suppress_next_char = !is_non_char_terminal_vk(vk);
                return (true, KeyDeferred::None);
            }

            // Printable key for focused text field: let paired WM_CHAR deliver to handle_text_commit.
            self.suppress_next_char = false;
            return (true, KeyDeferred::None);
        }

        // 3. Any other open modal or selection context menu swallows all keys (zero PTY leakage).
        if modal_open {
            if let Some(code) = key_code
                && let Some(rt) = &self.runtime
            {
                let _ = rt.handle_key_event(key_mods, code, false);
            }
            self.suppress_next_char = !is_non_char_terminal_vk(vk);
            return (true, KeyDeferred::None);
        }

        // 4. Unified configurable keybinding dispatch (27 actions, incl. numpad equivalents).
        if let Some(code) = key_code
            && let Some(rt) = &self.runtime
        {
            match rt.match_keybinding(key_mods, code) {
                Some(KeyActionId::Paste) => {
                    self.suppress_next_char = !is_non_char_terminal_vk(vk);
                    return (true, KeyDeferred::PasteClipboard { text_only: false });
                }
                Some(KeyActionId::Copy) => {
                    if let Some(text) = rt.handle_copy_request() {
                        self.suppress_next_char = !is_non_char_terminal_vk(vk);
                        return (true, KeyDeferred::CopyClipboard(text));
                    }
                    // If Copy is bound to bare Ctrl+C with no selection, let SIGINT reach PTY.
                    if !(key_mods == KeyMods::CTRL && code == KeyCode::Char('c')) {
                        self.suppress_next_char = !is_non_char_terminal_vk(vk);
                        return (true, KeyDeferred::None);
                    }
                }
                _ => {
                    if rt.handle_key_event(key_mods, code, false) {
                        self.suppress_next_char = !is_non_char_terminal_vk(vk);
                        return (true, KeyDeferred::None);
                    }
                }
            }
        }

        let ghostty_key = vk_to_ghostty_key(vk, extended);
        let unshifted = vk_unshifted_codepoint(vk);
        self.last_keydown_ghostty = ghostty_key;
        self.last_keydown_unshifted = unshifted;

        let action = if is_repeat {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        };

        // Direct encoding for non-printable special keys and Ctrl/Alt modified chords
        // (excluding Windows AltGr = Ctrl+Alt, which produces printable WM_CHAR text).
        let is_altgr = ctrl && alt;
        let encode_directly = (!is_altgr && (ctrl || alt)) || is_non_char_terminal_vk(vk);

        if encode_directly {
            if let Some(rt) = &self.runtime {
                rt.send_key(KeyInput {
                    action,
                    key: ghostty_key,
                    mods,
                    consumed_mods: Mods(0),
                    composing: self.ime_preedit.is_some(),
                    utf8: String::new(),
                    unshifted_codepoint: unshifted,
                });
            }
            self.suppress_next_char = !is_non_char_terminal_vk(vk);
            return (true, KeyDeferred::None);
        }

        self.suppress_next_char = false;
        (false, KeyDeferred::None)
    }

    fn handle_key_up(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let mods = current_mods();
        if is_modifier_vk(vk)
            && let Some(rt) = &self.runtime
        {
            rt.on_modifiers_changed(KeyMods::from_ghostty_bits(mods.0));
        }
        if let Some(rt) = &self.runtime
            && (rt.is_recording_shortcut() || rt.is_capturing_text_input() || rt.has_open_modal())
        {
            return;
        }
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let ghostty_key = vk_to_ghostty_key(vk, extended);
        if ghostty_key == 0 {
            return;
        }
        if let Some(rt) = &self.runtime {
            rt.send_key(KeyInput {
                action: KeyAction::Release,
                key: ghostty_key,
                mods,
                consumed_mods: Mods(0),
                composing: self.ime_preedit.is_some(),
                utf8: String::new(),
                unshifted_codepoint: vk_unshifted_codepoint(vk),
            });
        }
    }

    fn handle_char(&mut self, wparam: WPARAM) {
        let code_unit = (wparam.0 & 0xFFFF) as u16;
        // Ignore control chars already encoded directly in WM_KEYDOWN (Enter/Tab/Backspace/Esc/Ctrl+*).
        if code_unit < 0x20 || code_unit == 0x7F {
            self.suppress_next_char = false;
            return;
        }
        if self.suppress_next_char {
            self.suppress_next_char = false;
            return;
        }

        let ch = if (0xD800..=0xDBFF).contains(&code_unit) {
            self.pending_high_surrogate = Some(code_unit);
            return;
        } else if (0xDC00..=0xDFFF).contains(&code_unit) {
            let Some(high) = self.pending_high_surrogate.take() else {
                return;
            };
            match char::decode_utf16([high, code_unit]).next() {
                Some(Ok(c)) => c,
                _ => return,
            }
        } else {
            self.pending_high_surrogate = None;
            match char::from_u32(u32::from(code_unit)) {
                Some(c) => c,
                None => return,
            }
        };

        let mut utf8 = String::with_capacity(4);
        utf8.push(ch);
        self.bypass_next_frame_pace = true;

        if let Some(rt) = &self.runtime {
            // Route to active shortcut recorder / inline tab rename / modal text field FIRST.
            if rt.handle_text_commit(&utf8) {
                return;
            }
            let mods = current_mods();
            let consumed = Mods(mods.0 & (Mods::SHIFT | Mods::ALT | Mods::CTRL));
            rt.send_key(KeyInput {
                action: KeyAction::Press,
                key: self.last_keydown_ghostty,
                mods,
                consumed_mods: consumed,
                composing: false,
                utf8,
                unshifted_codepoint: self.last_keydown_unshifted,
            });
        }
    }

    fn client_pos_px(lparam: LPARAM) -> (f32, f32) {
        let px = (lparam.0 & 0xFFFF) as i16 as f32;
        let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
        (px, py)
    }

    fn client_pos_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let (px, py) = Self::client_pos_px(lparam);
        (px / self.dpi_scale, py / self.dpi_scale)
    }

    fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        lparam: LPARAM,
    ) -> MouseDeferred {
        let (px, py) = Self::client_pos_px(lparam);
        let (lx, ly) = (px / self.dpi_scale, py / self.dpi_scale);
        self.last_mouse_px = (px, py);
        self.bypass_next_frame_pace = true;
        let bit = match button {
            MouseButton::Left => 1u8,
            MouseButton::Right => 2u8,
            MouseButton::Middle => 4u8,
            _ => 0u8,
        };
        if pressed {
            self.mouse_buttons_down |= bit;
        } else {
            self.mouse_buttons_down &= !bit;
        }

        let target = self.last_chrome.hit_test(lx, ly);
        let mut deferred = MouseDeferred::None;

        // Handle chrome clicks on left button press.
        if button == MouseButton::Left {
            if pressed {
                if target == HitTarget::NewTabButton {
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    let started = self
                        .runtime
                        .as_ref()
                        .is_some_and(|rt| rt.begin_new_tab_press(view_px, cell_px));
                    self.sync_status_anim_timer();
                    if started {
                        self.new_tab_press_captured = true;
                        return MouseDeferred::SetCapture;
                    }
                    return MouseDeferred::None;
                }
                if !matches!(target, HitTarget::Terminal) {
                    let target_banner = match &target {
                        HitTarget::Tab(tid) => {
                            self.dragging_tab_id = Some(tid.clone());
                            self.runtime
                                .as_ref()
                                .is_some_and(|rt| rt.tab_has_exit_banner(tid))
                        }
                        HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws_id)) => self
                            .runtime
                            .as_ref()
                            .is_some_and(|rt| rt.workspace_target_tab_has_exit_banner(ws_id)),
                        HitTarget::PopoverItem(PopoverAction::CreateWorkspace)
                        | HitTarget::EmptyStateNewTab
                        | HitTarget::NewTabButton => false,
                        _ => self.has_exit_banner(),
                    };
                    let (view_px, cell_px) = self.terminal_metrics_px_for_banner(target_banner);
                    if let Some(rt) = &self.runtime {
                        rt.handle_hit_target(target, view_px, cell_px);
                    }
                    return MouseDeferred::None;
                }
                // Dismiss open popover or inline tab rename when clicking terminal area.
                if self.last_chrome.popover.is_some()
                    || self.last_chrome.inline_tab_rename.is_some()
                {
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.handle_hit_target(HitTarget::Terminal, view_px, cell_px);
                    }
                }
                self.terminal_mouse_captured = true;
                deferred = MouseDeferred::SetCapture;
            } else {
                if self.new_tab_press_captured
                    || self
                        .runtime
                        .as_ref()
                        .is_some_and(|rt| rt.has_active_new_tab_press())
                {
                    let was_captured = self.new_tab_press_captured;
                    self.new_tab_press_captured = false;
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        let _ = rt.end_new_tab_press(target, view_px, cell_px);
                    }
                    self.sync_status_anim_timer();
                    return if was_captured {
                        MouseDeferred::ReleaseCapture
                    } else {
                        MouseDeferred::None
                    };
                }
                if let Some(drag_id) = self.dragging_tab_id.take() {
                    if let Some(target_idx) = self
                        .last_chrome
                        .tabs
                        .iter()
                        .position(|t| t.rect.contains(lx, ly))
                        && self.last_chrome.tabs[target_idx].tab_id != drag_id
                    {
                        // Reorder tab inside the active workspace if dropped on another tab.
                        if let Some(rt) = &self.runtime
                            && let Some(ws_id) = rt.active_workspace_id()
                        {
                            rt.reorder_tab(ws_id, drag_id, target_idx);
                        }
                    }
                    return MouseDeferred::None;
                }
                if self.mouse_buttons_down == 0 && self.terminal_mouse_captured {
                    self.terminal_mouse_captured = false;
                    deferred = MouseDeferred::ReleaseCapture;
                } else if !self.terminal_mouse_captured && !matches!(target, HitTarget::Terminal) {
                    return MouseDeferred::None;
                }
            }
        } else if pressed {
            if button == MouseButton::Right
                && let Some(tab_id) = self.last_chrome.tab_at(lx, ly).map(|t| t.tab_id.clone())
            {
                if let Some(rt) = &self.runtime {
                    rt.open_tab_context_menu(&tab_id, lx, ly);
                }
                return MouseDeferred::None;
            }
            if !matches!(target, HitTarget::Terminal) {
                if matches!(target, HitTarget::ContextMenuBackdrop) {
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.handle_hit_target(target, view_px, cell_px);
                    }
                    if button != MouseButton::Right
                        || !self.last_chrome.terminal_viewport.contains(lx, ly)
                    {
                        return MouseDeferred::None;
                    }
                } else {
                    return MouseDeferred::None;
                }
            } else if self.last_chrome.popover.is_some()
                || self.last_chrome.inline_tab_rename.is_some()
            {
                let (view_px, cell_px) = self.terminal_metrics_px();
                if let Some(rt) = &self.runtime {
                    rt.handle_hit_target(HitTarget::Terminal, view_px, cell_px);
                }
            }
        } else if self.mouse_buttons_down == 0 && self.terminal_mouse_captured {
            self.terminal_mouse_captured = false;
            deferred = MouseDeferred::ReleaseCapture;
        } else if !self.terminal_mouse_captured && !matches!(target, HitTarget::Terminal) {
            return MouseDeferred::None;
        }

        self.forward_terminal_mouse(
            if pressed {
                MouseAction::Press
            } else {
                MouseAction::Release
            },
            Some(button),
            px,
            py,
        );
        deferred
    }

    fn handle_mouse_move(&mut self, lparam: LPARAM) -> bool {
        let (px, py) = Self::client_pos_px(lparam);
        let (lx, ly) = (px / self.dpi_scale, py / self.dpi_scale);
        self.last_mouse_px = (px, py);

        let hit = self.last_chrome.hit_test(lx, ly);
        let hovered = match &hit {
            HitTarget::Terminal | HitTarget::WindowDrag | HitTarget::None => None,
            _ => Some(hit.clone()),
        };
        if let Some(rt) = &self.runtime {
            rt.set_hovered_target(hovered);
        }

        if self
            .runtime
            .as_ref()
            .is_some_and(|rt| rt.has_active_new_tab_press())
        {
            if let Some(rt) = &self.runtime {
                let _ = rt.update_new_tab_press_hover(Some(hit));
            }
            self.sync_status_anim_timer();
            return !self.tracking_client_mouse;
        }

        if self.dragging_tab_id.is_none()
            && (self.terminal_mouse_captured || matches!(hit, HitTarget::Terminal))
        {
            self.forward_terminal_mouse(MouseAction::Motion, None, px, py);
        } else if (self.hand_cursor_active || !self.last_chrome.hovered_url_spans.is_empty())
            && let Some(rt) = &self.runtime
        {
            rt.clear_url_hover();
        }

        !self.tracking_client_mouse
    }

    fn handle_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM) {
        // WM_MOUSEWHEEL lparam carries screen coordinates -> convert to client physical pixels
        // (for snapped terminal hit-testing) and logical DIPs (for chrome/modal hit-testing).
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
        let px = pt.x as f32;
        let py = pt.y as f32;
        let lx = px / self.dpi_scale;
        let ly = py / self.dpi_scale;

        let delta = ((wparam.0 >> 16) as i16) as i32;

        // Route wheel events to open scrollable modals BEFORE rejecting non-terminal hits
        // (positive Win32 delta = wheel up -> negative modal delta_y_pt; negative Win32 delta = down -> positive).
        let modal_delta_y_pt = -(delta as f32) * (48.0 / WHEEL_DELTA_I32 as f32);
        if let Some(rt) = &self.runtime
            && rt.handle_modal_scroll(lx, ly, modal_delta_y_pt)
        {
            self.wheel_accum = 0;
            return;
        }

        // Only scroll the terminal when the pointer is over the terminal viewport (never
        // scroll through open popovers or the fused top bar).
        if !matches!(self.last_chrome.hit_test(lx, ly), HitTarget::Terminal) {
            self.wheel_accum = 0;
            return;
        }

        let lines_per_notch = system_wheel_scroll_lines();
        let (_, (_, cell_h_px)) = self.terminal_metrics_px();
        let mouse_or_alt = self
            .runtime
            .as_ref()
            .is_some_and(|rt| rt.is_active_mouse_or_alt_screen());
        match classify_win_wheel_scroll(
            delta,
            self.config.smooth_scroll,
            mouse_or_alt,
            lines_per_notch,
            cell_h_px,
        ) {
            WinWheelScrollAction::HighResPx(delta_px) => {
                self.wheel_accum = 0;
                if let Some(rt) = &self.runtime {
                    let _ = rt.on_scroll_px(delta_px, cell_h_px);
                }
                self.sync_status_anim_timer();
                return;
            }
            WinWheelScrollAction::NotchedSmoothPx(delta_px) => {
                self.wheel_accum = 0;
                if let Some(rt) = &self.runtime {
                    let _ = rt.on_scroll_wheel_smooth(delta_px, cell_h_px);
                }
                self.sync_status_anim_timer();
                return;
            }
            WinWheelScrollAction::DiscreteAccumulate => {}
        }

        self.wheel_accum += delta;
        let notches = self.wheel_accum / WHEEL_DELTA_I32;
        if notches == 0 {
            return;
        }
        self.wheel_accum -= notches * WHEEL_DELTA_I32;

        let button = if notches > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let steps = notches.unsigned_abs().min(10);
        let mut consumed_by_mouse = false;
        for _ in 0..steps {
            if self.forward_terminal_mouse(MouseAction::Press, Some(button), px, py) {
                consumed_by_mouse = true;
            }
        }
        if !consumed_by_mouse
            && let Some(rt) = &self.runtime
        {
            // Positive wheel delta scrolls up (negative viewport delta).
            rt.on_scroll((-notches * lines_per_notch as i32) as isize);
        }
    }

    fn forward_terminal_mouse(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        client_x_px: f32,
        client_y_px: f32,
    ) -> bool {
        let vp = self.last_chrome.terminal_viewport;
        if vp.w <= 0.0 || vp.h <= 0.0 {
            return false;
        }
        let (origin_x_px, origin_y_px) = if self.last_snapped_grid.cell_w_px > 0.0
            && self.last_snapped_grid.cell_h_px > 0.0
            && (self.last_snapped_grid.scale - self.dpi_scale).abs() < 0.001
        {
            (
                self.last_snapped_grid.origin_x_px,
                self.last_snapped_grid.origin_y_px,
            )
        } else {
            (
                (vp.x * self.dpi_scale).round(),
                (vp.y * self.dpi_scale).round(),
            )
        };
        let local_x_px = client_x_px - origin_x_px;
        let local_y_px = client_y_px - origin_y_px;
        let (view_px, cell_px) = self.terminal_metrics_px();

        let input = MouseInput {
            action,
            button,
            mods: current_mods(),
            x_px: local_x_px,
            y_px: local_y_px,
            screen_w_px: view_px.0.round().max(1.0) as u32,
            screen_h_px: view_px.1.round().max(1.0) as u32,
            cell_w_px: cell_px.0.round().max(1.0) as u32,
            cell_h_px: cell_px.1.round().max(1.0) as u32,
            any_button_pressed: self.mouse_buttons_down != 0,
        };

        if let Some(rt) = &self.runtime {
            rt.send_mouse(input, view_px, cell_px)
        } else {
            false
        }
    }

    fn handle_nc_lbutton_down(&mut self, wparam: WPARAM) -> bool {
        let hit = wparam.0 as isize;
        if matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
            self.pressed_caption_btn = Some(hit);
            return true;
        }
        false
    }

    fn handle_nc_lbutton_up(&mut self, wparam: WPARAM) -> NcUpDeferred {
        let hit = wparam.0 as isize;
        let pressed = self.pressed_caption_btn.take();
        if !matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
            return NcUpDeferred {
                handled: false,
                show_cmd: None,
                post_close: false,
            };
        }
        let mut show_cmd = None;
        let mut post_close = false;
        if pressed == Some(hit) {
            match hit {
                HTMINBUTTON => show_cmd = Some(SW_MINIMIZE),
                HTMAXBUTTON => {
                    show_cmd = Some(if unsafe { IsZoomed(self.hwnd).as_bool() } {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    });
                }
                HTCLOSE => post_close = true,
                _ => {}
            }
        }
        NcUpDeferred {
            handled: true,
            show_cmd,
            post_close,
        }
    }

    fn handle_nc_mouse_move(&mut self, wparam: WPARAM) -> bool {
        let hit = wparam.0 as isize;
        let hover = match hit {
            HTMINBUTTON => Some(HitTarget::CaptionMin),
            HTMAXBUTTON => Some(HitTarget::CaptionMax),
            HTCLOSE => Some(HitTarget::CaptionClose),
            _ => None,
        };
        if let Some(rt) = &self.runtime {
            rt.set_hovered_target(hover);
        }
        matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) && !self.tracking_nc_mouse
    }
}

fn apply_mouse_deferred(hwnd: HWND, deferred: MouseDeferred) {
    match deferred {
        MouseDeferred::None => {}
        MouseDeferred::SetCapture => unsafe {
            let _ = SetCapture(hwnd);
        },
        MouseDeferred::ReleaseCapture => unsafe {
            let _ = ReleaseCapture();
        },
    }
}

fn dispatch_wake(hwnd: HWND) {
    let Some(deferred) = (unsafe { with_state_mut(hwnd, |state| state.handle_wake()) }) else {
        return;
    };

    if let Some(hand) = deferred.cursor_update {
        apply_client_cursor(hand);
    }
    for text in deferred.clipboard_texts {
        write_clipboard_text(hwnd, &text);
    }
    for path in deferred.open_paths {
        open_path_in_shell(hwnd, &path);
    }
    for url in deferred.external_urls {
        if let Err(err) = open_external_url(&url) {
            tracing::warn!(url = %url, error = %err, "failed to open external URL");
        }
    }
    for path in deferred.open_local_paths {
        if let Err(err) = crate::window_state::open_local_path(&path) {
            tracing::warn!(path = %path.display(), error = %err, "failed to open local path");
        }
    }
    if deferred.request_font_list {
        let fonts = enumerate_monospace_fonts();
        unsafe {
            with_state_ref(hwnd, |state| {
                if let Some(rt) = &state.runtime {
                    rt.set_available_fonts(fonts);
                }
            });
        }
    }
    if deferred.request_all_font_list {
        let rt_opt = unsafe { with_state_ref(hwnd, |state| state.runtime.clone()).flatten() };
        if let Some(rt) = rt_opt {
            let hwnd_raw = hwnd.0 as usize;
            let _ = std::thread::Builder::new()
                .name("dorat-win-fonts".to_string())
                .spawn(move || {
                    let fonts = enumerate_all_fonts();
                    rt.set_available_all_fonts(fonts);
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut c_void)),
                            WM_WAKE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                });
        }
    }
    if deferred.bell {
        system_bell();
    }
    for op in deferred.notification_ops {
        match op {
            NotificationOp::Deliver {
                title,
                subtitle,
                body,
                slot_id,
            } => {
                notifications::deliver_notification(
                    hwnd,
                    &title,
                    subtitle.as_deref(),
                    &body,
                    slot_id.as_deref(),
                );
            }
            NotificationOp::Withdraw(slots) => {
                notifications::withdraw_notifications(hwnd, &slots);
            }
        }
    }
    if deferred.park_remote {
        let rt = unsafe { with_state_ref(hwnd, |state| state.runtime.clone()).flatten() };
        if let Some(rt) = rt {
            rt.park_remote();
        }
    }
    if let Some((url, password)) = deferred.switch_to_remote {
        apply_switch_to_remote(hwnd, url, password);
    }
    if deferred.switch_to_local {
        apply_switch_to_local(hwnd);
    }
    if deferred.open_new_window {
        // Strict single-window foreground GUI: raise/focus existing window instead of spawning a 2nd.
        focus_window(hwnd);
    }
    if deferred.minimize_self {
        unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
    }
    if deferred.quit_all {
        close_all_windows();
        return;
    }
    if deferred.close_self {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return;
    }
    if deferred.enforce_min_size {
        enforce_min_window_size_if_needed(hwnd);
    }
    sync_window_taskbar_icon(hwnd);
}

fn dispatch_timer(hwnd: HWND, timer_id: usize) {
    match timer_id {
        TIMER_WAKE_RETRY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_WAKE_RETRY);
            }
            dispatch_wake(hwnd);
        }
        TIMER_SYNC_HOLD => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_SYNC_HOLD);
            }
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    state.sync_hold_timer_armed = false;
                    state.render_if_needed(false)
                })
                .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
        }
        TIMER_OCCLUSION => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    if state.renderer.is_none() {
                        if state.rebuild_renderer() {
                            state.disarm_occlusion_timer();
                            return state.render_if_needed(true);
                        }
                        return false;
                    }
                    let outcome = state
                        .renderer
                        .as_ref()
                        .expect("renderer checked above")
                        .test_occlusion();
                    match outcome {
                        PresentOutcome::Occluded => false,
                        PresentOutcome::Presented => {
                            state.disarm_occlusion_timer();
                            state.reconcile_power_immediate();
                            state.needs_surface_repaint = true;
                            state.render_if_needed(true)
                        }
                        PresentOutcome::DeviceLost => {
                            state.disarm_occlusion_timer();
                            if state.rebuild_renderer() {
                                state.render_if_needed(true)
                            } else {
                                state.arm_occlusion_timer();
                                false
                            }
                        }
                    }
                })
                .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
        }
        TIMER_SAVE_GEOMETRY => {
            unsafe {
                with_state_mut(hwnd, |state| state.flush_geometry_save());
            }
        }
        TIMER_STATUS_ANIM => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_STATUS_ANIM);
                with_state_mut(hwnd, |state| {
                    state.status_anim_timer_armed = false;
                });
            }
            // P0-2: Drain `poll_actions()` (which ticks modal / `+` long-press timers and
            // dispatches emitted ClientActions) and re-evaluate rendering/timers so Windows
            // `+` long-press and smooth scroll never miss a beat.
            dispatch_wake(hwnd);
        }
        TIMER_POWER_DEBOUNCE => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_power_debounce_timer());
            }
        }
        TIMER_FRAME_PACE => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    state.disarm_frame_pace_timer();
                    state.render_if_needed(false)
                })
                .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let init_ptr = cs.lpCreateParams as *mut CreateInit;
        if !init_ptr.is_null()
            && let Some(cell) = unsafe { (*init_ptr).state.take() }
        {
            cell.borrow_mut().hwnd = hwnd;
            let raw = Box::into_raw(cell);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<WindowState> };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_CREATE => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let min_size = unsafe { with_state_ref(hwnd, |state| state.min_track_size_px()) };
                if let Some((min_w_px, min_h_px)) = min_size {
                    let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                    mmi.ptMinTrackSize.x = min_w_px.max(100);
                    mmi.ptMinTrackSize.y = min_h_px.max(100);
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCCALCSIZE => unsafe {
            with_state_ref(hwnd, |state| state.handle_nc_calc_size(wparam, lparam))
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        },
        WM_NCHITTEST => unsafe {
            with_state_ref(hwnd, |state| state.handle_nc_hit_test(lparam))
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        },
        WM_NCMOUSEMOVE => {
            let need_track = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_mouse_move(wparam)).unwrap_or(false)
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                    unsafe {
                        with_state_mut(hwnd, |state| {
                            state.tracking_nc_mouse = true;
                        });
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCMOUSELEAVE => {
            unsafe {
                with_state_mut(hwnd, |state| {
                    state.tracking_nc_mouse = false;
                    state.pressed_caption_btn = None;
                    if let Some(rt) = &state.runtime {
                        rt.set_hovered_target(None);
                    }
                });
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xFFFF) as u16 as isize;
            if hit == HTCLIENT {
                let hand = unsafe {
                    with_state_ref(hwnd, |state| state.hand_cursor_active).unwrap_or(false)
                };
                apply_client_cursor(hand);
                LRESULT(1)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_MOUSELEAVE_MSG => {
            let reset_cursor = unsafe {
                with_state_mut(hwnd, |state| {
                    state.tracking_client_mouse = false;
                    let was_hand = state.hand_cursor_active;
                    state.hand_cursor_active = false;
                    if let Some(rt) = &state.runtime {
                        rt.set_hovered_target(None);
                        rt.clear_url_hover();
                    }
                    was_hand
                })
                .unwrap_or(false)
            };
            if reset_cursor {
                apply_client_cursor(false);
            }
            LRESULT(0)
        }
        WM_NCLBUTTONDOWN => {
            let handled = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_lbutton_down(wparam)).unwrap_or(false)
            };
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_NCLBUTTONUP => {
            let action = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_lbutton_up(wparam)).unwrap_or(
                    NcUpDeferred {
                        handled: false,
                        show_cmd: None,
                        post_close: false,
                    },
                )
            };
            if let Some(cmd) = action.show_cmd {
                unsafe {
                    let _ = ShowWindow(hwnd, cmd);
                }
            }
            if action.post_close {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            if action.handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let suggested = if lparam.0 != 0 {
                Some(unsafe { *(lparam.0 as *const RECT) })
            } else {
                None
            };
            unsafe {
                with_state_mut(hwnd, |state| state.apply_dpi_change_before_resize(new_dpi));
            }
            if let Some(suggested) = suggested {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            enforce_min_window_size_if_needed(hwnd);
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| state.finish_dpi_change_after_resize())
                    .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            unsafe {
                with_state_mut(hwnd, |state| {
                    state.in_size_move = true;
                });
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    state.in_size_move = false;
                    state.schedule_geometry_save();
                    state.render_if_needed(false)
                })
                .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| state.handle_size(wparam, lparam)).unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    state.needs_surface_repaint = true;
                    state.render_if_needed(true)
                })
                .unwrap_or(false)
            };
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            LRESULT(0)
        }
        WM_WAKE => {
            dispatch_wake(hwnd);
            LRESULT(0)
        }
        WM_SINGLE_INSTANCE => {
            dispatch_single_instance_cmds(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            dispatch_timer(hwnd, wparam.0);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| state.handle_focus(true)).unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| state.handle_focus(false)).unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0 && ((wparam.0 >> 16) & 0xFFFF) == 0;
            let banner_appeared = unsafe {
                with_state_mut(hwnd, |state| {
                    if active {
                        state.reconcile_power_immediate();
                    }
                    state.handle_focus(active)
                })
                .unwrap_or(false)
            };
            if banner_appeared {
                enforce_min_window_size_if_needed(hwnd);
            }
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_capture_changed());
            }
            LRESULT(0)
        }
        WM_CANCELMODE => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_capture_changed());
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_POWERBROADCAST => {
            let event = wparam.0 as u32;
            match event {
                PBT_APMPOWERSTATUSCHANGE => {
                    unsafe {
                        with_state_mut(hwnd, |state| state.handle_power_status_change());
                    }
                }
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    unsafe {
                        with_state_mut(hwnd, |state| state.reconcile_power_immediate());
                    }
                }
                _ => {}
            }
            LRESULT(1)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut c_void);
            let _guard = HdropGuard(hdrop);
            let paths = read_hdrop_paths(hdrop);
            if !paths.is_empty() {
                unsafe {
                    with_state_mut(hwnd, |state| {
                        state.bypass_next_frame_pace = true;
                        if let Some(rt) = &state.runtime {
                            rt.handle_dropped_files(paths);
                        }
                    });
                }
            }
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_ime_start_composition());
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_COMPOSITION => {
            let handled = unsafe {
                with_state_mut(hwnd, |state| state.handle_ime_composition(lparam)).unwrap_or(false)
            };
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_IME_ENDCOMPOSITION => {
            unsafe {
                with_state_mut(hwnd, |state| {
                    state.ime_preedit = None;
                    if let Some(rt) = &state.runtime {
                        let _ = rt.clear_text_preedit();
                    }
                    state.needs_surface_repaint = true;
                    let _ = state.render_if_needed(true);
                });
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let (handled, deferred) = unsafe {
                with_state_mut(hwnd, |state| state.handle_key_down(wparam, lparam))
                    .unwrap_or((false, KeyDeferred::None))
            };
            match deferred {
                KeyDeferred::None => {}
                KeyDeferred::CopyClipboard(text) => write_clipboard_text(hwnd, &text),
                KeyDeferred::PasteClipboard { text_only } => {
                    if let Some(payload) = read_clipboard_payload(hwnd, text_only) {
                        unsafe {
                            with_state_mut(hwnd, |state| {
                                state.bypass_next_frame_pace = true;
                                if let Some(rt) = &state.runtime {
                                    match payload {
                                        WinClipboardPayload::Text(text) => {
                                            if !rt.handle_paste_text(&text) {
                                                rt.send_paste(&text);
                                            }
                                        }
                                        WinClipboardPayload::Files(paths) => {
                                            rt.handle_dropped_files(paths);
                                        }
                                        WinClipboardPayload::Png(bytes) => {
                                            rt.handle_pasted_image(bytes, "clipboard.png");
                                        }
                                        WinClipboardPayload::Dib(bytes) => {
                                            rt.handle_pasted_dib(bytes);
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
            }
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_key_up(wparam, lparam));
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CHAR | WM_SYSCHAR => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_char(wparam));
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    let (lx, ly) = state.client_pos_dip(lparam);
                    match state.last_chrome.hit_test(lx, ly) {
                        HitTarget::Tab(tab_id) => {
                            state.dragging_tab_id = None;
                            if let Some(rt) = &state.runtime {
                                rt.begin_inline_tab_rename(&tab_id);
                            }
                            MouseDeferred::None
                        }
                        _ => state.handle_mouse_button(MouseButton::Left, true, lparam),
                    }
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Left, true, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Left, false, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Right, true, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Right, false, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Middle, true, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Middle, false, lparam)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let need_track = unsafe {
                with_state_mut(hwnd, |state| state.handle_mouse_move(lparam)).unwrap_or(false)
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                    unsafe {
                        with_state_mut(hwnd, |state| {
                            state.tracking_client_mouse = true;
                        });
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_mouse_wheel(wparam, lparam));
            }
            LRESULT(0)
        }
        WM_SYSCOMMAND => {
            let cmd = (wparam.0 & 0xFFF0) as u32;
            match cmd {
                SC_MINIMIZE | SC_MAXIMIZE | SC_RESTORE | SC_CLOSE => {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_CLOSE => {
            let is_last_window = ACTIVE_WINDOWS.with(|list| list.borrow().len() <= 1);
            let prompt_for_quit = unsafe {
                with_state_mut(hwnd, |state| {
                    if is_last_window
                        && !state.quit_confirmed
                        && let Some(rt) = &state.runtime
                        && !rt.is_remote()
                    {
                        rt.request_quit_app();
                        return true;
                    }
                    state.flush_geometry_save();
                    state.geometry_flushed_on_close = true;
                    false
                })
                .unwrap_or(false)
            };
            if !prompt_for_quit {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            kill_window_timers(hwnd);
            notifications::cleanup_window_notifications(hwnd);
            let _ = PRIMARY_WINDOW_HWND.compare_exchange(
                hwnd.0 as isize,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );

            let mut runtime_to_close: Option<Arc<ClientRuntime>> = None;
            let mut icons_to_destroy: (Option<HICON>, Option<HICON>) = (None, None);
            let can_drop = {
                let cell = unsafe { &*state_ptr };
                match cell.try_borrow_mut() {
                    Ok(mut state) => {
                        if !state.geometry_flushed_on_close {
                            state.flush_geometry_save();
                            state.geometry_flushed_on_close = true;
                        }
                        state.alive.store(false, Ordering::SeqCst);
                        state.occlusion_timer_armed = false;
                        state.sync_hold_timer_armed = false;
                        state.status_anim_timer_armed = false;
                        state.power_debounce_timer_armed = false;
                        state.frame_pace_timer_armed = false;
                        runtime_to_close = state.runtime.take();
                        icons_to_destroy = (state.icon_big.take(), state.icon_small.take());
                        true
                    }
                    Err(_) => {
                        tracing::error!(
                            "WM_DESTROY encountered active WindowState borrow; skipping unsafe drop"
                        );
                        false
                    }
                }
            };

            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }

            // Unbind BOTH ICON_BIG and ICON_SMALL via WM_SETICON(..., None) OUTSIDE any
            // RefCell<WindowState> borrow BEFORE destroying the owned HICON handles.
            if icons_to_destroy.0.is_some() {
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), None);
                }
            }
            if icons_to_destroy.1.is_some() {
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), None);
                }
            }
            if let Some(hbig) = icons_to_destroy.0 {
                unsafe {
                    let _ = DestroyIcon(hbig);
                }
            }
            if let Some(hsm) = icons_to_destroy.1 {
                unsafe {
                    let _ = DestroyIcon(hsm);
                }
            }

            // Drop `Box<RefCell<WindowState>>` ONLY when no borrow is active, releasing
            // DirectComposition / D3D11 resources cleanly while the HWND is still tearing down.
            if can_drop {
                let boxed = unsafe { Box::from_raw(state_ptr) };
                drop(boxed);
            }
            if let Some(rt) = runtime_to_close {
                rt.close();
            }

            let remaining = ACTIVE_WINDOWS.with(|list| {
                let mut v = list.borrow_mut();
                v.retain(|&h| h != hwnd.0 as isize);
                v.len()
            });
            if remaining == 0 {
                unsafe {
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn close_all_windows() {
    let hwnds: Vec<isize> = ACTIVE_WINDOWS.with(|list| list.borrow().clone());
    for raw in hwnds {
        let hwnd = HWND(raw as *mut c_void);
        unsafe {
            with_state_mut(hwnd, |state| {
                state.quit_confirmed = true;
                state.flush_geometry_save();
                state.geometry_flushed_on_close = true;
            });
            let _ = DestroyWindow(hwnd);
        }
    }
    unsafe {
        PostQuitMessage(0);
    }
}

fn build_client_endpoint(ep: &GuiEndpoint) -> (Endpoint, ClientKind) {
    match ep {
        GuiEndpoint::Local { state_dir } => (
            Endpoint::Local {
                state_dir: state_dir.clone(),
            },
            ClientKind::LocalDesktop,
        ),
        GuiEndpoint::Remote { url, password } => (
            Endpoint::Remote {
                url: url.clone(),
                password: password.clone(),
            },
            ClientKind::RemoteDesktop,
        ),
    }
}

fn current_mods() -> Mods {
    let mut m: u16 = 0;
    unsafe {
        if (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 {
            m |= Mods::SHIFT;
        }
        if (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 {
            m |= Mods::CTRL;
        }
        if (GetKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0 {
            m |= Mods::ALT;
        }
        if (GetKeyState(i32::from(VK_LWIN.0)) as u16 & 0x8000) != 0
            || (GetKeyState(i32::from(VK_RWIN.0)) as u16 & 0x8000) != 0
        {
            m |= Mods::SUPER;
        }
        if (GetKeyState(i32::from(VK_CAPITAL.0)) as u16 & 0x0001) != 0 {
            m |= Mods::CAPS_LOCK;
        }
        if (GetKeyState(i32::from(VK_NUMLOCK.0)) as u16 & 0x0001) != 0 {
            m |= Mods::NUM_LOCK;
        }
    }
    Mods(m)
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn is_non_char_terminal_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x08 | 0x09 | 0x0D | 0x1B | 0x21..=0x28 | 0x2D | 0x2E | 0x70..=0x87
    )
}

fn vk_unshifted_codepoint(vk: u16) -> u32 {
    match vk {
        0x30..=0x39 => u32::from(vk),
        0x41..=0x5A => u32::from(vk + 32), // lowercase ASCII letter
        0x20 => ' ' as u32,
        0xBD => '-' as u32,
        0xBB => '=' as u32,
        0xDB => '[' as u32,
        0xDD => ']' as u32,
        0xDC => '\\' as u32,
        0xBA => ';' as u32,
        0xDE => '\'' as u32,
        0xBC => ',' as u32,
        0xBE => '.' as u32,
        0xBF => '/' as u32,
        0xC0 => '`' as u32,
        _ => 0,
    }
}

unsafe fn read_ime_string(
    himc: windows::Win32::UI::Input::Ime::HIMC,
    kind: IME_COMPOSITION_STRING,
) -> String {
    let byte_len = unsafe { ImmGetCompositionStringW(himc, kind, None, 0) };
    if byte_len <= 0 {
        return String::new();
    }
    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let copied = unsafe {
        ImmGetCompositionStringW(
            himc,
            kind,
            Some(buf.as_mut_ptr() as *mut c_void),
            byte_len as u32,
        )
    };
    if copied <= 0 {
        return String::new();
    }
    let actual_u16 = (copied as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..actual_u16])
}

fn write_clipboard_text(hwnd: HWND, text: &str) {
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
struct HdropGuard(HDROP);

impl Drop for HdropGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                DragFinish(self.0);
            }
        }
    }
}

fn read_hdrop_paths(hdrop: HDROP) -> Vec<PathBuf> {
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

fn system_wheel_scroll_lines() -> u32 {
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

enum WinClipboardPayload {
    Text(String),
    Files(Vec<PathBuf>),
    Png(Vec<u8>),
    Dib(Vec<u8>),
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
fn read_clipboard_payload(hwnd: HWND, text_only: bool) -> Option<WinClipboardPayload> {
    let png_fmt = if text_only { 0 } else { png_clipboard_format() };
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let result = (|| -> Option<WinClipboardPayload> {
            // 1. Explorer-copied files (`CF_HDROP`, never call `DragFinish` on clipboard handle!).
            if !text_only
                && IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok()
                && let Ok(handle) = GetClipboardData(CF_HDROP_FMT)
            {
                let paths = read_hdrop_paths(HDROP(handle.0));
                if !paths.is_empty() {
                    return Some(WinClipboardPayload::Files(paths));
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
                        return Some(WinClipboardPayload::Text(text));
                    }
                }
            }

            if text_only {
                return None;
            }

            // 3. Registered `"PNG"` clipboard image (copied bounded by `MAX_CLIPBOARD_RAW_BYTES`).
            if png_fmt != 0
                && IsClipboardFormatAvailable(png_fmt).is_ok()
                && let Some(bytes) = copy_clipboard_hglobal_bytes(png_fmt, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(WinClipboardPayload::Png(bytes));
            }

            // 4. `CF_DIBV5` (preferred for alpha channel), then `CF_DIB` (decoded off UI thread).
            if IsClipboardFormatAvailable(CF_DIBV5_FMT).is_ok()
                && let Some(bytes) =
                    copy_clipboard_hglobal_bytes(CF_DIBV5_FMT, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(WinClipboardPayload::Dib(bytes));
            }
            if IsClipboardFormatAvailable(CF_DIB_FMT).is_ok()
                && let Some(bytes) =
                    copy_clipboard_hglobal_bytes(CF_DIB_FMT, MAX_CLIPBOARD_RAW_BYTES)
            {
                return Some(WinClipboardPayload::Dib(bytes));
            }

            None
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Rings the standard Win32 alert beep via `user32.dll::MessageBeep`.
fn system_bell() {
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
fn extend_dwm_frame_top_1px(hwnd: HWND) {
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
fn open_path_in_shell(hwnd: HWND, path: &Path) {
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
