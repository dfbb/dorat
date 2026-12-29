pub mod formatter;
pub mod input;
pub mod render;
pub mod snapshot;
pub mod terminal;

pub use formatter::{
    format_plain_active_row_prefix, format_plain_active_screen, format_primary_screen_replay,
    format_vt_replay,
};
pub use input::{
    KeyAction, KeyEncoder, KeyInput, Mods, MouseAction, MouseButton, MouseEncoder, MouseInput,
    OptionAsAlt, color_contrast, color_luminance, default_palette_256, encode_color_scheme_report,
    encode_focus, encode_paste,
};
pub use render::{
    CellFlags, CursorRenderState, CursorStyle, RenderCell, RenderDirty, RenderFrame, RenderRow,
    RenderState, UnderlineStyle,
};
pub use snapshot::{FramedSnapshot, SnapshotError, SnapshotRestore};
pub use terminal::{
    AnchorId, LogicalLine, ProgramStatusKind, ProgramStatusReport, ProgramStatusState,
    ProgressReportState, RowWrapFlags, SelectionGranularity, SemanticPromptEvent,
    SemanticPromptKind, SemanticPromptPromptKind, Terminal, TerminalConfig, TerminalEvent,
    TerminalScrollbar, ThemeColors, ViewportCellInfo, VtError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

impl From<ghostty_vt_sys::GhosttyColorRgb> for Rgb {
    fn from(c: ghostty_vt_sys::GhosttyColorRgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

impl From<Rgb> for ghostty_vt_sys::GhosttyColorRgb {
    fn from(c: Rgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

pub fn vt_build_id() -> &'static str {
    ghostty_vt_sys::DORAT_VT_BUILD_ID
}

pub fn ghostty_version_string() -> String {
    unsafe {
        let ptr = ghostty_vt_sys::ghostty_version();
        if ptr.is_null() {
            "unknown".to_string()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}
