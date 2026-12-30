//! Native Win32 multi-window shell with permanent `WS_EX_NOREDIRECTIONBITMAP` DirectComposition
//! presentation, custom fused titlebar (`WM_NCCALCSIZE`, `WM_NCHITTEST` -> `HTMAXBUTTON` for Win11
//! Snap Layouts), live modal-resize repainting, Per-Monitor V2 DPI updates, Win32 IME positioning,
//! keyboard/mouse forwarding to `ClientRuntime`, clipboard & config-file shell integration.

mod dialogs;
mod input;
mod lifecycle;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use dorat_client::{ChromeLayout, ClientRuntime, Endpoint, PlatformChrome, TopBarMetrics};
use dorat_core::config::{Config, load_config_lenient};
use dorat_core::history_format::load_window_geometry;
use dorat_core::power::PowerPolicyState;
use dorat_core::protocol::ClientKind;
use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CW_USEDEFAULT, CreateIconFromResourceEx, CreateWindowExW, DestroyIcon,
    DestroyWindow, GWLP_USERDATA, GetSystemMetrics, GetWindowLongPtrW, HICON, ICON_BIG, ICON_SMALL,
    IDC_ARROW, IDC_HAND, IMAGE_ICON, IsIconic, IsZoomed, KillTimer, LR_DEFAULTCOLOR, LoadCursorW,
    LoadImageW, MONITORINFOF_PRIMARY, PostMessageW, PostQuitMessage, RegisterClassExW,
    SHOW_WINDOW_CMD, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_MAXIMIZE, SW_RESTORE,
    SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SYSTEM_METRICS_INDEX, SendMessageW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow,
    WM_APP, WM_SETICON, WNDCLASSEXW, WINDOWPLACEMENT, WS_EX_NOREDIRECTIONBITMAP,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, PCWSTR, w};
use crate::coordinator::WindowCoordinator;
use crate::icons_atlas::{
    APP_ICON_ICO, APP_ICON_PNG_128, app_icon_png_for_workspace, resolve_workspace_app_icon_index,
};
use crate::single_instance::SingleInstanceCmd;
use crate::window_state::{MonitorWorkArea, clamp_geometry_to_monitors};
use crate::windows::d3d11::D3d11Renderer;
use crate::windows::power;
use crate::{GuiEndpoint, GuiError, GuiLaunchOpts};

use self::input::wnd_proc;
use self::lifecycle::{apply_host_effects_at_depth_0, apply_switch_to_remote};

const WINDOW_CLASS_NAME: PCWSTR = w!("DoratMainWindowClass");
const WM_WAKE: u32 = WM_APP + 1;
const WM_SINGLE_INSTANCE: u32 = WM_APP + 2;
const WM_LOCAL_SWITCH_DONE: u32 = WM_APP + 3;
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
    let init_effects = init_res.expect("checked Err above");
    apply_host_effects_at_depth_0(hwnd, init_effects);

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

type LocalSwitchResultQueue = Arc<Mutex<Vec<(u64, Result<Endpoint, String>)>>>;

enum KeyDeferred {
    None,
    PasteClipboard { escaped: bool },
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
    coord: WindowCoordinator,
    hwnd: HWND,
    dpi: u32,
    dpi_scale: f32,
    phys_w: u32,
    phys_h: u32,
    renderer: Option<D3d11Renderer>,
    runtime: Option<Arc<ClientRuntime>>,
    wake_pending: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    local_switch_results: LocalSwitchResultQueue,
    current_app_icon_idx: Option<u8>,
    icon_big: Option<HICON>,
    icon_small: Option<HICON>,
    current_dpi: u32,

    occlusion_timer_armed: bool,
    sync_hold_timer_armed: bool,
    status_anim_timer_armed: bool,
    status_anim_seq: u64,
    power_debounce_timer_armed: bool,
    frame_pace_timer_armed: bool,
    frame_pace_seq: u64,
    power_policy: PowerPolicyState,
    minimized: bool,
    geometry_ready: bool,
    geometry_save_dirty: bool,
    geometry_flushed_on_close: bool,
    quit_confirmed: bool,
    last_normal_rect: Option<(f64, f64, f64, f64)>,
    fullscreen_placement: Option<(isize, WINDOWPLACEMENT)>,

    last_chrome: ChromeLayout,
    last_cursor_dip: (f32, f32, f32, f32),
    in_size_move: bool,
    pressed_caption_btn: Option<isize>,
    tracking_nc_mouse: bool,
    tracking_client_mouse: bool,

    ime_preedit: Option<String>,
    pending_high_surrogate: Option<u16>,
    suppress_next_char: bool,
    last_keydown_ghostty: i32,
    last_keydown_unshifted: u32,
}

impl WindowState {
    fn new(opts: GuiLaunchOpts, config: Config) -> Self {
        let power_saving_mode = config.power_saving_mode;
        let topbar_metrics = TopBarMetrics::for_ui_font_size(config.ui_font_size, false);
        let default_chrome = ChromeLayout::initial(
            PlatformChrome::Windows,
            DEFAULT_WIN_W_DIP,
            DEFAULT_WIN_H_DIP,
            config.ui_font_size,
        );
        Self {
            opts,
            coord: WindowCoordinator::new(PlatformChrome::Windows, config, (8.0, 16.0)),
            hwnd: HWND::default(),
            dpi: 96,
            dpi_scale: 1.0,
            phys_w: DEFAULT_WIN_W_DIP as u32,
            phys_h: DEFAULT_WIN_H_DIP as u32,
            renderer: None,
            runtime: None,
            wake_pending: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            local_switch_results: Arc::new(Mutex::new(Vec::new())),
            current_app_icon_idx: None,
            icon_big: None,
            icon_small: None,
            current_dpi: 96,
            occlusion_timer_armed: false,
            sync_hold_timer_armed: false,
            status_anim_timer_armed: false,
            status_anim_seq: 0,
            power_debounce_timer_armed: false,
            frame_pace_timer_armed: false,
            frame_pace_seq: 0,
            power_policy: PowerPolicyState::new(
                power_saving_mode,
                power::read_system_power_snapshot(),
            ),
            minimized: false,
            geometry_ready: false,
            geometry_save_dirty: false,
            geometry_flushed_on_close: false,
            quit_confirmed: false,
            last_normal_rect: None,
            fullscreen_placement: None,
            last_chrome: default_chrome,
            last_cursor_dip: (0.0, topbar_metrics.height_pt, 8.0, 16.0),
            in_size_move: false,
            pressed_caption_btn: None,
            tracking_nc_mouse: false,
            tracking_client_mouse: false,
            ime_preedit: None,
            pending_high_surrogate: None,
            suppress_next_char: false,
            last_keydown_ghostty: 0,
            last_keydown_unshifted: 0,
        }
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
