//! Platform-independent Windows custom non-client chrome logic, maximize work-area inset math,
//! Win32 virtual-key mapping, and embedded D3D11 ClearType HLSL shader source.
//!
//! Compiled unconditionally on every platform (including macOS and Linux) so unit tests in
//! `windows_shell_tests.rs` can verify Win32 non-client hit-testing, Win11 Snap Layouts
//! (`HTMAXBUTTON`), maximize inset boundaries, and shader integrity on macOS CI as well as Windows.

use dorat_client::{ChromeLayout, HitTarget};

// ---- Win32 WM_NCHITTEST return codes (winuser.h) ----

pub const HTCLIENT: isize = 1;
pub const HTCAPTION: isize = 2;
pub const HTMINBUTTON: isize = 8;
pub const HTMAXBUTTON: isize = 9;
pub const HTLEFT: isize = 10;
pub const HTRIGHT: isize = 11;
pub const HTTOP: isize = 12;
pub const HTTOPLEFT: isize = 13;
pub const HTTOPRIGHT: isize = 14;
pub const HTBOTTOM: isize = 15;
pub const HTBOTTOMLEFT: isize = 16;
pub const HTBOTTOMRIGHT: isize = 17;
pub const HTCLOSE: isize = 20;

/// Embedded D3D11 HLSL source for rounded quads, dual-source ClearType text, and color Emoji.
pub const SHADERS_HLSL: &str = include_str!("windows/shaders.hlsl");

/// Platform-independent rectangle matching Win32 `RECT` (`left`, `top`, `right`, `bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WinRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WinRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }
}

/// Computes the exact client rectangle for a maximized custom-chrome window during `WM_NCCALCSIZE`.
///
/// When Windows maximizes a resizable (`WS_THICKFRAME`) window, `proposed` (`NCCALCSIZE_PARAMS.rgrc[0]`)
/// overhangs the monitor's work area by the invisible frame border (`frame_x + padded_border` horizontally,
/// `frame_y + padded_border` vertically). This function insets `proposed` by those system frame metrics
/// and clamps the result to `work_area` (when `work_area` is non-empty) so the client area neither
/// occludes the taskbar nor bleeds onto adjacent monitors in multi-display or mixed-DPI setups.
pub fn compute_maximize_client_rect(
    proposed: WinRect,
    work_area: WinRect,
    frame_x: i32,
    frame_y: i32,
    padded_border: i32,
) -> WinRect {
    let inset_x = frame_x.max(0).saturating_add(padded_border.max(0));
    let inset_y = frame_y.max(0).saturating_add(padded_border.max(0));

    let mut rect = WinRect {
        left: proposed.left.saturating_add(inset_x),
        top: proposed.top.saturating_add(inset_y),
        right: proposed.right.saturating_sub(inset_x),
        bottom: proposed.bottom.saturating_sub(inset_y),
    };

    if !work_area.is_empty() {
        rect.left = rect.left.max(work_area.left);
        rect.top = rect.top.max(work_area.top);
        rect.right = rect.right.min(work_area.right);
        rect.bottom = rect.bottom.min(work_area.bottom);
    }

    if rect.right < rect.left {
        rect.right = rect.left;
    }
    if rect.bottom < rect.top {
        rect.bottom = rect.top;
    }

    rect
}

/// Classifies a client-local pointer coordinate `(client_x, client_y)` into a Win32 `WM_NCHITTEST`
/// hit-test code (`HT*`).
///
/// Rules:
/// 1. When not maximized (`!is_maximized`) and `border_px > 0.0`, checks the 8-way resize frame
///    (`HTTOPLEFT`..`HTBOTTOMRIGHT`) first.
/// 2. Delegates to `chrome.hit_test(client_x, client_y)` and maps:
///    - `HitTarget::CaptionMax` -> `HTMAXBUTTON` (enables Windows 11 Snap Layouts flyout)
///    - `HitTarget::CaptionMin` -> `HTMINBUTTON`
///    - `HitTarget::CaptionClose` -> `HTCLOSE`
///    - `HitTarget::WindowDrag` -> `HTCAPTION`
///    - Everything else (tabs, close buttons, workspace, `⚙`, `+`, popovers, terminal) -> `HTCLIENT`.
pub fn classify_nc_hit_test(
    client_x: f32,
    client_y: f32,
    win_w: f32,
    win_h: f32,
    is_maximized: bool,
    border_px: f32,
    chrome: &ChromeLayout,
) -> isize {
    if !client_x.is_finite()
        || !client_y.is_finite()
        || !win_w.is_finite()
        || !win_h.is_finite()
        || win_w <= 0.0
        || win_h <= 0.0
    {
        return HTCLIENT;
    }

    if !is_maximized && border_px.is_finite() && border_px > 0.0 {
        let bx = border_px.min(win_w * 0.25);
        let by = border_px.min(win_h * 0.25);
        let on_left = client_x < bx;
        let on_right = client_x >= win_w - bx;
        let on_top = client_y < by;
        let on_bottom = client_y >= win_h - by;

        match (on_top, on_bottom, on_left, on_right) {
            (true, _, true, _) => return HTTOPLEFT,
            (true, _, _, true) => return HTTOPRIGHT,
            (_, true, true, _) => return HTBOTTOMLEFT,
            (_, true, _, true) => return HTBOTTOMRIGHT,
            (true, _, _, _) => return HTTOP,
            (_, true, _, _) => return HTBOTTOM,
            (_, _, true, _) => return HTLEFT,
            (_, _, _, true) => return HTRIGHT,
            _ => {}
        }
    }

    match chrome.hit_test(client_x, client_y) {
        HitTarget::CaptionMax => HTMAXBUTTON,
        HitTarget::CaptionMin => HTMINBUTTON,
        HitTarget::CaptionClose => HTCLOSE,
        HitTarget::WindowDrag => HTCAPTION,
        HitTarget::None
        | HitTarget::TrafficLights
        | HitTarget::WorkspaceButton
        | HitTarget::SettingsButton
        | HitTarget::Tab(_)
        | HitTarget::TabClose(_)
        | HitTarget::NewTabButton
        | HitTarget::ExitBannerRestart(_)
        | HitTarget::EmptyStateNewTab
        | HitTarget::PopoverBackground
        | HitTarget::PopoverItem(_)
        | HitTarget::Terminal => HTCLIENT,
    }
}

/// Computes DirectWrite ClearType gamma correction polynomial ratios matching Windows Terminal /
/// DirectWrite (`DWRITE_GAMMA_RATIOS`) for a given display gamma (typically 1.8..2.2).
pub fn compute_cleartype_gamma_ratios(gamma: f32) -> [f32; 4] {
    let g = if gamma.is_finite() {
        gamma.clamp(1.0, 2.6)
    } else {
        1.8
    };
    // Standard DirectWrite ClearType gamma polynomial approximation (matching DWrite / WT).
    let norm = (g - 1.0) / 1.2;
    let x = -0.3712 * norm;
    let y = 0.2286 * norm;
    let z = 0.3712 * norm;
    let w = -0.0568 * norm;
    [x, y, z, w]
}

/// Maps a Win32 Virtual-Key code (`VK_*`) and extended-key bit (`lparam` bit 24) to the exact
/// `GhosttyKey` W3C code value (`include/ghostty/vt/key/event.h`).
pub fn vk_to_ghostty_key(vk: u16, extended: bool) -> i32 {
    // Exact numeric values from upstream libghostty-vt `include/ghostty/vt/key/event.h`.
    match vk {
        // Writing system digits '0'..'9' (VK 0x30..=0x39 -> GHOSTTY_KEY_DIGIT_0=6..=15)
        0x30..=0x39 => 6 + i32::from(vk - 0x30),
        // Writing system letters 'A'..'Z' (VK 0x41..=0x5A -> GHOSTTY_KEY_A=20..=45)
        0x41..=0x5A => 20 + i32::from(vk - 0x41),
        // OEM punctuation (US layout W3C codes)
        0xC0 => 1,  // VK_OEM_3 -> BACKQUOTE
        0xDC => 2,  // VK_OEM_5 -> BACKSLASH
        0xDB => 3,  // VK_OEM_4 -> BRACKET_LEFT
        0xDD => 4,  // VK_OEM_6 -> BRACKET_RIGHT
        0xBC => 5,  // VK_OEM_COMMA -> COMMA
        0xBB => 16, // VK_OEM_PLUS -> EQUAL
        0xE2 => 17, // VK_OEM_102 -> INTL_BACKSLASH
        0xBD => 46, // VK_OEM_MINUS -> MINUS
        0xBE => 47, // VK_OEM_PERIOD -> PERIOD
        0xDE => 48, // VK_OEM_7 -> QUOTE
        0xBA => 49, // VK_OEM_1 -> SEMICOLON
        0xBF => 50, // VK_OEM_2 -> SLASH

        // Functional keys
        0x12 => if extended { 52 } else { 51 }, // VK_MENU -> ALT_RIGHT / ALT_LEFT
        0xA4 => 51,                             // VK_LMENU -> ALT_LEFT
        0xA5 => 52,                             // VK_RMENU -> ALT_RIGHT
        0x08 => 53,                             // VK_BACK -> BACKSPACE
        0x14 => 54,                             // VK_CAPITAL -> CAPS_LOCK
        0x5D => 55,                             // VK_APPS -> CONTEXT_MENU
        0x11 => if extended { 57 } else { 56 }, // VK_CONTROL -> CONTROL_RIGHT / CONTROL_LEFT
        0xA2 => 56,                             // VK_LCONTROL -> CONTROL_LEFT
        0xA3 => 57,                             // VK_RCONTROL -> CONTROL_RIGHT
        0x0D => if extended { 97 } else { 58 }, // VK_RETURN -> NUMPAD_ENTER / ENTER
        0x5B => 59,                             // VK_LWIN -> META_LEFT
        0x5C => 60,                             // VK_RWIN -> META_RIGHT
        0x10 => 61,                             // VK_SHIFT -> SHIFT_LEFT
        0xA0 => 61,                             // VK_LSHIFT -> SHIFT_LEFT
        0xA1 => 62,                             // VK_RSHIFT -> SHIFT_RIGHT
        0x20 => 63,                             // VK_SPACE -> SPACE
        0x09 => 64,                             // VK_TAB -> TAB

        // Control pad
        0x2E => 68, // VK_DELETE -> DELETE
        0x23 => 69, // VK_END -> END
        0x2F => 70, // VK_HELP -> HELP
        0x24 => 71, // VK_HOME -> HOME
        0x2D => 72, // VK_INSERT -> INSERT
        0x22 => 73, // VK_NEXT -> PAGE_DOWN
        0x21 => 74, // VK_PRIOR -> PAGE_UP

        // Arrow pad
        0x28 => 75, // VK_DOWN -> ARROW_DOWN
        0x25 => 76, // VK_LEFT -> ARROW_LEFT
        0x27 => 77, // VK_RIGHT -> ARROW_RIGHT
        0x26 => 78, // VK_UP -> ARROW_UP

        // Numpad
        0x90 => 79,                        // VK_NUMLOCK -> NUM_LOCK
        0x60..=0x69 => 80 + i32::from(vk - 0x60), // VK_NUMPAD0..9
        0x6B => 90,                        // VK_ADD -> NUMPAD_ADD
        0x6E => 95,                        // VK_DECIMAL -> NUMPAD_DECIMAL
        0x6F => 96,                        // VK_DIVIDE -> NUMPAD_DIVIDE
        0x6A => 104,                       // VK_MULTIPLY -> NUMPAD_MULTIPLY
        0x6D => 107,                       // VK_SUBTRACT -> NUMPAD_SUBTRACT

        // Function keys
        0x1B => 120,                       // VK_ESCAPE -> ESCAPE
        0x70..=0x87 => 121 + i32::from(vk - 0x70), // VK_F1..VK_F24 -> F1(121)..F24(144)
        0x2C => 148,                       // VK_SNAPSHOT -> PRINT_SCREEN
        0x91 => 149,                       // VK_SCROLL -> SCROLL_LOCK
        0x13 => 150,                       // VK_PAUSE -> PAUSE

        _ => 0, // GHOSTTY_KEY_UNIDENTIFIED
    }
}
