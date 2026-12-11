//! Native Win32 multi-window shell with permanent `WS_EX_NOREDIRECTIONBITMAP` DirectComposition
//! presentation, custom fused titlebar (`WM_NCCALCSIZE`, `WM_NCHITTEST` -> `HTMAXBUTTON` for Win11
//! Snap Layouts), live modal-resize repainting, Per-Monitor V2 DPI updates, Win32 IME positioning,
//! keyboard/mouse forwarding to `ClientRuntime`, clipboard & config-file shell integration.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dorat_client::{
    ChromeLayout, ChromeViewState, ClientAction, ClientRuntime, Endpoint, HitTarget,
    PlatformChrome, PopoverAction, SceneFrame,
};
use dorat_core::config::{Config, load_config_lenient};
use dorat_core::protocol::ClientKind;
use dorat_core::theme::resolve_theme_spec;
use dorat_vt::{KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput};
use windows::Win32::Foundation::{
    GlobalFree, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_BTNFACE, DEFAULT_GUI_FONT, EndPaint, GetMonitorInfoW, GetStockObject, HBRUSH,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT, ScreenToClient,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR,
    IME_COMPOSITION_STRING, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
    ImmSetCandidateWindow, ImmSetCompositionWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TME_NONCLIENT,
    TRACKMOUSEEVENT, TrackMouseEvent, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK,
    VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO,
    FlashWindowEx, GWLP_USERDATA, GetClientRect, GetForegroundWindow, GetMessageW, GetSystemMenu,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HICON, HMENU,
    IDC_ARROW, IDCANCEL, IDOK, IsDialogMessageW, IsZoomed, LoadCursorW, MB_OK, MSG,
    NCCALCSIZE_PARAMS, PostMessageW, PostQuitMessage, RegisterClassExW, SC_CLOSE, SC_MAXIMIZE,
    SC_MINIMIZE, SC_RESTORE, SIZE_MINIMIZED, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, TrackPopupMenu,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE,
    WM_COMMAND, WM_CREATE, WM_DESTROY, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_ERASEBKGND,
    WM_EXITSIZEMOVE, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION,
    WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCCREATE,
    WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
    WM_NCRBUTTONUP, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SETFONT,
    WM_SIZE, WM_SIZING, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_NOREDIRECTIONBITMAP, WS_OVERLAPPEDWINDOW, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR, s, w};

use crate::win_chrome::{
    HTCAPTION, HTCLOSE, HTMAXBUTTON, HTMINBUTTON, WinRect, classify_nc_hit_test,
    compute_maximize_client_rect, vk_to_ghostty_key,
};
use crate::windows::d3d11::D3d11Renderer;
use crate::{GuiEndpoint, GuiError, GuiLaunchOpts};

const WINDOW_CLASS_NAME: PCWSTR = w!("DoratMainWindowClass");
const PROMPT_CLASS_NAME: PCWSTR = w!("DoratPromptDialogClass");
const WM_WAKE: u32 = WM_APP + 1;
const CF_UNICODETEXT_FMT: u32 = 13;
const WHEEL_DELTA_I32: i32 = 120;
const DEFAULT_WIN_W_DIP: f32 = 1040.0;
const DEFAULT_WIN_H_DIP: f32 = 680.0;
const BS_DEFPUSHBUTTON_STYLE: u32 = 0x0000_0001;
const ES_AUTOHSCROLL_STYLE: u32 = 0x0000_0080;
const EM_SETSEL_MSG: u32 = 0x00B1;
const PROMPT_EDIT_ID: usize = 101;

thread_local! {
    static CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
    static PROMPT_CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
    static LAUNCH_OPTS: RefCell<Option<GuiLaunchOpts>> = const { RefCell::new(None) };
    static ACTIVE_WINDOWS: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

pub fn set_launch_opts(opts: GuiLaunchOpts) {
    LAUNCH_OPTS.with(|slot| *slot.borrow_mut() = Some(opts));
}

pub fn register_window_class() -> Result<(), GuiError> {
    let already = CLASS_REGISTERED.with(|flag| *flag.borrow());
    if already {
        return Ok(());
    }

    let hinstance = current_hinstance()?;
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: HICON::default(),
        hCursor: cursor,
        hbrBackground: Default::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: WINDOW_CLASS_NAME,
        hIconSm: HICON::default(),
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(GuiError::Platform("RegisterClassExW failed".to_string()));
    }

    CLASS_REGISTERED.with(|flag| *flag.borrow_mut() = true);
    Ok(())
}

struct CreateInit {
    state: Option<Box<WindowState>>,
}

pub fn spawn_window(opts: GuiLaunchOpts) -> Result<HWND, GuiError> {
    let hinstance = current_hinstance()?;
    let (config, _warnings) = load_config_lenient(&opts.config_path);

    // Ownership transfer slot: `WM_NCCREATE` takes `state` into `GWLP_USERDATA`; if creation
    // fails before `WM_NCCREATE`, `init` drops it cleanly with zero risk of double-free.
    let mut init = CreateInit {
        state: Some(Box::new(WindowState::new(opts, config))),
    };

    // Always create with WS_EX_NOREDIRECTIONBITMAP so DirectComposition owns presentation
    // permanently and dynamic `opacity` changes in the `⚙` popover never recreate HWND.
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
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if ptr.is_null() {
            Err(GuiError::Platform(
                "window state missing after CreateWindowExW".to_string(),
            ))
        } else {
            (*ptr).initialize_after_create(hwnd)
        }
    };

    if let Err(err) = init_res {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(err);
    }

    ACTIVE_WINDOWS.with(|list| list.borrow_mut().push(hwnd.0 as isize));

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
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    Ok(hwnd)
}

fn current_hinstance() -> Result<HINSTANCE, GuiError> {
    let module: HMODULE = unsafe {
        GetModuleHandleW(None)
            .map_err(|e| GuiError::Platform(format!("GetModuleHandleW failed: {e}")))?
    };
    Ok(HINSTANCE(module.0))
}

struct WindowState {
    opts: GuiLaunchOpts,
    config: Config,
    hwnd: HWND,
    dpi: u32,
    dpi_scale: f32,
    phys_w: u32,
    phys_h: u32,
    renderer: Option<D3d11Renderer>,
    runtime: Option<ClientRuntime>,
    wake_pending: Arc<AtomicBool>,

    last_chrome: ChromeLayout,
    last_cursor_dip: (f32, f32, f32),
    in_size_move: bool,
    focused: bool,
    mouse_buttons_down: u8,
    pressed_caption_btn: Option<isize>,
    tracking_nc_mouse: bool,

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
        let default_chrome = ChromeLayout::compute(
            PlatformChrome::Windows,
            DEFAULT_WIN_W_DIP,
            DEFAULT_WIN_H_DIP,
            &ChromeViewState::default(),
        );
        Self {
            opts,
            config,
            hwnd: HWND::default(),
            dpi: 96,
            dpi_scale: 1.0,
            phys_w: DEFAULT_WIN_W_DIP as u32,
            phys_h: DEFAULT_WIN_H_DIP as u32,
            renderer: None,
            runtime: None,
            wake_pending: Arc::new(AtomicBool::new(false)),
            last_chrome: default_chrome,
            last_cursor_dip: (0.0, 36.0, 16.0),
            in_size_move: false,
            focused: true,
            mouse_buttons_down: 0,
            pressed_caption_btn: None,
            tracking_nc_mouse: false,
            ime_preedit: None,
            pending_high_surrogate: None,
            suppress_next_char: false,
            last_keydown_ghostty: 0,
            last_keydown_unshifted: 0,
            wheel_accum: 0,
            dragging_tab_id: None,
        }
    }

    fn initialize_after_create(&mut self, hwnd: HWND) -> Result<(), GuiError> {
        self.hwnd = hwnd;
        self.refresh_dpi_and_client_rect();

        // Extend 1px DWM frame into client area for native shadow & minimal fused top border.
        extend_dwm_frame_top_1px(hwnd);
        self.apply_dwm_dark_mode();

        let renderer = D3d11Renderer::new(
            hwnd,
            self.phys_w,
            self.phys_h,
            self.dpi_scale,
            &self.config.font_family,
            self.config.font_size,
        )?;
        self.renderer = Some(renderer);

        let (endpoint, client_kind) = build_client_endpoint(&self.opts.endpoint);
        let wake_hwnd_raw = hwnd.0 as isize;
        let wake_pending = Arc::clone(&self.wake_pending);
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !wake_pending.swap(true, Ordering::AcqRel) {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(wake_hwnd_raw as *mut c_void)),
                        WM_WAKE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        });

        let runtime = ClientRuntime::spawn(
            endpoint,
            client_kind,
            self.opts.config_path.clone(),
            self.config.clone(),
            waker,
        )
        .map_err(|e| GuiError::Client(e.to_string()))?;

        let (view_px, cell_px) = self.terminal_metrics_px();
        runtime.on_window_resize(view_px, cell_px);
        self.runtime = Some(runtime);

        self.render_now(true, 1);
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

    fn terminal_metrics_px(&self) -> ((f32, f32), (f32, f32)) {
        let vp = self.last_chrome.terminal_viewport;
        let view_w_px = (vp.w * self.dpi_scale).max(1.0);
        let view_h_px = (vp.h * self.dpi_scale).max(1.0);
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

    fn render_now(&mut self, force: bool, sync_interval: u32) {
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let (cell_w_dip, cell_h_dip) = self.cell_size_dip();
        let preedit = self.ime_preedit.as_deref();

        let scene: Option<SceneFrame> = {
            let Some(rt) = &self.runtime else {
                return;
            };
            if force {
                rt.render_scene_force(
                    PlatformChrome::Windows,
                    win_w_dip,
                    win_h_dip,
                    cell_w_dip,
                    cell_h_dip,
                    preedit,
                )
            } else {
                rt.poll_scene(
                    PlatformChrome::Windows,
                    win_w_dip,
                    win_h_dip,
                    cell_w_dip,
                    cell_h_dip,
                    preedit,
                )
            }
        };

        let Some(scene) = scene else {
            return;
        };

        self.last_chrome = scene.chrome.clone();
        self.update_cursor_anchor_from_scene(&scene);

        if let Some(renderer) = &mut self.renderer
            && let Err(e) = renderer.render(&scene, sync_interval)
        {
            tracing::warn!(error = %e, "D3D11 frame render failed");
        }
    }

    fn update_cursor_anchor_from_scene(&mut self, scene: &SceneFrame) {
        let vp = scene.chrome.terminal_viewport;
        let tf = scene.terminal_viewport_transform;
        let scaled_ch = (tf.cell_h * tf.scale).max(12.0);
        // Track a reasonable IME anchor inside the terminal viewport (refined when preedit or
        // cursor overlay quad is emitted).
        let mut cx = vp.x + tf.offset_x;
        let mut cy = vp.y + tf.offset_y;
        if let Some(first_overlay) = scene
            .overlay_quads
            .iter()
            .find(|q| q.y >= vp.y && q.y < vp.bottom() && q.w <= tf.cell_w * tf.scale * 2.5)
        {
            cx = first_overlay.x;
            cy = first_overlay.y;
        }
        self.last_cursor_dip = (cx, cy, scaled_ch);
    }

    fn handle_wake(&mut self) -> Vec<(String, String)> {
        self.wake_pending.store(false, Ordering::Release);
        let actions = match &self.runtime {
            Some(rt) => rt.poll_actions(),
            None => Vec::new(),
        };

        let mut need_redraw = false;
        let mut close_self = false;
        let mut quit_all = false;
        let mut open_new_window = false;
        let mut rename_workspaces: Vec<(String, String)> = Vec::new();

        for action in actions {
            match action {
                ClientAction::Redraw => {
                    need_redraw = true;
                }
                ClientAction::OpenNewWindow => {
                    open_new_window = true;
                }
                ClientAction::CopyClipboard(text) => {
                    write_clipboard_text(self.hwnd, &text);
                }
                ClientAction::OpenConfigFile(path) => {
                    open_path_in_shell(self.hwnd, &path);
                }
                ClientAction::Bell => {
                    system_bell();
                }
                ClientAction::Notify { title, body } => {
                    tracing::info!(%title, %body, "desktop notification");
                    flash_window_if_unfocused(self.hwnd);
                }
                ClientAction::PromptRenameWorkspace {
                    workspace_id,
                    current_name,
                } => {
                    rename_workspaces.push((workspace_id, current_name));
                }
                ClientAction::ConfigChanged(new_cfg) => {
                    let font_changed = new_cfg.font_family != self.config.font_family
                        || (new_cfg.font_size - self.config.font_size).abs() > 0.01;
                    let theme_changed = new_cfg.theme != self.config.theme;
                    self.config = new_cfg;
                    if font_changed {
                        if let Some(renderer) = &mut self.renderer
                            && let Err(e) = renderer.update_font(
                                &self.config.font_family,
                                self.config.font_size,
                                self.dpi_scale,
                            )
                        {
                            tracing::warn!(error = %e, "failed to reload DirectWrite font");
                        }
                        let (view_px, cell_px) = self.terminal_metrics_px();
                        if let Some(rt) = &self.runtime {
                            rt.on_window_resize(view_px, cell_px);
                        }
                    }
                    if theme_changed {
                        self.apply_dwm_dark_mode();
                    }
                    // Opacity changes flow straight through SceneFrame::clear_color[3] into
                    // DXGI_ALPHA_MODE_PREMULTIPLIED DirectComposition without recreating HWND.
                    need_redraw = true;
                }
                ClientAction::CloseWindow => {
                    close_self = true;
                }
                ClientAction::QuitGuiOnly | ClientAction::QuitAllDone => {
                    quit_all = true;
                }
            }
        }

        if open_new_window {
            spawn_sibling_window();
        }
        if quit_all {
            close_all_windows();
            return Vec::new();
        }
        if close_self {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            return Vec::new();
        }
        if need_redraw {
            self.render_now(false, 1);
        }
        rename_workspaces
    }

    fn handle_nc_calc_size(&mut self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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

    fn handle_dpi_changed(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as u32;
        if new_dpi > 0 {
            self.dpi = new_dpi;
            self.dpi_scale = (new_dpi as f32 / 96.0).max(0.5);
        }

        if lparam.0 != 0 {
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        self.refresh_dpi_and_client_rect();
        if let Some(renderer) = &mut self.renderer {
            let _ = renderer.update_font(
                &self.config.font_family,
                self.config.font_size,
                self.dpi_scale,
            );
            let _ = renderer.resize(self.phys_w, self.phys_h);
        }
        let (view_px, cell_px) = self.terminal_metrics_px();
        if let Some(rt) = &self.runtime {
            rt.on_window_resize(view_px, cell_px);
        }
        self.render_now(true, 1);
    }

    fn handle_size(&mut self, wparam: WPARAM, lparam: LPARAM) {
        if wparam.0 == SIZE_MINIMIZED as usize {
            return;
        }
        let new_w = (lparam.0 & 0xFFFF) as u32;
        let new_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
        if new_w == 0 || new_h == 0 {
            return;
        }
        self.phys_w = new_w;
        self.phys_h = new_h;
        if let Some(renderer) = &mut self.renderer {
            let _ = renderer.resize(new_w, new_h);
        }
        // Recompute chrome viewport bounds before reporting terminal size to runtime.
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let bar_h = self.last_chrome.topbar_rect.h;
        let banner_h = self
            .last_chrome
            .exit_banner
            .as_ref()
            .map_or(0.0, |b| b.rect.h);
        let term_h_dip = (win_h_dip - bar_h - banner_h).max(1.0);
        let view_px = (win_w_dip * self.dpi_scale, term_h_dip * self.dpi_scale);
        let (_, cell_px) = self.terminal_metrics_px();
        if let Some(rt) = &self.runtime {
            rt.on_window_resize(view_px, cell_px);
        }
        let sync = if self.in_size_move { 0 } else { 1 };
        self.render_now(true, sync);
    }

    fn handle_focus(&mut self, focused: bool) {
        self.focused = focused;
        let (view_px, cell_px) = self.terminal_metrics_px();
        if let Some(rt) = &self.runtime {
            rt.on_focus_change(focused, view_px, cell_px);
        }
        self.render_now(false, 1);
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
            let (cx_dip, cy_dip, ch_dip) = self.last_cursor_dip;
            let x_px = (cx_dip * self.dpi_scale).round() as i32;
            let y_px = (cy_dip * self.dpi_scale).round() as i32;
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
                    right: x_px + h_px,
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

            if (flags & GCS_COMPSTR.0) != 0 {
                let text = read_ime_string(himc, GCS_COMPSTR);
                self.ime_preedit = if text.is_empty() { None } else { Some(text) };
                self.update_ime_position();
                handled = true;
            }

            if (flags & GCS_RESULTSTR.0) != 0 {
                let committed = read_ime_string(himc, GCS_RESULTSTR);
                self.ime_preedit = None;
                if !committed.is_empty()
                    && let Some(rt) = &self.runtime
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

            let _ = ImmReleaseContext(self.hwnd, himc);
        }

        if handled {
            self.render_now(true, 1);
        }
        handled
    }

    fn handle_key_down(&mut self, wparam: WPARAM, lparam: LPARAM) -> bool {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let is_repeat = ((lparam.0 >> 30) & 1) != 0;
        let mods = current_mods();
        let ctrl = (mods.0 & Mods::CTRL) != 0;
        let shift = (mods.0 & Mods::SHIFT) != 0;
        let alt = (mods.0 & Mods::ALT) != 0;

        // Ignore pure modifier-key presses for shortcut dispatch.
        if is_modifier_vk(vk) {
            return false;
        }

        // Application shortcuts (Windows standard Ctrl+Shift+* and Ctrl+1..9).
        if ctrl && shift && !alt {
            match vk {
                0x4E => {
                    // Ctrl+Shift+N: open new window
                    spawn_sibling_window();
                    self.suppress_next_char = true;
                    return true;
                }
                0x54 => {
                    // Ctrl+Shift+T: new tab
                    if let Some(rt) = &self.runtime {
                        rt.create_tab();
                    }
                    self.suppress_next_char = true;
                    return true;
                }
                0x57 => {
                    // Ctrl+Shift+W: close active tab
                    if let Some(rt) = &self.runtime {
                        rt.close_active_tab();
                    }
                    self.suppress_next_char = true;
                    return true;
                }
                0x43 => {
                    // Ctrl+Shift+C: copy selection
                    if let Some(rt) = &self.runtime
                        && let Some(text) = rt.copy_selection()
                    {
                        write_clipboard_text(self.hwnd, &text);
                    }
                    self.suppress_next_char = true;
                    return true;
                }
                0x56 => {
                    // Ctrl+Shift+V: paste clipboard
                    if let Some(text) = read_clipboard_text(self.hwnd)
                        && let Some(rt) = &self.runtime
                    {
                        rt.send_paste(&text);
                    }
                    self.suppress_next_char = true;
                    return true;
                }
                _ => {}
            }
        }

        if ctrl && !shift && !alt {
            // Ctrl+1..9: switch tab by 0-based index
            if (0x31..=0x39).contains(&vk) {
                let idx = usize::from(vk - 0x31);
                if let Some(rt) = &self.runtime {
                    rt.select_tab_index(idx);
                }
                self.suppress_next_char = true;
                return true;
            }
            // Ctrl+= / Ctrl+- / Ctrl+0: font size adjust
            let font_action = match vk {
                0xBB | 0x6B => Some(PopoverAction::FontSizeIncrease),
                0xBD | 0x6D => Some(PopoverAction::FontSizeDecrease),
                0x30 | 0x60 => Some(PopoverAction::FontSizeReset),
                _ => None,
            };
            if let Some(act) = font_action {
                let (view_px, cell_px) = self.terminal_metrics_px();
                if let Some(rt) = &self.runtime {
                    rt.handle_hit_target(HitTarget::PopoverItem(act), view_px, cell_px);
                }
                self.suppress_next_char = true;
                return true;
            }
        }

        // Shift+PageUp / Shift+PageDown: local scrollback navigation
        if shift && !ctrl && !alt && (vk == 0x21 || vk == 0x22) {
            let delta = if vk == 0x21 { -12 } else { 12 };
            if let Some(rt) = &self.runtime {
                rt.on_scroll(delta);
            }
            self.suppress_next_char = true;
            return true;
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
            self.suppress_next_char = true;
            return true;
        }

        self.suppress_next_char = false;
        false
    }

    fn handle_key_up(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let ghostty_key = vk_to_ghostty_key(vk, extended);
        if ghostty_key == 0 {
            return;
        }
        if let Some(rt) = &self.runtime {
            rt.send_key(KeyInput {
                action: KeyAction::Release,
                key: ghostty_key,
                mods: current_mods(),
                consumed_mods: Mods(0),
                composing: self.ime_preedit.is_some(),
                utf8: String::new(),
                unshifted_codepoint: vk_unshifted_codepoint(vk),
            });
        }
    }

    fn handle_char(&mut self, wparam: WPARAM) {
        if self.suppress_next_char {
            self.suppress_next_char = false;
            return;
        }

        let code_unit = (wparam.0 & 0xFFFF) as u16;
        // Ignore control chars already encoded directly in WM_KEYDOWN (Enter/Tab/Backspace/Esc).
        if code_unit < 0x20 || code_unit == 0x7F {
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

        let mods = current_mods();
        let consumed = Mods(mods.0 & (Mods::SHIFT | Mods::ALT | Mods::CTRL));
        let mut utf8 = String::with_capacity(4);
        utf8.push(ch);

        if let Some(rt) = &self.runtime {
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

    fn client_pos_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let px = (lparam.0 & 0xFFFF) as i16 as f32;
        let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
        (px / self.dpi_scale, py / self.dpi_scale)
    }

    fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        lparam: LPARAM,
    ) {
        let (lx, ly) = self.client_pos_dip(lparam);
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

        // Handle chrome clicks on left button press.
        if button == MouseButton::Left {
            if pressed {
                if !matches!(target, HitTarget::Terminal) {
                    if let HitTarget::Tab(ref tid) = target {
                        self.dragging_tab_id = Some(tid.clone());
                    }
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.handle_hit_target(target, view_px, cell_px);
                    }
                    return;
                }
                // Dismiss open popover when clicking terminal area.
                if self.last_chrome.popover.is_some() {
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.handle_hit_target(HitTarget::Terminal, view_px, cell_px);
                    }
                }
                unsafe {
                    let _ = SetCapture(self.hwnd);
                }
            } else {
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
                    return;
                }
                if self.mouse_buttons_down == 0 {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
            }
        }

        self.forward_terminal_mouse(
            if pressed {
                MouseAction::Press
            } else {
                MouseAction::Release
            },
            Some(button),
            lx,
            ly,
        );
    }

    fn handle_mouse_move(&mut self, lparam: LPARAM) {
        let (lx, ly) = self.client_pos_dip(lparam);
        if self.dragging_tab_id.is_some() {
            return;
        }
        self.forward_terminal_mouse(MouseAction::Motion, None, lx, ly);
    }

    fn handle_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let delta = ((wparam.0 >> 16) as i16) as i32;
        self.wheel_accum += delta;
        let notches = self.wheel_accum / WHEEL_DELTA_I32;
        if notches == 0 {
            return;
        }
        self.wheel_accum -= notches * WHEEL_DELTA_I32;

        // WM_MOUSEWHEEL lparam carries screen coordinates -> convert to client logical coords.
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
        let lx = pt.x as f32 / self.dpi_scale;
        let ly = pt.y as f32 / self.dpi_scale;

        let button = if notches > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let steps = notches.unsigned_abs().min(10);
        let mut consumed_by_mouse = false;
        for _ in 0..steps {
            if self.forward_terminal_mouse(MouseAction::Press, Some(button), lx, ly) {
                consumed_by_mouse = true;
            }
        }
        if !consumed_by_mouse
            && let Some(rt) = &self.runtime
        {
            // Positive wheel delta scrolls up (negative viewport delta).
            rt.on_scroll((-notches * 3) as isize);
        }
    }

    fn forward_terminal_mouse(
        &self,
        action: MouseAction,
        button: Option<MouseButton>,
        lx: f32,
        ly: f32,
    ) -> bool {
        let vp = self.last_chrome.terminal_viewport;
        if vp.w <= 0.0 || vp.h <= 0.0 {
            return false;
        }
        let local_x_px = (lx - vp.x) * self.dpi_scale;
        let local_y_px = (ly - vp.y) * self.dpi_scale;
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

    fn handle_nc_lbutton_up(&mut self, wparam: WPARAM) -> bool {
        let hit = wparam.0 as isize;
        let pressed = self.pressed_caption_btn.take();
        if !matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
            return false;
        }
        if pressed == Some(hit) {
            unsafe {
                match hit {
                    HTMINBUTTON => {
                        let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                    }
                    HTMAXBUTTON => {
                        if IsZoomed(self.hwnd).as_bool() {
                            let _ = ShowWindow(self.hwnd, SW_RESTORE);
                        } else {
                            let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                        }
                    }
                    HTCLOSE => {
                        let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                    _ => {}
                }
            }
        }
        true
    }

    fn handle_nc_mouse_move(&mut self, wparam: WPARAM) {
        let hit = wparam.0 as isize;
        if matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) && !self.tracking_nc_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                self.tracking_nc_mouse = true;
            }
        }
    }

    fn handle_nc_rbutton_up(&self, wparam: WPARAM, lparam: LPARAM) -> bool {
        if wparam.0 as isize != HTCAPTION {
            return false;
        }
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        unsafe {
            let hmenu = GetSystemMenu(self.hwnd, false);
            if !hmenu.is_invalid() {
                let cmd = TrackPopupMenu(
                    hmenu,
                    TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                    sx,
                    sy,
                    Some(0),
                    self.hwnd,
                    None,
                );
                if cmd.0 != 0 {
                    let _ = PostMessageW(
                        Some(self.hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(cmd.0 as usize),
                        LPARAM(0),
                    );
                }
            }
        }
        true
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
            && let Some(mut state) = unsafe { (*init_ptr).state.take() }
        {
            state.hwnd = hwnd;
            let raw = Box::into_raw(state);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // Handle messages that may launch a nested modal dialog BEFORE taking `&mut WindowState`,
    // guaranteeing zero mutable-reference aliasing across re-entrant Win32 dispatch.
    if msg == WM_LBUTTONDBLCLK {
        let tab_rename = {
            let state = unsafe { &mut *state_ptr };
            let (lx, ly) = state.client_pos_dip(lparam);
            match state.last_chrome.hit_test(lx, ly) {
                HitTarget::Tab(tab_id) => {
                    let current_title = state
                        .last_chrome
                        .tabs
                        .iter()
                        .find(|t| t.tab_id == tab_id)
                        .map(|t| t.title.clone())
                        .unwrap_or_default();
                    Some((tab_id, current_title))
                }
                _ => {
                    state.handle_mouse_button(MouseButton::Left, true, lparam);
                    None
                }
            }
        };
        if let Some((tab_id, current_title)) = tab_rename
            && let Some(new_title) = prompt_text_input(
                hwnd,
                "Rename Tab",
                "Enter a custom title for this tab (leave empty to reset):",
                &current_title,
            )
        {
            let fresh_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState };
            if !fresh_ptr.is_null()
                && let Some(rt) = unsafe { &(*fresh_ptr).runtime }
            {
                rt.rename_tab(tab_id, new_title);
            }
        }
        return LRESULT(0);
    }

    if msg == WM_WAKE {
        let rename_workspaces = {
            let state = unsafe { &mut *state_ptr };
            state.handle_wake()
        };
        for (workspace_id, current_name) in rename_workspaces {
            if let Some(new_name) = prompt_text_input(
                hwnd,
                "Rename Workspace",
                "Enter a name for this workspace (leave empty for unnamed):",
                &current_name,
            ) {
                let fresh_ptr =
                    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState };
                if !fresh_ptr.is_null()
                    && let Some(rt) = unsafe { &(*fresh_ptr).runtime }
                {
                    rt.rename_workspace(workspace_id, new_name);
                }
            }
        }
        return LRESULT(0);
    }

    let state = unsafe { &mut *state_ptr };

    match msg {
        WM_CREATE => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_NCCALCSIZE => state.handle_nc_calc_size(wparam, lparam),
        WM_NCHITTEST => state.handle_nc_hit_test(lparam),
        WM_NCMOUSEMOVE => {
            state.handle_nc_mouse_move(wparam);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCMOUSELEAVE => {
            state.tracking_nc_mouse = false;
            state.pressed_caption_btn = None;
            LRESULT(0)
        }
        WM_NCLBUTTONDOWN => {
            if state.handle_nc_lbutton_down(wparam) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_NCLBUTTONUP => {
            if state.handle_nc_lbutton_up(wparam) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_NCRBUTTONUP => {
            if state.handle_nc_rbutton_up(wparam, lparam) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_DPICHANGED => {
            state.handle_dpi_changed(wparam, lparam);
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            state.in_size_move = true;
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            state.in_size_move = false;
            state.render_now(true, 1);
            LRESULT(0)
        }
        WM_SIZE => {
            state.handle_size(wparam, lparam);
            LRESULT(0)
        }
        WM_SIZING => {
            // Keep DirectComposition surface synchronized during modal resize drag.
            state.refresh_dpi_and_client_rect();
            if let Some(renderer) = &mut state.renderer {
                let _ = renderer.resize(state.phys_w, state.phys_h);
            }
            state.render_now(true, 0);
            LRESULT(1)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            state.render_now(true, if state.in_size_move { 0 } else { 1 });
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            state.handle_focus(true);
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            state.handle_focus(false);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            state.handle_focus(active);
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION => {
            state.handle_ime_start_composition();
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_COMPOSITION => {
            if state.handle_ime_composition(lparam) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_IME_ENDCOMPOSITION => {
            state.ime_preedit = None;
            state.render_now(true, 1);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if state.handle_key_down(wparam, lparam) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            state.handle_key_up(wparam, lparam);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CHAR | WM_SYSCHAR => {
            state.handle_char(wparam);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            state.handle_mouse_button(MouseButton::Left, true, lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            state.handle_mouse_button(MouseButton::Left, false, lparam);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            state.handle_mouse_button(MouseButton::Right, true, lparam);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            state.handle_mouse_button(MouseButton::Right, false, lparam);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            state.handle_mouse_button(MouseButton::Middle, true, lparam);
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            state.handle_mouse_button(MouseButton::Middle, false, lparam);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            state.handle_mouse_move(lparam);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            state.handle_mouse_wheel(wparam, lparam);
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
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            let boxed = unsafe { Box::from_raw(state_ptr) };
            if let Some(rt) = &boxed.runtime {
                rt.close();
            }
            drop(boxed);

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

fn spawn_sibling_window() {
    let opts = LAUNCH_OPTS.with(|slot| slot.borrow().clone());
    if let Some(opts) = opts
        && let Err(e) = spawn_window(opts)
    {
        tracing::warn!(error = %e, "failed to open sibling dorat window");
    }
}

fn close_all_windows() {
    let hwnds: Vec<isize> = ACTIVE_WINDOWS.with(|list| list.borrow().clone());
    for raw in hwnds {
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut c_void));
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

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT_FMT).ok()?;
            let hglobal = windows::Win32::Foundation::HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 4 * 1024 * 1024 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Some(text)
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

/// Flashes the taskbar button when a notification arrives while this window is unfocused.
fn flash_window_if_unfocused(hwnd: HWND) {
    unsafe {
        if GetForegroundWindow() == hwnd {
            return;
        }
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 3,
            dwTimeout: 0,
        };
        let _ = FlashWindowEx(&info);
    }
}

struct PromptDialogState {
    edit_hwnd: HWND,
    accepted: bool,
    done: bool,
    result: String,
}

fn ensure_prompt_dialog_class(hinstance: HINSTANCE) -> bool {
    let already = PROMPT_CLASS_REGISTERED.with(|r| *r.borrow());
    if already {
        return true;
    }
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(prompt_dialog_wnd_proc),
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut c_void),
        lpszClassName: PROMPT_CLASS_NAME,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom != 0 {
        PROMPT_CLASS_REGISTERED.with(|r| *r.borrow_mut() = true);
        true
    } else {
        false
    }
}

unsafe extern "system" fn prompt_dialog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PromptDialogState };
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *ptr };
    match msg {
        WM_COMMAND => {
            let ctrl_id = (wparam.0 & 0xFFFF) as i32;
            if ctrl_id == IDOK.0 {
                let len = unsafe { GetWindowTextLengthW(state.edit_hwnd) };
                if len > 0 {
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let copied = unsafe { GetWindowTextW(state.edit_hwnd, &mut buf) };
                    if copied > 0 {
                        state.result = String::from_utf16_lossy(&buf[..copied as usize]);
                    }
                } else {
                    state.result.clear();
                }
                state.accepted = true;
                state.done = true;
                LRESULT(0)
            } else if ctrl_id == IDCANCEL.0 {
                state.accepted = false;
                state.done = true;
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_CLOSE => {
            state.accepted = false;
            state.done = true;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Shows a lightweight native Win32 modal text-input dialog for renaming Tabs and Workspaces.
fn prompt_text_input(
    owner: HWND,
    title: &str,
    label: &str,
    initial: &str,
) -> Option<Option<String>> {
    let hinstance = current_hinstance().ok()?;
    if !ensure_prompt_dialog_class(hinstance) {
        return None;
    }

    let dpi = unsafe { GetDpiForWindow(owner) };
    let scale = if dpi > 0 {
        (dpi as f32 / 96.0).max(1.0)
    } else {
        1.0
    };
    let s = |v: i32| ((v as f32) * scale).round() as i32;

    let dlg_w = s(360);
    let dlg_h = s(148);
    let mut owner_rc = RECT::default();
    let (pos_x, pos_y) = if unsafe { GetWindowRect(owner, &mut owner_rc) }.is_ok() {
        (
            owner_rc.left + ((owner_rc.right - owner_rc.left - dlg_w) / 2),
            owner_rc.top + ((owner_rc.bottom - owner_rc.top - dlg_h) / 2),
        )
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let wide_label: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
    let wide_initial: Vec<u16> = initial.encode_utf16().chain(std::iter::once(0)).collect();

    let dlg = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PROMPT_CLASS_NAME,
            PCWSTR(wide_title.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            pos_x,
            pos_y,
            dlg_w,
            dlg_h,
            Some(owner),
            None,
            Some(hinstance),
            None,
        )
    }
    .ok()?;

    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    let set_font = |ctrl: HWND| unsafe {
        let _ = SendMessageW(
            ctrl,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    };

    if let Ok(lbl) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR(wide_label.as_ptr()),
            WS_CHILD | WS_VISIBLE,
            s(14),
            s(12),
            s(320),
            s(20),
            Some(dlg),
            None,
            Some(hinstance),
            None,
        )
    } {
        set_font(lbl);
    }

    let Ok(edit_hwnd) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR(wide_initial.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL_STYLE),
            s(14),
            s(38),
            s(320),
            s(24),
            Some(dlg),
            Some(HMENU(PROMPT_EDIT_ID as *mut c_void)),
            Some(hinstance),
            None,
        )
    }) else {
        unsafe {
            let _ = DestroyWindow(dlg);
        }
        return None;
    };
    set_font(edit_hwnd);

    if let Ok(ok_btn) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("OK"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON_STYLE),
            s(176),
            s(74),
            s(74),
            s(26),
            Some(dlg),
            Some(HMENU(IDOK.0 as isize as *mut c_void)),
            Some(hinstance),
            None,
        )
    } {
        set_font(ok_btn);
    }

    if let Ok(cancel_btn) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Cancel"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            s(260),
            s(74),
            s(74),
            s(26),
            Some(dlg),
            Some(HMENU(IDCANCEL.0 as isize as *mut c_void)),
            Some(hinstance),
            None,
        )
    } {
        set_font(cancel_btn);
    }

    let state_ptr = Box::into_raw(Box::new(PromptDialogState {
        edit_hwnd,
        accepted: false,
        done: false,
        result: String::new(),
    }));
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, state_ptr as isize);
        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(edit_hwnd));
        let _ = SendMessageW(
            edit_hwnd,
            EM_SETSEL_MSG,
            Some(WPARAM(0)),
            Some(LPARAM(-1)),
        );
    }

    let mut msg = MSG::default();
    loop {
        if unsafe { (*state_ptr).done } {
            break;
        }
        let rc = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if rc.0 <= 0 {
            if msg.message == WM_QUIT {
                unsafe {
                    PostQuitMessage(msg.wParam.0 as i32);
                }
            }
            break;
        }
        unsafe {
            if !IsDialogMessageW(dlg, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = EnableWindow(owner, true);
        let _ = DestroyWindow(dlg);
        let _ = SetForegroundWindow(owner);
    }
    let prompt_state = unsafe { Box::from_raw(state_ptr) };

    if prompt_state.accepted {
        let trimmed = prompt_state.result.trim();
        if trimmed.is_empty() {
            Some(None)
        } else {
            Some(Some(trimmed.to_string()))
        }
    } else {
        None
    }
}
