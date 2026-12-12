use std::ffi::c_void;
use std::pin::Pin;
use std::ptr;

use ghostty_vt_sys as sys;
use thiserror::Error;

use crate::{FramedSnapshot, Rgb, SnapshotError};

#[derive(Debug, Error)]
pub enum VtError {
    #[error("libghostty-vt error code {0}")]
    Code(sys::GhosttyResult),
    #[error("invalid terminal dimensions ({0}x{1})")]
    InvalidDimensions(u16, u16),
}

impl VtError {
    pub(crate) fn check(res: sys::GhosttyResult) -> Result<(), Self> {
        if res == sys::GHOSTTY_SUCCESS {
            Ok(())
        } else {
            Err(Self::Code(res))
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThemeColors {
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Option<Rgb>,
    pub palette: [Rgb; 256],
    pub is_dark: bool,
}

#[derive(Debug, Clone)]
pub enum TerminalEvent {
    WritePty(Vec<u8>),
    Bell,
    TitleChanged(String),
    PwdChanged(String),
    ClipboardWrite(Vec<u8>),
    DesktopNotification { title: String, body: String },
    RenderHold(bool),
}

#[derive(Debug, Clone)]
pub struct TerminalConfig {
    pub cols: u16,
    pub rows: u16,
    pub cell_w_px: u32,
    pub cell_h_px: u32,
    pub scrollback_max_bytes: usize,
    pub continuation_max_bytes: usize,
    pub resize_pull_scrollback: bool,
    pub enable_write_pty: bool,
    pub is_dark: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
            scrollback_max_bytes: 8 * 1024 * 1024,
            continuation_max_bytes: 65536,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            enable_write_pty: false,
            is_dark: true,
        }
    }
}

pub(crate) struct CallbackState {
    pub cols: u16,
    pub rows: u16,
    pub cell_w_px: u32,
    pub cell_h_px: u32,
    pub is_dark: bool,
    pub on_event: Option<Box<dyn FnMut(TerminalEvent) + Send>>,
}

impl CallbackState {
    fn emit(&mut self, ev: TerminalEvent) {
        if let Some(cb) = self.on_event.as_mut() {
            cb(ev);
        }
    }
}

pub struct Terminal {
    pub(crate) raw: sys::GhosttyTerminal,
    pub(crate) cb_state: Pin<Box<CallbackState>>,
}

// SAFETY: GhosttyTerminal is thread-confined via Rust ownership (&mut self for mutations).
unsafe impl Send for Terminal {}

impl Drop for Terminal {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                sys::ghostty_terminal_free(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

impl Terminal {
    pub fn new(
        cfg: TerminalConfig,
        on_event: Option<Box<dyn FnMut(TerminalEvent) + Send>>,
    ) -> Result<Self, VtError> {
        if cfg.cols == 0 || cfg.rows == 0 {
            return Err(VtError::InvalidDimensions(cfg.cols, cfg.rows));
        }
        let mut raw: sys::GhosttyTerminal = ptr::null_mut();
        VtError::check(unsafe {
            sys::ghostty_terminal_new(ptr::null(), &mut raw, cfg.cols, cfg.rows)
        })?;

        let cb_state = Box::pin(CallbackState {
            cols: cfg.cols,
            rows: cfg.rows,
            cell_w_px: cfg.cell_w_px.max(1),
            cell_h_px: cfg.cell_h_px.max(1),
            is_dark: cfg.is_dark,
            on_event,
        });

        let mut term = Self { raw, cb_state };
        term.set_scrollback_max_bytes(cfg.scrollback_max_bytes)?;
        term.set_continuation_max_bytes(cfg.continuation_max_bytes)?;
        term.set_resize_pull_scrollback(cfg.resize_pull_scrollback)?;
        // Enable Unicode grapheme clustering (DEC mode 2027) by default so ZWJ emoji render intact.
        let grapheme_mode = sys::GhosttyTerminalModeConfig {
            mode: sys::ghostty_mode_new(2027, false),
            value: true,
        };
        unsafe {
            let _ = sys::ghostty_terminal_set(
                term.raw,
                sys::GHOSTTY_TERMINAL_OPT_MODE_DEFAULT,
                (&grapheme_mode as *const sys::GhosttyTerminalModeConfig).cast(),
            );
            let _ = sys::ghostty_terminal_set(
                term.raw,
                sys::GHOSTTY_TERMINAL_OPT_MODE,
                (&grapheme_mode as *const sys::GhosttyTerminalModeConfig).cast(),
            );
        }
        // Apply initial cell pixel dimensions as well.
        VtError::check(unsafe {
            sys::ghostty_terminal_resize(
                term.raw,
                cfg.cols,
                cfg.rows,
                cfg.cell_w_px.max(1),
                cfg.cell_h_px.max(1),
            )
        })?;

        term.install_callbacks(cfg.enable_write_pty)?;
        Ok(term)
    }

    pub(crate) unsafe fn from_raw_silent(raw: sys::GhosttyTerminal) -> Result<Self, VtError> {
        let mut cols: u16 = 80;
        let mut rows: u16 = 25;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                raw,
                sys::GHOSTTY_TERMINAL_DATA_COLS,
                (&mut cols as *mut u16).cast(),
            );
            let _ = sys::ghostty_terminal_get(
                raw,
                sys::GHOSTTY_TERMINAL_DATA_ROWS,
                (&mut rows as *mut u16).cast(),
            );
        }
        let cb_state = Box::pin(CallbackState {
            cols,
            rows,
            cell_w_px: 8,
            cell_h_px: 16,
            is_dark: true,
            on_event: None,
        });
        let mut term = Self { raw, cb_state };
        term.install_callbacks(false)?;
        Ok(term)
    }

    fn install_callbacks(&mut self, enable_write_pty: bool) -> Result<(), VtError> {
        let userdata_ptr =
            (self.cb_state.as_mut().get_mut() as *mut CallbackState).cast::<c_void>();
        unsafe {
            VtError::check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                userdata_ptr,
            ))?;
            // OSC 52 read is unconditionally disabled.
            VtError::check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_READ,
                ptr::null(),
            ))?;

            if enable_write_pty {
                let tn = b"xterm-256color";
                let tn_str = sys::GhosttyString {
                    ptr: tn.as_ptr(),
                    len: tn.len(),
                };
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_TERMINFO_NAME,
                    (&tn_str as *const sys::GhosttyString).cast(),
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                    on_write_pty as sys::GhosttyTerminalWritePtyFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_SIZE,
                    on_size as sys::GhosttyTerminalSizeFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    on_color_scheme as sys::GhosttyTerminalColorSchemeFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_BELL,
                    on_bell as sys::GhosttyTerminalBellFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                    on_title_changed as sys::GhosttyTerminalTitleChangedFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                    on_pwd_changed as sys::GhosttyTerminalPwdChangedFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                    on_clipboard_write as sys::GhosttyTerminalClipboardWriteFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                    on_desktop_notification as sys::GhosttyTerminalDesktopNotificationFn
                        as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                    on_render_hold as sys::GhosttyTerminalRenderHoldFn as *const c_void,
                ))?;
            } else {
                // Silent client replica: never answer queries back to PTY.
                for opt in [
                    sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                    sys::GHOSTTY_TERMINAL_OPT_SIZE,
                    sys::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                    sys::GHOSTTY_TERMINAL_OPT_BELL,
                    sys::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                ] {
                    VtError::check(sys::ghostty_terminal_set(self.raw, opt, ptr::null()))?;
                }
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                    on_render_hold as sys::GhosttyTerminalRenderHoldFn as *const c_void,
                ))?;
            }
        }
        Ok(())
    }

    pub fn set_scrollback_max_bytes(&mut self, bytes: usize) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&bytes as *const usize).cast(),
            )
        })
    }

    pub fn set_continuation_max_bytes(&mut self, bytes: usize) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES,
                (&bytes as *const usize).cast(),
            )
        })
    }

    pub fn set_resize_pull_scrollback(&mut self, enabled: bool) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_RESIZE_PULL_SCROLLBACK,
                (&enabled as *const bool).cast(),
            )
        })
    }

    pub fn set_color_scheme(&mut self, is_dark: bool) {
        self.cb_state.as_mut().get_mut().is_dark = is_dark;
    }

    /// Sets only the terminal's `.default` colors (preserving any dynamic OSC 4/10/11 overrides).
    pub fn apply_default_theme(&mut self, colors: &ThemeColors) -> Result<(), VtError> {
        self.cb_state.as_mut().get_mut().is_dark = colors.is_dark;
        let fg: sys::GhosttyColorRgb = colors.fg.into();
        let bg: sys::GhosttyColorRgb = colors.bg.into();
        let mut palette = [sys::GhosttyColorRgb::default(); 256];
        for (i, c) in colors.palette.iter().enumerate() {
            palette[i] = (*c).into();
        }
        unsafe {
            VtError::check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&fg as *const sys::GhosttyColorRgb).cast(),
            ))?;
            VtError::check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&bg as *const sys::GhosttyColorRgb).cast(),
            ))?;
            if let Some(cur) = colors.cursor {
                let c: sys::GhosttyColorRgb = cur.into();
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                    (&c as *const sys::GhosttyColorRgb).cast(),
                ))?;
            } else {
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                    ptr::null(),
                ))?;
            }
            VtError::check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                palette.as_ptr().cast(),
            ))?;
        }
        Ok(())
    }

    pub fn vt_write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        unsafe {
            sys::ghostty_terminal_vt_write(self.raw, bytes.as_ptr(), bytes.len());
        }
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<(), VtError> {
        if cols == 0 || rows == 0 {
            return Err(VtError::InvalidDimensions(cols, rows));
        }
        let st = self.cb_state.as_mut().get_mut();
        st.cols = cols;
        st.rows = rows;
        st.cell_w_px = cell_w_px.max(1);
        st.cell_h_px = cell_h_px.max(1);
        VtError::check(unsafe {
            sys::ghostty_terminal_resize(self.raw, cols, rows, st.cell_w_px, st.cell_h_px)
        })
    }

    pub fn size(&self) -> (u16, u16) {
        let mut cols: u16 = 0;
        let mut rows: u16 = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_COLS,
                (&mut cols as *mut u16).cast(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_ROWS,
                (&mut rows as *mut u16).cast(),
            );
        }
        (cols, rows)
    }

    pub fn total_rows(&self) -> usize {
        let mut v: usize = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_TOTAL_ROWS,
                (&mut v as *mut usize).cast(),
            );
        }
        v
    }

    pub fn scrollback_rows(&self) -> usize {
        let mut v: usize = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS,
                (&mut v as *mut usize).cast(),
            );
        }
        v
    }

    pub fn scroll_viewport_delta(&mut self, delta: isize) -> Result<(), VtError> {
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
            value: sys::GhosttyTerminalScrollViewportValue { delta },
        };
        VtError::check(unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) })
    }

    pub fn scroll_viewport_bottom(&mut self) -> Result<(), VtError> {
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM,
            value: sys::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
        };
        VtError::check(unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) })
    }

    /// Performs one bounded incremental compression pass. Returns `true` if more work remains.
    pub fn compress_incremental(&mut self) -> bool {
        let mut res: sys::GhosttyTerminalCompressionResult =
            sys::GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE;
        let rc = unsafe {
            sys::ghostty_terminal_compress(
                self.raw,
                sys::GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL,
                &mut res,
            )
        };
        rc == sys::GHOSTTY_SUCCESS && res == sys::GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING
    }

    pub fn is_mode_enabled(&self, mode: u16, ansi: bool) -> bool {
        let mut cfg = sys::GhosttyTerminalModeConfig {
            mode: sys::ghostty_mode_new(mode, ansi),
            value: false,
        };
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MODE,
                (&mut cfg as *mut sys::GhosttyTerminalModeConfig).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && cfg.value
    }

    /// Returns `true` when DEC private mode 2026 (Synchronized Output / BSU-ESU) is active.
    pub fn is_synchronized_output_enabled(&self) -> bool {
        let mut cfg = sys::GhosttyTerminalModeConfig {
            mode: sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT,
            value: false,
        };
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MODE,
                (&mut cfg as *mut sys::GhosttyTerminalModeConfig).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && cfg.value
    }

    pub fn is_vt_ground(&self) -> bool {
        let mut ground = true;
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_VT_GROUND,
                (&mut ground as *mut bool).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && ground
    }

    pub fn continuation_bytes(&self) -> Result<Vec<u8>, VtError> {
        let mut ptr_out: *mut u8 = ptr::null_mut();
        let mut len_out: usize = 0;
        VtError::check(unsafe {
            sys::ghostty_terminal_continuation_alloc(
                self.raw,
                ptr::null(),
                &mut ptr_out,
                &mut len_out,
            )
        })?;
        let bytes = if !ptr_out.is_null() && len_out > 0 {
            let slice = unsafe { std::slice::from_raw_parts(ptr_out, len_out) };
            let v = slice.to_vec();
            unsafe {
                sys::ghostty_free(ptr::null(), ptr_out, len_out);
            }
            v
        } else {
            if !ptr_out.is_null() {
                unsafe {
                    sys::ghostty_free(ptr::null(), ptr_out, len_out);
                }
            }
            Vec::new()
        };
        Ok(bytes)
    }

    pub fn encode_snapshot_framed(&self) -> Result<FramedSnapshot, SnapshotError> {
        crate::snapshot::encode_snapshot_framed(self)
    }

    pub fn format_vt_replay(
        &self,
        max_scrollback_rows: usize,
        include_palette: bool,
        append_continuation: bool,
    ) -> Result<Vec<u8>, VtError> {
        crate::formatter::format_vt_replay(self, max_scrollback_rows, include_palette, append_continuation)
    }

    pub fn set_selection_viewport(
        &mut self,
        start: (u16, u16),
        end: (u16, u16),
        rectangle: bool,
    ) -> Result<(), VtError> {
        let p_start = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: start.0,
                    y: start.1 as u32,
                },
            },
        };
        let p_end = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: end.0,
                    y: end.1 as u32,
                },
            },
        };
        let mut sel = sys::GhosttySelection {
            start: sys::GhosttyGridRef::default(),
            end: sys::GhosttyGridRef::default(),
            rectangle,
        };
        VtError::check(unsafe { sys::ghostty_terminal_grid_ref(self.raw, p_start, &mut sel.start) })?;
        VtError::check(unsafe { sys::ghostty_terminal_grid_ref(self.raw, p_end, &mut sel.end) })?;
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SELECTION,
                (&sel as *const sys::GhosttySelection).cast(),
            )
        })
    }

    pub fn clear_selection(&mut self) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(self.raw, sys::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null())
        })
    }

    pub fn extract_selection_text(&self, start: (u16, u16), end: (u16, u16)) -> Result<String, VtError> {
        crate::formatter::format_plain_viewport_selection(self, start, end)
    }
}

unsafe fn read_terminal_string(terminal: sys::GhosttyTerminal, data: sys::GhosttyTerminalData) -> String {
    let mut gs = sys::GhosttyString::default();
    let rc = unsafe {
        sys::ghostty_terminal_get(terminal, data, (&mut gs as *mut sys::GhosttyString).cast())
    };
    if rc == sys::GHOSTTY_SUCCESS && !gs.ptr.is_null() && gs.len > 0 {
        let bytes = unsafe { std::slice::from_raw_parts(gs.ptr, gs.len) };
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        String::new()
    }
}

unsafe extern "C" fn on_write_pty(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    st.emit(TerminalEvent::WritePty(bytes));
}

unsafe extern "C" fn on_bell(_terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::Bell);
}

unsafe extern "C" fn on_title_changed(terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    let title = unsafe { read_terminal_string(terminal, sys::GHOSTTY_TERMINAL_DATA_TITLE) };
    st.emit(TerminalEvent::TitleChanged(title));
}

unsafe extern "C" fn on_pwd_changed(terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    let pwd = unsafe { read_terminal_string(terminal, sys::GHOSTTY_TERMINAL_DATA_PWD) };
    st.emit(TerminalEvent::PwdChanged(pwd));
}

unsafe extern "C" fn on_size(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    out_size: *mut sys::GhosttySizeReportSize,
) -> bool {
    if userdata.is_null() || out_size.is_null() {
        return false;
    }
    let st = unsafe { &*userdata.cast::<CallbackState>() };
    unsafe {
        (*out_size).rows = st.rows;
        (*out_size).columns = st.cols;
        (*out_size).cell_width = st.cell_w_px;
        (*out_size).cell_height = st.cell_h_px;
    }
    true
}

unsafe extern "C" fn on_color_scheme(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    out_scheme: *mut sys::GhosttyColorScheme,
) -> bool {
    if userdata.is_null() || out_scheme.is_null() {
        return false;
    }
    let st = unsafe { &*userdata.cast::<CallbackState>() };
    unsafe {
        *out_scheme = if st.is_dark {
            sys::GHOSTTY_COLOR_SCHEME_DARK
        } else {
            sys::GHOSTTY_COLOR_SCHEME_LIGHT
        };
    }
    true
}

unsafe extern "C" fn on_clipboard_write(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    write: *const sys::GhosttyClipboardWrite,
) {
    if write.is_null() {
        return;
    }
    let w = unsafe { &*write };
    let mut text_plain: Option<Vec<u8>> = None;
    if !w.contents.is_null() && w.contents_len > 0 {
        let items = unsafe { std::slice::from_raw_parts(w.contents, w.contents_len) };
        for item in items {
            if !item.mime.ptr.is_null() && item.mime.len > 0 {
                let mime = unsafe { std::slice::from_raw_parts(item.mime.ptr, item.mime.len) };
                if mime == b"text/plain" || mime.starts_with(b"text/plain;") {
                    let payload = if !item.data.ptr.is_null() && item.data.len > 0 {
                        unsafe { std::slice::from_raw_parts(item.data.ptr, item.data.len) }.to_vec()
                    } else {
                        Vec::new()
                    };
                    text_plain = Some(payload);
                    break;
                }
            }
        }
    }

    if !userdata.is_null()
        && let Some(payload) = text_plain
    {
        let st = unsafe { &mut *userdata.cast::<CallbackState>() };
        st.emit(TerminalEvent::ClipboardWrite(payload));
    }

    if let Some(reply_fn) = w.reply {
        let reply = sys::GhosttyClipboardWriteReply {
            size: std::mem::size_of::<sys::GhosttyClipboardWriteReply>(),
            result: sys::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS,
            remember: false,
        };
        unsafe {
            reply_fn(write, &reply);
        }
    }
}

unsafe extern "C" fn on_desktop_notification(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    notif: *const sys::GhosttyTerminalDesktopNotification,
) {
    if userdata.is_null() || notif.is_null() {
        return;
    }
    let n = unsafe { &*notif };
    let title = if !n.title.ptr.is_null() && n.title.len > 0 {
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(n.title.ptr, n.title.len) })
            .into_owned()
    } else {
        String::new()
    };
    let body = if !n.body.ptr.is_null() && n.body.len > 0 {
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(n.body.ptr, n.body.len) })
            .into_owned()
    } else {
        String::new()
    };
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::DesktopNotification { title, body });
}

unsafe extern "C" fn on_render_hold(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    held: bool,
) {
    if userdata.is_null() {
        return;
    }
    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::RenderHold(held));
}
