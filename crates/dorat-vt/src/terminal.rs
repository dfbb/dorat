use std::ffi::c_void;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TERMINAL_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_terminal_instance_id() -> u64 {
    NEXT_TERMINAL_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

use ghostty_vt_sys as sys;
use thiserror::Error;

use crate::{CursorStyle, FramedSnapshot, Rgb, SnapshotError};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowWrapFlags {
    pub wrap: bool,
    pub wrap_continuation: bool,
    pub has_hyperlink: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalScrollbar {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

impl TerminalScrollbar {
    pub const fn at_top(&self) -> bool {
        self.offset == 0
    }

    pub const fn at_bottom(&self) -> bool {
        self.offset.saturating_add(self.len) >= self.total
    }
}

/// Granularity of an active pointer selection gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionGranularity {
    /// Character/cell-wise drag selection (single click).
    #[default]
    Cell,
    /// Word-wise selection and drag expansion (double click).
    Word,
    /// Logical soft-wrapped line selection and drag expansion (triple click).
    Line,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewportCellInfo {
    /// Primary codepoint of the cell (`' '` for empty or background-only cells).
    pub codepoint: char,
    /// Full multi-codepoint grapheme cluster (combining marks, decomposed accents, ZWJ)
    /// when the cell holds more than one scalar; `None` for single-codepoint cells to keep
    /// the common ASCII/BMP path allocation-free.
    pub grapheme: Option<Box<str>>,
    pub col: u16,
    pub wide_spacer: bool,
    pub has_hyperlink: bool,
    pub underlined: bool,
}

impl ViewportCellInfo {
    /// Appends this cell's full grapheme text (or single `codepoint`) into `out`.
    pub fn push_text_to(&self, out: &mut String) {
        if let Some(ref g) = self.grapheme {
            out.push_str(g);
        } else {
            out.push(self.codepoint);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProgramStatusKind {
    #[default]
    None,
    Permission,
    Question,
    Auth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusReport {
    pub state: ProgramStatusState,
    pub kind: ProgramStatusKind,
    pub progress: Option<u8>,
    pub id: String,
    pub app: String,
    pub title: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemanticPromptKind {
    PromptStart,
    InputStart,
    OutputStart,
    CommandEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SemanticPromptPromptKind {
    #[default]
    Primary,
    Right,
    Continuation,
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticPromptEvent {
    pub kind: SemanticPromptKind,
    pub prompt_kind: SemanticPromptPromptKind,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressReportState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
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
    ProgramStatus(ProgramStatusReport),
    SemanticPrompt(SemanticPromptEvent),
    ProgressReport {
        state: ProgressReportState,
        progress: Option<u8>,
    },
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

pub(crate) struct TrackedAnchor {
    raw: sys::GhosttyTrackedGridRef,
    is_alt_screen: bool,
}

// SAFETY: Owned exclusively by `Terminal` and accessed/freed under `&mut Terminal`.
unsafe impl Send for TrackedAnchor {}

impl Drop for TrackedAnchor {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                sys::ghostty_tracked_grid_ref_free(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// Inclusive screen coordinate span `((start_col, start_row), (end_col, end_row))`.
pub type ScreenRange = ((u16, u32), (u16, u32));

/// One logical (soft-wrap-unwrapped) line in screen coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalLine {
    pub start_row: u32,
    pub end_row: u32,
    pub text: String,
}

/// Opaque generational handle to a tracked screen coordinate owned by [`Terminal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnchorId {
    slot: usize,
    generation: u64,
}

pub(crate) struct AnchorSlot {
    generation: u64,
    anchor: Option<TrackedAnchor>,
}

pub struct Terminal {
    pub(crate) raw: sys::GhosttyTerminal,
    pub(crate) instance_id: u64,
    pub(crate) cb_state: Pin<Box<CallbackState>>,
    pub(crate) selection_anchor: Option<TrackedAnchor>,
    pub(crate) anchors: Vec<AnchorSlot>,
    pub(crate) next_anchor_gen: u64,
}

// SAFETY: GhosttyTerminal is thread-confined via Rust ownership (&mut self for mutations).
unsafe impl Send for Terminal {}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Untrack any anchors while the terminal is still alive.
        self.selection_anchor = None;
        self.anchors.clear();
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

        let mut term = Self {
            raw,
            instance_id: next_terminal_instance_id(),
            cb_state,
            selection_anchor: None,
            anchors: Vec::new(),
            next_anchor_gen: 1,
        };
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
        let mut term = Self {
            raw,
            instance_id: next_terminal_instance_id(),
            cb_state,
            selection_anchor: None,
            anchors: Vec::new(),
            next_anchor_gen: 1,
        };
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
                    sys::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                    on_program_status as sys::GhosttyTerminalProgramStatusFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,
                    on_semantic_prompt as sys::GhosttyTerminalSemanticPromptFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                    on_progress_report as sys::GhosttyTerminalProgressReportFn as *const c_void,
                ))?;
                VtError::check(sys::ghostty_terminal_set(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                    on_render_hold as sys::GhosttyTerminalRenderHoldFn as *const c_void,
                ))?;
            } else {
                // Silent mode (client replica or dormant history replay): never answer queries or emit alerts.
                for opt in [
                    sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                    sys::GHOSTTY_TERMINAL_OPT_SIZE,
                    sys::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    sys::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                    sys::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                    sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                    sys::GHOSTTY_TERMINAL_OPT_BELL,
                    sys::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                    sys::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                    sys::GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,
                    sys::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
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

    /// Toggles PTY query response and notification callbacks (`WritePty`, `Size`,
    /// `ColorScheme`, `Bell`, `TitleChanged`, `PwdChanged`, `ClipboardWrite`,
    /// `DesktopNotification`, `ProgramStatus`, `SemanticPrompt`, `ProgressReport`).
    ///
    /// Pass `false` during silent checkpoint/WAL replay, then `true` before waking a live PTY.
    pub fn set_write_pty_enabled(&mut self, enabled: bool) -> Result<(), VtError> {
        self.install_callbacks(enabled)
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

    pub fn set_default_cursor_style(&mut self, style: CursorStyle) -> Result<(), VtError> {
        let raw: sys::GhosttyCursorStyle = match style {
            CursorStyle::Bar => sys::GHOSTTY_CURSOR_STYLE_BAR,
            CursorStyle::Block => sys::GHOSTTY_CURSOR_STYLE_BLOCK,
            CursorStyle::Underline => sys::GHOSTTY_CURSOR_STYLE_UNDERLINE,
            CursorStyle::BlockHollow => sys::GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW,
        };
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE,
                (&raw as *const sys::GhosttyCursorStyle).cast(),
            )
        })
    }

    pub fn set_default_cursor_blink(&mut self, blink: bool) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK,
                (&blink as *const bool).cast(),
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

    pub fn scrollbar(&self) -> TerminalScrollbar {
        let mut raw = sys::GhosttyTerminalScrollbar::default();
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&mut raw as *mut sys::GhosttyTerminalScrollbar).cast(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            TerminalScrollbar {
                total: raw.total,
                offset: raw.offset,
                len: raw.len,
            }
        } else {
            TerminalScrollbar::default()
        }
    }

    pub fn is_viewport_active(&self) -> bool {
        let mut active = true;
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE,
                (&mut active as *mut bool).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && active
    }

    pub fn scroll_viewport_delta(&mut self, delta: isize) -> Result<(), VtError> {
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
            value: sys::GhosttyTerminalScrollViewportValue { delta },
        };
        VtError::check(unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) })
    }

    pub fn scroll_viewport_top(&mut self) -> Result<(), VtError> {
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_TOP,
            value: sys::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
        };
        VtError::check(unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) })
    }

    pub fn scroll_viewport_row(&mut self, row: usize) -> Result<(), VtError> {
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW,
            value: sys::GhosttyTerminalScrollViewportValue { row },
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

    /// Returns `true` when the alternate screen buffer is currently active.
    pub fn is_alt_screen(&self) -> bool {
        let mut screen: sys::GhosttyTerminalScreen = sys::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&mut screen as *mut sys::GhosttyTerminalScreen).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && screen == sys::GHOSTTY_TERMINAL_SCREEN_ALTERNATE
    }

    /// Returns `true` when any mouse tracking mode (`?9`, `?1000`, `?1002`, `?1003`) is active.
    pub fn is_mouse_tracking_enabled(&self) -> bool {
        let mut tracking = false;
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,
                (&mut tracking as *mut bool).cast(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && tracking
    }

    /// Returns the 0-indexed `(col, row)` cursor position within the active screen area.
    pub fn cursor_position(&self) -> (u16, u16) {
        let mut x: u16 = 0;
        let mut y: u16 = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_X,
                (&mut x as *mut u16).cast(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_Y,
                (&mut y as *mut u16).cast(),
            );
        }
        (x, y)
    }

    /// Returns the terminal's current working directory reported via OSC 7, or `None` if
    /// unset or whitespace-only.
    pub fn pwd(&self) -> Option<String> {
        let pwd = unsafe { read_terminal_string(self.raw, sys::GHOSTTY_TERMINAL_DATA_PWD) };
        if pwd.trim().is_empty() {
            None
        } else {
            Some(pwd)
        }
    }

    /// Reads soft-wrap and hyperlink row flags for a single viewport row.
    pub fn viewport_row_flags(&self, viewport_y: u16) -> Option<RowWrapFlags> {
        let (cols, rows) = self.size();
        if cols == 0 || viewport_y >= rows {
            return None;
        }
        let point = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: 0,
                    y: viewport_y as u32,
                },
            },
        };
        let mut grid_ref = sys::GhosttyGridRef::default();
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, point, &mut grid_ref) }
            != sys::GHOSTTY_SUCCESS
        {
            return None;
        }
        let mut row: sys::GhosttyRow = 0;
        if unsafe { sys::ghostty_grid_ref_row(&grid_ref, &mut row) } != sys::GHOSTTY_SUCCESS {
            return None;
        }
        let mut wrap = false;
        let mut wrap_continuation = false;
        let mut has_hyperlink = false;
        unsafe {
            let _ = sys::ghostty_row_get(
                row,
                sys::GHOSTTY_ROW_DATA_WRAP,
                (&mut wrap as *mut bool).cast(),
            );
            let _ = sys::ghostty_row_get(
                row,
                sys::GHOSTTY_ROW_DATA_WRAP_CONTINUATION,
                (&mut wrap_continuation as *mut bool).cast(),
            );
            let _ = sys::ghostty_row_get(
                row,
                sys::GHOSTTY_ROW_DATA_HYPERLINK,
                (&mut has_hyperlink as *mut bool).cast(),
            );
        }
        Some(RowWrapFlags {
            wrap,
            wrap_continuation,
            has_hyperlink,
        })
    }

    /// Reads the OSC 8 hyperlink URI for a single viewport cell, or `None` if absent.
    pub fn viewport_cell_hyperlink_uri(&self, col: u16, viewport_y: u16) -> Option<String> {
        let (cols, rows) = self.size();
        if col >= cols || viewport_y >= rows {
            return None;
        }
        let point = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: col,
                    y: viewport_y as u32,
                },
            },
        };
        let mut grid_ref = sys::GhosttyGridRef::default();
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, point, &mut grid_ref) }
            != sys::GHOSTTY_SUCCESS
        {
            return None;
        }

        let mut stack_buf = [0u8; 256];
        let mut written: usize = 0;
        let rc = unsafe {
            sys::ghostty_grid_ref_hyperlink_uri(
                &grid_ref,
                stack_buf.as_mut_ptr(),
                stack_buf.len(),
                &mut written,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            if written == 0 {
                return None;
            }
            return Some(String::from_utf8_lossy(&stack_buf[..written]).into_owned());
        }
        if rc == sys::GHOSTTY_OUT_OF_SPACE && written > 0 {
            let mut buf = vec![0u8; written];
            let mut written2: usize = 0;
            let rc2 = unsafe {
                sys::ghostty_grid_ref_hyperlink_uri(
                    &grid_ref,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut written2,
                )
            };
            if rc2 == sys::GHOSTTY_SUCCESS && written2 > 0 {
                buf.truncate(written2);
                return Some(
                    String::from_utf8(buf)
                        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
                );
            }
        }
        None
    }

    /// Extracts cell metadata for a single viewport row on demand (no full-screen scan).
    pub fn viewport_row_cells(&self, viewport_y: u16) -> Vec<ViewportCellInfo> {
        let (cols, rows) = self.size();
        if cols == 0 || viewport_y >= rows {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(cols as usize);
        for col in 0..cols {
            let point = sys::GhosttyPoint {
                tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
                value: sys::GhosttyPointValue {
                    coordinate: sys::GhosttyPointCoordinate {
                        x: col,
                        y: viewport_y as u32,
                    },
                },
            };
            let mut grid_ref = sys::GhosttyGridRef::default();
            if unsafe { sys::ghostty_terminal_grid_ref(self.raw, point, &mut grid_ref) }
                != sys::GHOSTTY_SUCCESS
            {
                continue;
            }
            let mut raw_cell: sys::GhosttyCell = 0;
            if unsafe { sys::ghostty_grid_ref_cell(&grid_ref, &mut raw_cell) }
                != sys::GHOSTTY_SUCCESS
            {
                continue;
            }

            let mut cp: u32 = 0;
            let mut wide: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
            let mut has_hyperlink = false;
            let mut has_styling = false;
            unsafe {
                let _ = sys::ghostty_cell_get(
                    raw_cell,
                    sys::GHOSTTY_CELL_DATA_WIDE,
                    (&mut wide as *mut sys::GhosttyCellWide).cast(),
                );
                if wide == sys::GHOSTTY_CELL_WIDE_SPACER_HEAD {
                    continue;
                }
                let _ = sys::ghostty_cell_get(
                    raw_cell,
                    sys::GHOSTTY_CELL_DATA_CODEPOINT,
                    (&mut cp as *mut u32).cast(),
                );
                let _ = sys::ghostty_cell_get(
                    raw_cell,
                    sys::GHOSTTY_CELL_DATA_HAS_HYPERLINK,
                    (&mut has_hyperlink as *mut bool).cast(),
                );
                let _ = sys::ghostty_cell_get(
                    raw_cell,
                    sys::GHOSTTY_CELL_DATA_HAS_STYLING,
                    (&mut has_styling as *mut bool).cast(),
                );
            }

            let underlined = if has_styling {
                let mut style = sys::GhosttyStyle::default();
                let rc = unsafe { sys::ghostty_grid_ref_style(&grid_ref, &mut style) };
                rc == sys::GHOSTTY_SUCCESS
                    && (style.flags & sys::GHOSTTY_STYLE_UNDERLINE_MASK) != 0
            } else {
                false
            };

            let codepoint = if cp == 0 {
                ' '
            } else {
                char::from_u32(cp).unwrap_or(' ')
            };
            let wide_spacer = wide == sys::GHOSTTY_CELL_WIDE_SPACER_TAIL;

            // Preserve full multi-codepoint grapheme clusters (combining accents, ZWJ) when
            // present so file paths & URLs with decomposed Unicode stay intact (Audit P3-01).
            let grapheme = if cp != 0 && !wide_spacer {
                let mut stack_cps = [0u32; 8];
                let mut written: usize = 0;
                let mut rc = unsafe {
                    sys::ghostty_grid_ref_graphemes(
                        &grid_ref,
                        stack_cps.as_mut_ptr(),
                        stack_cps.len(),
                        &mut written,
                    )
                };
                if rc == sys::GHOSTTY_SUCCESS && written > 1 {
                    let s: String = stack_cps[..written.min(stack_cps.len())]
                        .iter()
                        .filter_map(|&v| char::from_u32(v))
                        .collect();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.into_boxed_str())
                    }
                } else if rc == sys::GHOSTTY_OUT_OF_SPACE && written > 1 {
                    let mut heap_cps = vec![0u32; written];
                    let mut heap_written: usize = 0;
                    rc = unsafe {
                        sys::ghostty_grid_ref_graphemes(
                            &grid_ref,
                            heap_cps.as_mut_ptr(),
                            heap_cps.len(),
                            &mut heap_written,
                        )
                    };
                    if rc == sys::GHOSTTY_SUCCESS && heap_written > 1 {
                        let s: String = heap_cps[..heap_written.min(heap_cps.len())]
                            .iter()
                            .filter_map(|&v| char::from_u32(v))
                            .collect();
                        if s.is_empty() {
                            None
                        } else {
                            Some(s.into_boxed_str())
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            out.push(ViewportCellInfo {
                codepoint,
                grapheme,
                col,
                wide_spacer,
                has_hyperlink,
                underlined,
            });
        }
        out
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

    pub fn format_primary_screen_replay(
        &self,
        max_scrollback_rows: usize,
    ) -> Result<Vec<u8>, VtError> {
        crate::formatter::format_primary_screen_replay(self, max_scrollback_rows)
    }

    fn viewport_point(pos: (u16, u16)) -> sys::GhosttyPoint {
        sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_VIEWPORT,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: pos.0,
                    y: pos.1 as u32,
                },
            },
        }
    }

    fn screen_point(pos: (u16, u32)) -> sys::GhosttyPoint {
        sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_SCREEN,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate { x: pos.0, y: pos.1 },
            },
        }
    }

    fn grid_ref_for_point(&self, point: sys::GhosttyPoint) -> Result<sys::GhosttyGridRef, VtError> {
        let mut grid_ref = sys::GhosttyGridRef::default();
        VtError::check(unsafe { sys::ghostty_terminal_grid_ref(self.raw, point, &mut grid_ref) })?;
        Ok(grid_ref)
    }

    fn screen_coord_from_grid_ref(&self, grid_ref: &sys::GhosttyGridRef) -> Option<(u16, u32)> {
        let mut coord = sys::GhosttyPointCoordinate::default();
        let rc = unsafe {
            sys::ghostty_terminal_point_from_grid_ref(
                self.raw,
                grid_ref,
                sys::GHOSTTY_POINT_TAG_SCREEN,
                &mut coord,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            Some((coord.x, coord.y))
        } else {
            None
        }
    }

    fn cell_wide_at_point(&self, point: sys::GhosttyPoint) -> Option<sys::GhosttyCellWide> {
        let grid_ref = self.grid_ref_for_point(point).ok()?;
        let mut raw_cell: sys::GhosttyCell = 0;
        if unsafe { sys::ghostty_grid_ref_cell(&grid_ref, &mut raw_cell) } != sys::GHOSTTY_SUCCESS {
            return None;
        }
        let mut wide: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
        if unsafe {
            sys::ghostty_cell_get(
                raw_cell,
                sys::GHOSTTY_CELL_DATA_WIDE,
                (&mut wide as *mut sys::GhosttyCellWide).cast(),
            )
        } != sys::GHOSTTY_SUCCESS
        {
            return None;
        }
        Some(wide)
    }

    fn wide_head_col(&self, col: u16, row: u16) -> u16 {
        if col > 0
            && self.cell_wide_at_point(Self::viewport_point((col, row)))
                == Some(sys::GHOSTTY_CELL_WIDE_SPACER_TAIL)
        {
            col - 1
        } else {
            col
        }
    }

    fn wide_tail_col(&self, col: u16, row: u16) -> u16 {
        if let Some(next_col) = col.checked_add(1)
            && self.cell_wide_at_point(Self::viewport_point((next_col, row)))
                == Some(sys::GHOSTTY_CELL_WIDE_SPACER_TAIL)
        {
            next_col
        } else {
            col
        }
    }

    fn wide_head_col_screen(&self, col: u16, row: u32) -> u16 {
        if col > 0
            && self.cell_wide_at_point(Self::screen_point((col, row)))
                == Some(sys::GHOSTTY_CELL_WIDE_SPACER_TAIL)
        {
            col - 1
        } else {
            col
        }
    }

    fn wide_tail_col_screen(&self, col: u16, row: u32) -> u16 {
        if let Some(next_col) = col.checked_add(1)
            && self.cell_wide_at_point(Self::screen_point((next_col, row)))
                == Some(sys::GHOSTTY_CELL_WIDE_SPACER_TAIL)
        {
            next_col
        } else {
            col
        }
    }

    /// Advances `pos` one logical cell to the right on the same screen row, skipping any
    /// wide-character spacer tail so cursor motion cannot stick on a wide glyph.
    pub fn step_screen_right(&self, pos: (u16, u32)) -> (u16, u32) {
        let max_col = self.size().0.max(1) - 1;
        let col = self.clamp_screen_col(pos.0, pos.1);
        let mut next = col.saturating_add(1).min(max_col);
        while next < max_col
            && self.cell_wide_at_point(Self::screen_point((next, pos.1)))
                == Some(sys::GHOSTTY_CELL_WIDE_SPACER_TAIL)
        {
            next += 1;
        }
        (self.clamp_screen_col(next, pos.1), pos.1)
    }

    fn snap_viewport_selection_endpoints(
        &self,
        a: (u16, u16),
        b: (u16, u16),
    ) -> ((u16, u16), (u16, u16)) {
        if (a.1, a.0) <= (b.1, b.0) {
            (
                (self.wide_head_col(a.0, a.1), a.1),
                (self.wide_tail_col(b.0, b.1), b.1),
            )
        } else {
            (
                (self.wide_tail_col(a.0, a.1), a.1),
                (self.wide_head_col(b.0, b.1), b.1),
            )
        }
    }

    fn snap_viewport_selection_endpoints_rect(
        &self,
        a: (u16, u16),
        b: (u16, u16),
    ) -> ((u16, u16), (u16, u16)) {
        if a.0 <= b.0 {
            (
                (self.wide_head_col(a.0, a.1), a.1),
                (self.wide_tail_col(b.0, b.1), b.1),
            )
        } else {
            (
                (self.wide_tail_col(a.0, a.1), a.1),
                (self.wide_head_col(b.0, b.1), b.1),
            )
        }
    }

    fn snap_screen_selection_endpoints(
        &self,
        a: (u16, u32),
        b: (u16, u32),
        rectangle: bool,
    ) -> ((u16, u32), (u16, u32)) {
        if rectangle {
            if a.0 <= b.0 {
                (
                    (self.wide_head_col_screen(a.0, a.1), a.1),
                    (self.wide_tail_col_screen(b.0, b.1), b.1),
                )
            } else {
                (
                    (self.wide_tail_col_screen(a.0, a.1), a.1),
                    (self.wide_head_col_screen(b.0, b.1), b.1),
                )
            }
        } else if (a.1, a.0) <= (b.1, b.0) {
            (
                (self.wide_head_col_screen(a.0, a.1), a.1),
                (self.wide_tail_col_screen(b.0, b.1), b.1),
            )
        } else {
            (
                (self.wide_tail_col_screen(a.0, a.1), a.1),
                (self.wide_head_col_screen(b.0, b.1), b.1),
            )
        }
    }

    fn set_tracked_anchor_point(&mut self, point: sys::GhosttyPoint) -> Result<(), VtError> {
        let is_alt = self.is_alt_screen();
        if let Some(anchor) = self.selection_anchor.as_mut() {
            let rc = unsafe { sys::ghostty_tracked_grid_ref_set(anchor.raw, self.raw, point) };
            if rc == sys::GHOSTTY_SUCCESS {
                anchor.is_alt_screen = is_alt;
                return Ok(());
            }
            self.selection_anchor = None;
        }
        let mut raw_ref: sys::GhosttyTrackedGridRef = ptr::null_mut();
        VtError::check(unsafe {
            sys::ghostty_terminal_grid_ref_track(self.raw, point, &mut raw_ref)
        })?;
        self.selection_anchor = Some(TrackedAnchor {
            raw: raw_ref,
            is_alt_screen: is_alt,
        });
        Ok(())
    }

    fn snapshot_active_anchor(&self) -> Option<sys::GhosttyGridRef> {
        let anchor = self.selection_anchor.as_ref()?;
        if anchor.is_alt_screen != self.is_alt_screen() {
            return None;
        }
        let mut grid_ref = sys::GhosttyGridRef::default();
        let rc = unsafe { sys::ghostty_tracked_grid_ref_snapshot(anchor.raw, &mut grid_ref) };
        if rc == sys::GHOSTTY_SUCCESS {
            Some(grid_ref)
        } else {
            None
        }
    }

    fn active_selection_raw(&self) -> Result<Option<sys::GhosttySelection>, VtError> {
        let mut sel = sys::GhosttySelection::default();
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SELECTION,
                (&mut sel as *mut sys::GhosttySelection).cast(),
            )
        };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        VtError::check(rc)?;
        Ok(Some(sel))
    }

    fn install_selection(&mut self, sel: sys::GhosttySelection) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SELECTION,
                (&sel as *const sys::GhosttySelection).cast(),
            )
        })
    }

    fn clear_visible_selection_only(&mut self) -> Result<(), VtError> {
        VtError::check(unsafe {
            sys::ghostty_terminal_set(self.raw, sys::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null())
        })
    }

    fn select_word_raw(
        &self,
        grid_ref: sys::GhosttyGridRef,
    ) -> Result<Option<sys::GhosttySelection>, VtError> {
        let opts = sys::GhosttyTerminalSelectWordOptions {
            size: std::mem::size_of::<sys::GhosttyTerminalSelectWordOptions>(),
            ref_: grid_ref,
            boundary_codepoints: ptr::null(),
            boundary_codepoints_len: 0,
        };
        let mut sel = sys::GhosttySelection::default();
        let rc = unsafe { sys::ghostty_terminal_select_word(self.raw, &opts, &mut sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        VtError::check(rc)?;
        Ok(Some(sel))
    }

    fn select_word_between_raw(
        &self,
        start: sys::GhosttyGridRef,
        end: sys::GhosttyGridRef,
    ) -> Result<Option<sys::GhosttySelection>, VtError> {
        let opts = sys::GhosttyTerminalSelectWordBetweenOptions {
            size: std::mem::size_of::<sys::GhosttyTerminalSelectWordBetweenOptions>(),
            start,
            end,
            boundary_codepoints: ptr::null(),
            boundary_codepoints_len: 0,
        };
        let mut sel = sys::GhosttySelection::default();
        let rc = unsafe { sys::ghostty_terminal_select_word_between(self.raw, &opts, &mut sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        VtError::check(rc)?;
        Ok(Some(sel))
    }

    fn select_line_raw(
        &self,
        grid_ref: sys::GhosttyGridRef,
    ) -> Result<Option<sys::GhosttySelection>, VtError> {
        // Non-null empty slice preserves leading indentation while skipping unwritten trailing
        // cells and returning NO_VALUE for completely blank rows (matching Ghostty's selectLine).
        let opts = sys::GhosttyTerminalSelectLineOptions {
            size: std::mem::size_of::<sys::GhosttyTerminalSelectLineOptions>(),
            ref_: grid_ref,
            whitespace: ptr::NonNull::<u32>::dangling().as_ptr(),
            whitespace_len: 0,
            semantic_prompt_boundary: true,
        };
        let mut sel = sys::GhosttySelection::default();
        let rc = unsafe { sys::ghostty_terminal_select_line(self.raw, &opts, &mut sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        VtError::check(rc)?;
        Ok(Some(sel))
    }

    fn select_line_or_physical_row_raw(
        &self,
        grid_ref: sys::GhosttyGridRef,
    ) -> Result<Option<sys::GhosttySelection>, VtError> {
        if let Some(sel) = self.select_line_raw(grid_ref)? {
            return Ok(Some(sel));
        }
        let Some((_, row_y)) = self.screen_coord_from_grid_ref(&grid_ref) else {
            return Ok(None);
        };
        let cols = self.size().0;
        if cols == 0 {
            return Ok(None);
        }
        let start = self.grid_ref_for_point(Self::screen_point((0, row_y)))?;
        let end = self.grid_ref_for_point(Self::screen_point((cols - 1, row_y)))?;
        Ok(Some(sys::GhosttySelection {
            start,
            end,
            rectangle: false,
        }))
    }

    /// Returns `true` if the active terminal screen currently has a live selection.
    pub fn has_selection(&self) -> bool {
        self.active_selection_raw().ok().flatten().is_some()
    }

    /// Returns `true` if the active terminal selection starts and ends on the exact same logical
    /// cell (including a single wide character spanning `[head, spacer_tail]`).
    pub fn active_selection_is_single_cell(&self) -> bool {
        let Ok(Some(sel)) = self.active_selection_raw() else {
            return false;
        };
        match (
            self.screen_coord_from_grid_ref(&sel.start),
            self.screen_coord_from_grid_ref(&sel.end),
        ) {
            (Some(a), Some(b)) => {
                a.1 == b.1
                    && self.wide_head_col_screen(a.0, a.1) == self.wide_head_col_screen(b.0, b.1)
            }
            _ => sel.start.node == sel.end.node && sel.start.x == sel.end.x && sel.start.y == sel.end.y,
        }
    }

    /// Starts a fresh selection gesture anchored at viewport cell `pos` (tracked across scrollback)
    /// and clears any existing visible selection.
    pub fn begin_selection_viewport(&mut self, pos: (u16, u16)) -> Result<(), VtError> {
        let snapped = (self.wide_head_col(pos.0, pos.1), pos.1);
        let p = Self::viewport_point(snapped);
        self.set_tracked_anchor_point(p)?;
        VtError::check(unsafe {
            sys::ghostty_terminal_set(self.raw, sys::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null())
        })
    }

    /// Updates an in-progress drag selection from the tracked anchor to viewport cell `pos`.
    /// Works seamlessly even when the tracked anchor has scrolled off-screen into scrollback.
    ///
    /// Returns `Ok(true)` if the terminal selection was updated, or `Ok(false)` if there is no
    /// valid anchor on the active screen or the pointer has not yet left the initial anchor cell.
    pub fn update_selection_drag_viewport(
        &mut self,
        pos: (u16, u16),
        rectangle: bool,
    ) -> Result<bool, VtError> {
        let Some(anchor_ref) = self.snapshot_active_anchor() else {
            return Ok(false);
        };
        let end_ref = self.grid_ref_for_point(Self::viewport_point(pos))?;
        let (Some(anchor_pt), Some(end_pt)) = (
            self.screen_coord_from_grid_ref(&anchor_ref),
            self.screen_coord_from_grid_ref(&end_ref),
        ) else {
            return Ok(false);
        };
        if !self.has_selection()
            && anchor_pt.1 == end_pt.1
            && self.wide_head_col_screen(anchor_pt.0, anchor_pt.1)
                == self.wide_head_col_screen(end_pt.0, end_pt.1)
        {
            return Ok(false);
        }
        let (snapped_start, snapped_end) =
            self.snap_screen_selection_endpoints(anchor_pt, end_pt, rectangle);
        let sel = sys::GhosttySelection {
            start: self.grid_ref_for_point(Self::screen_point(snapped_start))?,
            end: self.grid_ref_for_point(Self::screen_point(snapped_end))?,
            rectangle,
        };
        self.install_selection(sel)?;
        Ok(true)
    }

    /// Extends or shrinks the active selection (or a previous click anchor) to viewport cell `pos`
    /// on Shift+LeftClick, across arbitrary scrollback distance.
    ///
    /// - Clicking above/before the selection keeps the bottom endpoint fixed (extends upward).
    /// - Clicking below/after the selection keeps the top endpoint fixed (extends downward).
    /// - Clicking inside the selection moves the closer endpoint to `pos` (shrinks from that side).
    /// - Updates the tracked drag anchor to the chosen fixed endpoint so continuing to drag moves
    ///   the clicked endpoint smoothly.
    ///
    /// Returns `Ok(true)` if a selection was extended/shrunk or created from a prior click anchor,
    /// or `Ok(false)` if there was no active selection or valid distinct prior anchor.
    pub fn extend_selection_viewport(
        &mut self,
        pos: (u16, u16),
        rectangle: bool,
    ) -> Result<bool, VtError> {
        let click_pt = {
            let click_ref = self.grid_ref_for_point(Self::viewport_point(pos))?;
            let Some(pt) = self.screen_coord_from_grid_ref(&click_ref) else {
                return Ok(false);
            };
            pt
        };

        if let Some(cur_sel) = self.active_selection_raw()? {
            let (Some(start_pt), Some(end_pt)) = (
                self.screen_coord_from_grid_ref(&cur_sel.start),
                self.screen_coord_from_grid_ref(&cur_sel.end),
            ) else {
                return Ok(false);
            };
            let cols = self.size().0;
            let anchor_pt = choose_shift_click_anchor(start_pt, end_pt, click_pt, cols);
            let rect = cur_sel.rectangle || rectangle;
            let (snapped_anchor, snapped_click) =
                self.snap_screen_selection_endpoints(anchor_pt, click_pt, rect);
            self.set_tracked_anchor_point(Self::screen_point(snapped_anchor))?;
            let Some(anchor_ref) = self.snapshot_active_anchor() else {
                return Ok(false);
            };
            let click_ref = self.grid_ref_for_point(Self::screen_point(snapped_click))?;
            self.install_selection(sys::GhosttySelection {
                start: anchor_ref,
                end: click_ref,
                rectangle: rect,
            })?;
            return Ok(true);
        }

        let Some(anchor_ref) = self.snapshot_active_anchor() else {
            return Ok(false);
        };
        let Some(anchor_pt) = self.screen_coord_from_grid_ref(&anchor_ref) else {
            return Ok(false);
        };
        if anchor_pt.1 == click_pt.1
            && self.wide_head_col_screen(anchor_pt.0, anchor_pt.1)
                == self.wide_head_col_screen(click_pt.0, click_pt.1)
        {
            return Ok(false);
        }
        let (snapped_anchor, snapped_click) =
            self.snap_screen_selection_endpoints(anchor_pt, click_pt, rectangle);
        let start_ref = self.grid_ref_for_point(Self::screen_point(snapped_anchor))?;
        let click_ref = self.grid_ref_for_point(Self::screen_point(snapped_click))?;
        self.install_selection(sys::GhosttySelection {
            start: start_ref,
            end: click_ref,
            rectangle,
        })?;
        Ok(true)
    }

    /// Updates an in-progress drag selection from the tracked anchor to viewport cell `pos`
    /// using the specified [`SelectionGranularity`] (`Cell`, `Word`, or `Line`).
    /// Works seamlessly even when the tracked anchor has scrolled off-screen into scrollback.
    pub fn update_selection_drag_viewport_with_granularity(
        &mut self,
        pos: (u16, u16),
        rectangle: bool,
        granularity: SelectionGranularity,
    ) -> Result<bool, VtError> {
        match granularity {
            SelectionGranularity::Cell => self.update_selection_drag_viewport(pos, rectangle),
            SelectionGranularity::Word => {
                let Some(anchor_ref) = self.snapshot_active_anchor() else {
                    return Ok(false);
                };
                let drag_ref = self.grid_ref_for_point(Self::viewport_point(pos))?;
                let (Some(anchor_pt), Some(drag_pt)) = (
                    self.screen_coord_from_grid_ref(&anchor_ref),
                    self.screen_coord_from_grid_ref(&drag_ref),
                ) else {
                    return Ok(false);
                };
                if anchor_pt == drag_pt && self.has_selection() {
                    return Ok(false);
                }
                let Some(word_start) = self.select_word_between_raw(anchor_ref, drag_ref)? else {
                    return Ok(false);
                };
                let Some(word_current) = self.select_word_between_raw(drag_ref, anchor_ref)? else {
                    return Ok(false);
                };
                let drag_before = (drag_pt.1, drag_pt.0) < (anchor_pt.1, anchor_pt.0);
                let sel = if drag_before {
                    sys::GhosttySelection {
                        start: word_current.start,
                        end: word_start.end,
                        rectangle: false,
                    }
                } else {
                    sys::GhosttySelection {
                        start: word_start.start,
                        end: word_current.end,
                        rectangle: false,
                    }
                };
                self.install_selection(sel)?;
                Ok(true)
            }
            SelectionGranularity::Line => {
                let Some(anchor_ref) = self.snapshot_active_anchor() else {
                    return Ok(false);
                };
                let drag_ref = self.grid_ref_for_point(Self::viewport_point(pos))?;
                let (Some(anchor_pt), Some(drag_pt)) = (
                    self.screen_coord_from_grid_ref(&anchor_ref),
                    self.screen_coord_from_grid_ref(&drag_ref),
                ) else {
                    return Ok(false);
                };
                if anchor_pt == drag_pt && self.has_selection() {
                    return Ok(false);
                }
                let Some(anchor_line) = self.select_line_or_physical_row_raw(anchor_ref)? else {
                    return Ok(false);
                };
                let Some(drag_line) = self.select_line_or_physical_row_raw(drag_ref)? else {
                    return Ok(false);
                };
                let drag_before = (drag_pt.1, drag_pt.0) < (anchor_pt.1, anchor_pt.0);
                let sel = if drag_before {
                    sys::GhosttySelection {
                        start: drag_line.start,
                        end: anchor_line.end,
                        rectangle: false,
                    }
                } else {
                    sys::GhosttySelection {
                        start: anchor_line.start,
                        end: drag_line.end,
                        rectangle: false,
                    }
                };
                self.install_selection(sel)?;
                Ok(true)
            }
        }
    }

    /// Selects the word under viewport cell `pos` using Ghostty's word-boundary rules
    /// (spanning soft-wrapped lines and wide CJK/emoji cells) and tracks `pos` as the
    /// gesture anchor for word-granular dragging.
    ///
    /// Returns `Ok(true)` if a word was selected, or `Ok(false)` if `pos` is an unwritten
    /// empty cell (in which case any previous visible selection is cleared while keeping
    /// the anchor tracked).
    fn cell_utf8_at_screen(&self, pos: (u16, u32)) -> Option<(String, bool)> {
        let grid_ref = self.grid_ref_for_point(Self::screen_point(pos)).ok()?;
        let mut raw_cell: sys::GhosttyCell = 0;
        if unsafe { sys::ghostty_grid_ref_cell(&grid_ref, &mut raw_cell) } != sys::GHOSTTY_SUCCESS {
            return None;
        }
        let mut wide: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
        let _ = unsafe {
            sys::ghostty_cell_get(
                raw_cell,
                sys::GHOSTTY_CELL_DATA_WIDE,
                (&mut wide as *mut sys::GhosttyCellWide).cast(),
            )
        };
        if wide == sys::GHOSTTY_CELL_WIDE_SPACER_TAIL || wide == sys::GHOSTTY_CELL_WIDE_SPACER_HEAD {
            return Some((String::new(), true));
        }
        let mut cps = [0u32; 8];
        let mut len: usize = 0;
        let rc = unsafe {
            sys::ghostty_grid_ref_graphemes(&grid_ref, cps.as_mut_ptr(), cps.len(), &mut len)
        };
        let s = if rc == sys::GHOSTTY_SUCCESS && len > 0 {
            cps[..len]
                .iter()
                .filter_map(|&cp| char::from_u32(cp))
                .collect::<String>()
        } else if rc == sys::GHOSTTY_OUT_OF_SPACE && len > 0 {
            let mut heap = vec![0u32; len];
            let mut len2 = 0usize;
            if unsafe {
                sys::ghostty_grid_ref_graphemes(&grid_ref, heap.as_mut_ptr(), heap.len(), &mut len2)
            } == sys::GHOSTTY_SUCCESS
            {
                heap[..len2]
                    .iter()
                    .filter_map(|&cp| char::from_u32(cp))
                    .collect::<String>()
            } else {
                String::new()
            }
        } else {
            " ".to_string()
        };
        let out = if s.is_empty() || s == "\0" {
            " ".to_string()
        } else {
            s
        };
        Some((out, false))
    }

    fn screen_row_wraps(&self, row_y: u32) -> bool {
        let Ok(grid_ref) = self.grid_ref_for_point(Self::screen_point((0, row_y))) else {
            return false;
        };
        let mut row: sys::GhosttyRow = 0;
        if unsafe { sys::ghostty_grid_ref_row(&grid_ref, &mut row) } != sys::GHOSTTY_SUCCESS {
            return false;
        }
        let mut wrap = false;
        let _ = unsafe {
            sys::ghostty_row_get(
                row,
                sys::GHOSTTY_ROW_DATA_WRAP,
                (&mut wrap as *mut bool).cast(),
            )
        };
        wrap
    }

    /// Extracts all logical (soft-wrap-unwrapped) lines of the current screen without crossing
    /// hard newlines. Matches are later mapped to screen columns via [`Self::map_logical_line_ranges`].
    ///
    /// Intentionally does **not** strip TUI box borders (`|`, `│`, `>`): full-scrollback search
    /// must preserve literal pipe and box-drawing characters in Markdown/SQL tables and shell
    /// pipelines. Viewport-only TUI border heuristics live solely in `dorat-client`.
    pub fn logical_lines(&self) -> Vec<LogicalLine> {
        let cols = self.size().0;
        let total = self.total_rows() as u32;
        if cols == 0 || total == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cur_start = 0u32;
        let mut cur_text = String::new();
        for row_y in 0..total {
            for col in 0..cols {
                if let Some((s, is_spacer)) = self.cell_utf8_at_screen((col, row_y))
                    && !is_spacer
                {
                    cur_text.push_str(&s);
                }
            }
            let wraps = row_y + 1 < total && self.screen_row_wraps(row_y);
            if !wraps {
                let trimmed_len = cur_text.trim_end_matches(' ').len();
                cur_text.truncate(trimmed_len);
                out.push(LogicalLine {
                    start_row: cur_start,
                    end_row: row_y,
                    text: std::mem::take(&mut cur_text),
                });
                cur_start = row_y + 1;
            }
        }
        out
    }

    /// Maps sorted, non-overlapping, non-empty UTF-8 byte ranges inside one logical line
    /// (`start_row..=end_row`) to inclusive screen coordinates `((start_col, start_row), (end_col, end_row))`
    /// in a single linear pass.
    pub fn map_logical_line_ranges(
        &self,
        start_row: u32,
        end_row: u32,
        ranges: &[(usize, usize)],
    ) -> Vec<Option<ScreenRange>> {
        let mut out = vec![None; ranges.len()];
        if ranges.is_empty() {
            return out;
        }
        let cols = self.size().0;
        let mut offset = 0usize;
        let mut r_idx = 0usize;
        let mut match_start: Option<(u16, u32)> = None;
        for row_y in start_row..=end_row {
            for col in 0..cols {
                let Some((s, is_spacer)) = self.cell_utf8_at_screen((col, row_y)) else {
                    continue;
                };
                if is_spacer {
                    continue;
                }
                let next_offset = offset + s.len();
                while r_idx < ranges.len() {
                    let (b_start, b_end) = ranges[r_idx];
                    if b_end <= b_start {
                        r_idx += 1;
                        match_start = None;
                        continue;
                    }
                    if match_start.is_none() && next_offset > b_start {
                        match_start = Some((col, row_y));
                    }
                    if next_offset >= b_end {
                        let end_pos = (self.wide_tail_col_screen(col, row_y), row_y);
                        out[r_idx] = match_start.map(|st| (st, end_pos));
                        r_idx += 1;
                        match_start = None;
                        continue;
                    }
                    break;
                }
                if r_idx >= ranges.len() {
                    return out;
                }
                offset = next_offset;
            }
        }
        out
    }

    /// Returns the terminal's active cursor position in screen coordinates `(col, screen_y)`.
    pub fn cursor_screen_pos(&self) -> (u16, u32) {
        let (x, y) = self.cursor_position();
        (x, self.scrollback_rows().saturating_add(usize::from(y)) as u32)
    }

    fn track_anchor(&self, pos: (u16, u32)) -> Option<TrackedAnchor> {
        let mut tracked: sys::GhosttyTrackedGridRef = ptr::null_mut();
        let rc = unsafe {
            sys::ghostty_terminal_grid_ref_track(self.raw, Self::screen_point(pos), &mut tracked)
        };
        if rc == sys::GHOSTTY_SUCCESS && !tracked.is_null() {
            Some(TrackedAnchor {
                raw: tracked,
                is_alt_screen: self.is_alt_screen(),
            })
        } else {
            None
        }
    }

    fn resolve_anchor_screen(&self, anchor: &TrackedAnchor) -> Option<(u16, u32)> {
        if anchor.raw.is_null() || anchor.is_alt_screen != self.is_alt_screen() {
            return None;
        }
        let mut coord = sys::GhosttyPointCoordinate::default();
        let rc = unsafe {
            sys::ghostty_tracked_grid_ref_point(
                anchor.raw,
                sys::GHOSTTY_POINT_TAG_SCREEN,
                &mut coord,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            Some((coord.x, coord.y))
        } else {
            None
        }
    }

    /// Tracks screen coordinate `pos = (col, screen_y)` on the active screen (primary or alt).
    pub fn track_screen_anchor(&mut self, pos: (u16, u32)) -> Option<AnchorId> {
        let anchor = self.track_anchor(pos)?;
        let generation = self.next_anchor_gen;
        self.next_anchor_gen = self.next_anchor_gen.wrapping_add(1).max(1);
        if let Some(slot_idx) = self.anchors.iter().position(|s| s.anchor.is_none()) {
            self.anchors[slot_idx] = AnchorSlot {
                generation,
                anchor: Some(anchor),
            };
            Some(AnchorId {
                slot: slot_idx,
                generation,
            })
        } else {
            let slot_idx = self.anchors.len();
            self.anchors.push(AnchorSlot {
                generation,
                anchor: Some(anchor),
            });
            Some(AnchorId {
                slot: slot_idx,
                generation,
            })
        }
    }

    /// Updates an existing `AnchorId` in place without allocating a new slot.
    /// Returns `false` if `id` is invalid/untracked or the underlying anchor cannot be tracked.
    pub fn update_screen_anchor(&mut self, id: AnchorId, pos: (u16, u32)) -> bool {
        if self
            .anchors
            .get(id.slot)
            .is_none_or(|s| s.generation != id.generation || s.anchor.is_none())
        {
            return false;
        }
        let Some(anchor) = self.track_anchor(pos) else {
            return false;
        };
        self.anchors[id.slot].anchor = Some(anchor);
        true
    }

    /// Resolves `id` to its current screen coordinate `(col, screen_y)`, or `None` if freed,
    /// from the opposite screen (primary vs alt), or evicted beyond scrollback limits.
    pub fn resolve_screen_anchor(&self, id: AnchorId) -> Option<(u16, u32)> {
        let slot = self.anchors.get(id.slot)?;
        if slot.generation != id.generation {
            return None;
        }
        let anchor = slot.anchor.as_ref()?;
        self.resolve_anchor_screen(anchor)
    }

    /// Immediately frees a tracked anchor and returns its slot for reuse.
    pub fn untrack_anchor(&mut self, id: AnchorId) {
        if let Some(slot) = self.anchors.get_mut(id.slot)
            && slot.generation == id.generation
        {
            slot.anchor = None;
        }
    }

    /// Releases all tracked anchors.
    pub fn clear_anchors(&mut self) {
        self.anchors.clear();
    }

    /// Selects all selectable content of the current screen (primary includes scrollback;
    /// alternate screen covers visible rows only). Text extraction remains lazy until `Copy`.
    pub fn select_all(&mut self) -> Result<bool, VtError> {
        let mut sel = sys::GhosttySelection::default();
        let rc = unsafe { sys::ghostty_terminal_select_all(self.raw, &mut sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            self.clear_visible_selection_only()?;
            return Ok(false);
        }
        VtError::check(rc)?;
        self.install_selection(sel)?;
        Ok(true)
    }

    /// Clamps `col` to `0..cols` and snaps wide spacer tails left in screen coordinates.
    pub fn clamp_screen_col(&self, col: u16, screen_y: u32) -> u16 {
        let cols = self.size().0.max(1);
        let c = col.min(cols - 1);
        self.wide_head_col_screen(c, screen_y)
    }

    /// Installs a character selection directly in screen coordinates without `selection_adjust`,
    /// preserving blank rows and snapping wide characters.
    pub fn set_selection_screen(&mut self, a: (u16, u32), b: (u16, u32)) -> Result<(), VtError> {
        let (snapped_a, snapped_b) = self.snap_screen_selection_endpoints(a, b, false);
        let sel = sys::GhosttySelection {
            start: self.grid_ref_for_point(Self::screen_point(snapped_a))?,
            end: self.grid_ref_for_point(Self::screen_point(snapped_b))?,
            rectangle: false,
        };
        self.install_selection(sel)
    }

    /// Installs a full-row line selection in screen coordinates covering `row_a..=row_b`.
    pub fn set_line_selection_screen(&mut self, row_a: u32, row_b: u32) -> Result<(), VtError> {
        let (top, bot) = (row_a.min(row_b), row_a.max(row_b));
        let max_col = self.size().0.saturating_sub(1);
        self.set_selection_screen((0, top), (max_col, bot))
    }

    fn word_span_at_screen(&self, pos: (u16, u32)) -> Option<((u16, u32), (u16, u32))> {
        let grid_ref = self.grid_ref_for_point(Self::screen_point(pos)).ok()?;
        let sel = self.select_word_raw(grid_ref).ok()??;
        let start = self.screen_coord_from_grid_ref(&sel.start)?;
        let end = self.screen_coord_from_grid_ref(&sel.end)?;
        Some((start, end))
    }

    fn is_non_whitespace_word_cell(&self, pos: (u16, u32)) -> Option<((u16, u32), (u16, u32))> {
        let span = self.word_span_at_screen(pos)?;
        let grid_ref = self.grid_ref_for_point(Self::screen_point(pos)).ok()?;
        let mut raw_cell: sys::GhosttyCell = 0;
        if unsafe { sys::ghostty_grid_ref_cell(&grid_ref, &mut raw_cell) } != sys::GHOSTTY_SUCCESS {
            return None;
        }
        let mut cp: u32 = 0;
        let rc = unsafe {
            sys::ghostty_cell_get(
                raw_cell,
                sys::GHOSTTY_CELL_DATA_CODEPOINT,
                (&mut cp as *mut u32).cast(),
            )
        };
        if rc != sys::GHOSTTY_SUCCESS || cp == 0 || cp == b' ' as u32 || cp == b'\t' as u32 {
            return None;
        }
        Some(span)
    }

    fn next_screen_cell(&self, pos: (u16, u32)) -> Option<(u16, u32)> {
        let cols = self.size().0.max(1);
        let max_row = self.total_rows().saturating_sub(1) as u32;
        if pos.0 + 1 < cols {
            Some((pos.0 + 1, pos.1))
        } else if pos.1 < max_row {
            Some((0, pos.1 + 1))
        } else {
            None
        }
    }

    fn prev_screen_cell(&self, pos: (u16, u32)) -> Option<(u16, u32)> {
        let cols = self.size().0.max(1);
        if pos.0 > 0 {
            Some((pos.0 - 1, pos.1))
        } else if pos.1 > 0 {
            Some((cols - 1, pos.1 - 1))
        } else {
            None
        }
    }

    /// Moves forward to the start of the next word (`w`), matching double-click word boundaries.
    pub fn move_word_next_start(&self, pos: (u16, u32)) -> (u16, u32) {
        let max_col = self.size().0.saturating_sub(1);
        let max_row = self.total_rows().saturating_sub(1) as u32;
        let mut cur = if let Some((_, end)) = self.is_non_whitespace_word_cell(pos) {
            match self.next_screen_cell(end) {
                Some(n) => n,
                None => return (self.wide_head_col_screen(max_col, max_row), max_row),
            }
        } else {
            pos
        };
        loop {
            if let Some((start, _)) = self.is_non_whitespace_word_cell(cur) {
                return (self.wide_head_col_screen(start.0, start.1), start.1);
            }
            match self.next_screen_cell(cur) {
                Some(n) => cur = n,
                None => return (self.wide_head_col_screen(max_col, max_row), max_row),
            }
        }
    }

    /// Moves backward to the start of the previous word (`b`), matching double-click word boundaries.
    pub fn move_word_prev_start(&self, pos: (u16, u32)) -> (u16, u32) {
        let mut cur = match self.prev_screen_cell(pos) {
            Some(p) => p,
            None => return (0, 0),
        };
        loop {
            if let Some((start, _)) = self.is_non_whitespace_word_cell(cur) {
                return (self.wide_head_col_screen(start.0, start.1), start.1);
            }
            match self.prev_screen_cell(cur) {
                Some(p) => cur = p,
                None => return (0, 0),
            }
        }
    }

    /// Moves forward to the end of the current or next word (`e`), matching double-click word boundaries.
    pub fn move_word_end(&self, pos: (u16, u32)) -> (u16, u32) {
        let max_col = self.size().0.saturating_sub(1);
        let max_row = self.total_rows().saturating_sub(1) as u32;
        let mut cur = match self.next_screen_cell(pos) {
            Some(n) => n,
            None => return (self.wide_head_col_screen(max_col, max_row), max_row),
        };
        loop {
            if let Some((_, end)) = self.is_non_whitespace_word_cell(cur) {
                return (self.wide_head_col_screen(end.0, end.1), end.1);
            }
            match self.next_screen_cell(cur) {
                Some(n) => cur = n,
                None => return (self.wide_head_col_screen(max_col, max_row), max_row),
            }
        }
    }

    pub fn select_word_viewport(&mut self, pos: (u16, u16)) -> Result<bool, VtError> {
        let p = Self::viewport_point(pos);
        self.set_tracked_anchor_point(p)?;
        let grid_ref = self.grid_ref_for_point(p)?;
        match self.select_word_raw(grid_ref)? {
            Some(sel) => {
                self.install_selection(sel)?;
                Ok(true)
            }
            None => {
                self.clear_visible_selection_only()?;
                Ok(false)
            }
        }
    }

    /// Selects the logical (soft-wrapped) line under viewport cell `pos` using Ghostty's
    /// line-selection semantics (preserving leading indentation and respecting OSC 133
    /// semantic prompt boundaries) and tracks `pos` as the gesture anchor.
    pub fn select_line_viewport(&mut self, pos: (u16, u16)) -> Result<bool, VtError> {
        let p = Self::viewport_point(pos);
        self.set_tracked_anchor_point(p)?;
        let grid_ref = self.grid_ref_for_point(p)?;
        match self.select_line_raw(grid_ref)? {
            Some(sel) => {
                self.install_selection(sel)?;
                Ok(true)
            }
            None => {
                self.clear_visible_selection_only()?;
                Ok(false)
            }
        }
    }

    /// Installs an explicit viewport selection range (`start..=end`) while tracking a separate
    /// pointer `anchor` cell (for example, double-clicking a URL selects the full URL span
    /// while anchoring subsequent drag expansion at the clicked cell).
    pub fn select_viewport_range_with_anchor(
        &mut self,
        start: (u16, u16),
        end: (u16, u16),
        anchor: (u16, u16),
        rectangle: bool,
    ) -> Result<(), VtError> {
        let (snapped_start, snapped_end) = if rectangle {
            self.snap_viewport_selection_endpoints_rect(start, end)
        } else {
            self.snap_viewport_selection_endpoints(start, end)
        };
        let snapped_anchor = (self.wide_head_col(anchor.0, anchor.1), anchor.1);
        let p_start = Self::viewport_point(snapped_start);
        let p_end = Self::viewport_point(snapped_end);
        let p_anchor = Self::viewport_point(snapped_anchor);
        self.set_tracked_anchor_point(p_anchor)?;
        let sel = sys::GhosttySelection {
            start: self.grid_ref_for_point(p_start)?,
            end: self.grid_ref_for_point(p_end)?,
            rectangle,
        };
        self.install_selection(sel)
    }

    pub fn set_selection_viewport(
        &mut self,
        start: (u16, u16),
        end: (u16, u16),
        rectangle: bool,
    ) -> Result<(), VtError> {
        let (snapped_start, snapped_end) = if rectangle {
            self.snap_viewport_selection_endpoints_rect(start, end)
        } else {
            self.snap_viewport_selection_endpoints(start, end)
        };
        let p_start = Self::viewport_point(snapped_start);
        let p_end = Self::viewport_point(snapped_end);
        self.set_tracked_anchor_point(p_start)?;
        let sel = sys::GhosttySelection {
            start: self.grid_ref_for_point(p_start)?,
            end: self.grid_ref_for_point(p_end)?,
            rectangle,
        };
        self.install_selection(sel)
    }

    pub fn clear_selection(&mut self) -> Result<(), VtError> {
        self.selection_anchor = None;
        VtError::check(unsafe {
            sys::ghostty_terminal_set(self.raw, sys::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null())
        })
    }

    /// Clears any remembered click-to-anchor position without disturbing an active selection.
    pub fn clear_selection_anchor(&mut self) {
        self.selection_anchor = None;
    }

    /// Extracts unwrapped, right-trimmed plain text of the terminal's currently active tracked
    /// selection (spanning scrollback and/or active viewport regardless of current scroll offset).
    pub fn extract_active_selection_text(&self) -> Result<Option<String>, VtError> {
        let Some(sel) = self.active_selection_raw()? else {
            return Ok(None);
        };
        let text = crate::formatter::format_plain_selection_ref(self, sel)?;
        Ok(Some(text))
    }

    pub fn extract_selection_text(&self, start: (u16, u16), end: (u16, u16)) -> Result<String, VtError> {
        let (snapped_start, snapped_end) = self.snap_viewport_selection_endpoints(start, end);
        crate::formatter::format_plain_viewport_selection(self, snapped_start, snapped_end)
    }

    /// Extracts unwrapped, right-trimmed plain text of the live active screen area
    /// (`GHOSTTY_POINT_TAG_ACTIVE`), normalized to `\n` line endings and unaffected by
    /// viewport scrollback offset.
    pub fn viewport_plain_text(&self) -> Result<String, VtError> {
        crate::formatter::format_plain_active_screen(self)
    }

    /// Extracts plain text on active row `cy` strictly before column `cx` (`0..cx`),
    /// preserving trailing spaces and excluding right-side text such as `RPROMPT`.
    pub fn active_row_prefix_text(&self, cx: u16, cy: u16) -> Result<String, VtError> {
        crate::formatter::format_plain_active_row_prefix(self, cx, cy)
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

const MAX_STATUS_TEXT_BYTES: usize = 512;

fn is_disallowed_status_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Sanitizes untrusted OSC 7501 text: strips ASCII/C1 control characters and Unicode BiDi
/// directional override/isolate controls, and caps UTF-8 output length at 512 bytes.
fn sanitize_untrusted_status_text(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let bounded = &raw[..raw.len().min(MAX_STATUS_TEXT_BYTES * 8)];
    let decoded = String::from_utf8_lossy(bounded);
    let mut out = String::with_capacity(decoded.len().min(MAX_STATUS_TEXT_BYTES));
    for c in decoded.chars() {
        if is_disallowed_status_char(c) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_STATUS_TEXT_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

unsafe fn copy_ghostty_status_string(gs: sys::GhosttyString) -> String {
    if gs.ptr.is_null() || gs.len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(gs.ptr, gs.len) };
    sanitize_untrusted_status_text(bytes)
}

unsafe extern "C" fn on_program_status(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const sys::GhosttyTerminalProgramStatus,
) {
    if userdata.is_null() || report.is_null() {
        return;
    }
    let r = unsafe { &*report };
    let state = match r.state {
        sys::GHOSTTY_PROGRAM_STATUS_STATE_IDLE => ProgramStatusState::Idle,
        sys::GHOSTTY_PROGRAM_STATUS_STATE_WORKING => ProgramStatusState::Working,
        sys::GHOSTTY_PROGRAM_STATUS_STATE_DONE => ProgramStatusState::Done,
        sys::GHOSTTY_PROGRAM_STATUS_STATE_BLOCKED => ProgramStatusState::Blocked,
        sys::GHOSTTY_PROGRAM_STATUS_STATE_ERROR => ProgramStatusState::Error,
        sys::GHOSTTY_PROGRAM_STATUS_STATE_CLEAR => ProgramStatusState::Clear,
        _ => return,
    };
    let kind = match r.kind {
        sys::GHOSTTY_PROGRAM_STATUS_KIND_PERMISSION => ProgramStatusKind::Permission,
        sys::GHOSTTY_PROGRAM_STATUS_KIND_QUESTION => ProgramStatusKind::Question,
        sys::GHOSTTY_PROGRAM_STATUS_KIND_AUTH => ProgramStatusKind::Auth,
        _ => ProgramStatusKind::None,
    };
    let progress = if (0..=100).contains(&r.progress) {
        Some(r.progress as u8)
    } else {
        None
    };
    let id = unsafe { copy_ghostty_status_string(r.id) };
    let app = unsafe { copy_ghostty_status_string(r.app) };
    let title = unsafe { copy_ghostty_status_string(r.title) };
    let message = unsafe { copy_ghostty_status_string(r.message) };

    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::ProgramStatus(ProgramStatusReport {
        state,
        kind,
        progress,
        id,
        app,
        title,
        message,
    }));
}

unsafe extern "C" fn on_semantic_prompt(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    event: *const sys::GhosttyTerminalSemanticPrompt,
) {
    if userdata.is_null() || event.is_null() {
        return;
    }
    let ev = unsafe { &*event };
    let kind = match ev.kind {
        sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_START => SemanticPromptKind::PromptStart,
        sys::GHOSTTY_SEMANTIC_PROMPT_INPUT_START => SemanticPromptKind::InputStart,
        sys::GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START => SemanticPromptKind::OutputStart,
        sys::GHOSTTY_SEMANTIC_PROMPT_COMMAND_END => SemanticPromptKind::CommandEnd,
        _ => return,
    };
    let prompt_kind = match ev.prompt_kind {
        sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_RIGHT => SemanticPromptPromptKind::Right,
        sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_CONTINUATION => SemanticPromptPromptKind::Continuation,
        sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_SECONDARY => SemanticPromptPromptKind::Secondary,
        _ => SemanticPromptPromptKind::Primary,
    };
    let exit_code = if ev.has_exit_code {
        Some(ev.exit_code)
    } else {
        None
    };

    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::SemanticPrompt(SemanticPromptEvent {
        kind,
        prompt_kind,
        exit_code,
    }));
}

unsafe extern "C" fn on_progress_report(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const sys::GhosttyTerminalProgressReport,
) {
    if userdata.is_null() || report.is_null() {
        return;
    }
    let r = unsafe { &*report };
    let state = match r.state {
        sys::GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => ProgressReportState::Remove,
        sys::GHOSTTY_TERMINAL_PROGRESS_STATE_SET => ProgressReportState::Set,
        sys::GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => ProgressReportState::Error,
        sys::GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => ProgressReportState::Indeterminate,
        sys::GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => ProgressReportState::Pause,
        _ => return,
    };
    let progress = if (0..=100).contains(&r.progress) {
        Some(r.progress as u8)
    } else {
        None
    };

    let st = unsafe { &mut *userdata.cast::<CallbackState>() };
    st.emit(TerminalEvent::ProgressReport { state, progress });
}

/// Chooses which endpoint of an existing selection `(start, end)` stays fixed as the
/// anchor when the user Shift+LeftClicks at `click` (all in `GHOSTTY_POINT_TAG_SCREEN`
/// `(col, row)` coordinates).
///
/// - Clicking before/above the selection keeps the bottom endpoint fixed (extends up).
/// - Clicking after/below the selection keeps the top endpoint fixed (extends down).
/// - Clicking inside moves the closer endpoint to `click` (shrinks from that side),
///   breaking exact-midpoint ties by keeping the existing logical `start`.
fn choose_shift_click_anchor(
    start: (u16, u32),
    end: (u16, u32),
    click: (u16, u32),
    cols: u16,
) -> (u16, u32) {
    let key = |p: (u16, u32)| (p.1, p.0);
    let (top, bot, was_forward) = if key(start) <= key(end) {
        (start, end, true)
    } else {
        (end, start, false)
    };

    if key(click) < key(top) {
        bot
    } else if key(click) > key(bot) {
        top
    } else {
        let stride = u64::from(cols.max(1));
        let lin = |p: (u16, u32)| u64::from(p.1) * stride + u64::from(p.0);
        let dist_top = lin(click).saturating_sub(lin(top));
        let dist_bot = lin(bot).saturating_sub(lin(click));
        match dist_top.cmp(&dist_bot) {
            std::cmp::Ordering::Less => bot,
            std::cmp::Ordering::Greater => top,
            std::cmp::Ordering::Equal => {
                if was_forward {
                    top
                } else {
                    bot
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_STATUS_TEXT_BYTES, choose_shift_click_anchor, sanitize_untrusted_status_text};

    #[test]
    fn choose_shift_click_anchor_extends_and_shrinks_both_sides() {
        // Forward selection spanning lines 10..200 on 80-col screen.
        let start = (5, 10);
        let end = (20, 200);
        assert_eq!(choose_shift_click_anchor(start, end, (0, 250), 80), start);
        assert_eq!(choose_shift_click_anchor(start, end, (3, 2), 80), end);
        assert_eq!(choose_shift_click_anchor(start, end, (10, 180), 80), start);
        assert_eq!(choose_shift_click_anchor(start, end, (10, 30), 80), end);

        // Reverse selection behaves identically for outside/nearer shrink and preserves logical start on exact midpoint.
        assert_eq!(choose_shift_click_anchor((20, 5), (10, 5), (15, 5), 80), (20, 5));
        assert_eq!(choose_shift_click_anchor((10, 5), (20, 5), (15, 5), 80), (10, 5));
    }

    #[test]
    fn sanitize_strips_controls_bidi_and_caps_utf8_bytes() {
        let raw = "a\x00\x07\x1b\x7fb\u{0085}\u{009B}c\u{200E}\u{200F}\u{202A}\u{202E}\u{2066}\u{2069}d";
        assert_eq!(sanitize_untrusted_status_text(raw.as_bytes()), "abcd");

        // 3-byte UTF-8 characters must never split mid-codepoint at 512 bytes.
        let cjk = "中".repeat(200);
        let capped = sanitize_untrusted_status_text(cjk.as_bytes());
        assert_eq!(capped.len(), (MAX_STATUS_TEXT_BYTES / 3) * 3);
        assert!(capped.len() <= MAX_STATUS_TEXT_BYTES);
    }
}
