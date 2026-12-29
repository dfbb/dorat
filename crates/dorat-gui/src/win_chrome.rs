//! Platform-independent Windows custom non-client chrome logic, maximize work-area inset math,
//! Win32 virtual-key mapping, and embedded D3D11 ClearType HLSL shader source.
//!
//! Compiled unconditionally on every platform (including macOS and Linux) so unit tests in
//! `windows_shell_tests.rs` can verify Win32 non-client hit-testing, Win11 Snap Layouts
//! (`HTMAXBUTTON`), maximize inset boundaries, and shader integrity on macOS CI as well as Windows.

use dorat_client::{ChromeLayout, HitTarget, RectF};
use dorat_core::keybindings::KeyCode;
use dorat_core::power::SystemPowerSnapshot;
use sha2::{Digest, Sha256};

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
///    - Everything else (tabs, close buttons, workspace, settings, `+`, popovers, modals,
///      context menus, inline rename, terminal) -> `HTCLIENT`.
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
        _ => HTCLIENT,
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

/// Maps a Win32 Virtual-Key code (`VK_*`) to a platform-agnostic [`KeyCode`] for keybinding
/// matching and shortcut recording on Windows.
///
/// Preserves dedicated numpad key variants (`VK_ADD` -> `KeyCode::NumpadAdd`,
/// `VK_SUBTRACT` -> `KeyCode::NumpadSubtract`, `VK_NUMPAD0` -> `KeyCode::Numpad0`) so
/// `KeybindingsConfig::match_binding` handles both exact bindings and numpad equivalents.
pub fn win32_vk_to_key_code(vk: u32) -> Option<KeyCode> {
    match vk {
        // Writing system digits '0'..'9' (VK 0x30..=0x39)
        0x30..=0x39 => Some(KeyCode::Char((b'0' + (vk - 0x30) as u8) as char)),
        // Writing system letters 'A'..'Z' (VK 0x41..=0x5A) -> normalized lowercase ASCII
        0x41..=0x5A => Some(KeyCode::Char((b'a' + (vk - 0x41) as u8) as char)),

        // OEM punctuation (US layout)
        0xBA => Some(KeyCode::Char(';')),  // VK_OEM_1
        0xBB => Some(KeyCode::Char('=')),  // VK_OEM_PLUS ('=' / '+')
        0xBC => Some(KeyCode::Char(',')),  // VK_OEM_COMMA
        0xBD => Some(KeyCode::Char('-')),  // VK_OEM_MINUS
        0xBE => Some(KeyCode::Char('.')),  // VK_OEM_PERIOD
        0xBF => Some(KeyCode::Char('/')),  // VK_OEM_2
        0xC0 => Some(KeyCode::Char('`')),  // VK_OEM_3
        0xDB => Some(KeyCode::Char('[')),  // VK_OEM_4
        0xDC => Some(KeyCode::Char('\\')), // VK_OEM_5
        0xDD => Some(KeyCode::Char(']')),  // VK_OEM_6
        0xDE => Some(KeyCode::Char('\'')), // VK_OEM_7

        // Functional, editing & navigation keys
        0x08 => Some(KeyCode::Backspace),  // VK_BACK
        0x09 => Some(KeyCode::Tab),        // VK_TAB
        0x0D => Some(KeyCode::Enter),      // VK_RETURN
        0x1B => Some(KeyCode::Escape),     // VK_ESCAPE
        0x20 => Some(KeyCode::Space),      // VK_SPACE
        0x21 => Some(KeyCode::PageUp),     // VK_PRIOR
        0x22 => Some(KeyCode::PageDown),   // VK_NEXT
        0x23 => Some(KeyCode::End),        // VK_END
        0x24 => Some(KeyCode::Home),       // VK_HOME
        0x25 => Some(KeyCode::ArrowLeft),  // VK_LEFT
        0x26 => Some(KeyCode::ArrowUp),    // VK_UP
        0x27 => Some(KeyCode::ArrowRight), // VK_RIGHT
        0x28 => Some(KeyCode::ArrowDown),  // VK_DOWN
        0x2D => Some(KeyCode::Insert),     // VK_INSERT
        0x2E => Some(KeyCode::Delete),     // VK_DELETE

        // Numpad equivalents
        0x60 => Some(KeyCode::Numpad0),        // VK_NUMPAD0
        0x6B => Some(KeyCode::NumpadAdd),      // VK_ADD
        0x6D => Some(KeyCode::NumpadSubtract), // VK_SUBTRACT

        // Function keys F1..F24 (VK_F1=0x70 .. VK_F24=0x87)
        0x70..=0x87 => Some(KeyCode::F((vk - 0x70 + 1) as u8)),

        _ => None,
    }
}

// ---- Track 2: Windows WinRT Toast Tag & XML Escaping Pure Helpers ----

/// WinRT toast group identifier shared across delivery and withdrawal.
pub const WINDOWS_TOAST_GROUP: &str = "dorat";

/// Explicit AppUserModelID used by unpackaged desktop runs for WinRT toast delivery/history.
pub const WINDOWS_APP_USER_MODEL_ID: &str = "Dorat.Terminal";

/// Maps an arbitrary notification `slot_id` (such as `"a:<uuid>"`, `"t:<uuid>"`, or `"m:<id>"`)
/// to a deterministic ASCII tag strictly bounded to `<= 16` characters as required by WinRT
/// `ToastNotification::SetTag`.
///
/// Preserves a 1-character prefix (`a` / `t` / `m` / `n`) followed by `_` and 14 lowercase hex
/// characters of SHA-256 over the full `slot_id` (always 16 ASCII bytes).
pub fn windows_toast_tag(slot_id: &str) -> String {
    let prefix = if slot_id.starts_with("a:") {
        'a'
    } else if slot_id.starts_with("t:") {
        't'
    } else if slot_id.starts_with("m:") {
        'm'
    } else {
        'n'
    };
    let digest = Sha256::digest(slot_id.as_bytes());
    format!(
        "{prefix}_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6]
    )
}

/// Strictly escapes text for insertion into XML 1.0 `<text>` nodes (`&`, `<`, `>`, `"`, `'`)
/// and strips XML 1.0 illegal control characters (`NUL`, `ESC`, `BEL`, etc.) so malformed
/// terminal output can never break `XmlDocument::LoadXml`.
pub fn escape_toast_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if c < '\u{0020}' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Builds a strictly escaped WinRT `ToastGeneric` XML document for notification delivery.
pub fn build_toast_xml(title: &str, subtitle: Option<&str>, body: &str) -> String {
    let mut xml = String::from(
        r#"<toast><visual><binding template="ToastGeneric"><text>"#,
    );
    xml.push_str(&escape_toast_xml(title));
    xml.push_str("</text>");
    if let Some(sub) = subtitle.map(str::trim).filter(|s| !s.is_empty()) {
        xml.push_str("<text>");
        xml.push_str(&escape_toast_xml(sub));
        xml.push_str("</text>");
    }
    if !body.is_empty() {
        xml.push_str("<text>");
        xml.push_str(&escape_toast_xml(body));
        xml.push_str("</text>");
    }
    xml.push_str("</binding></visual></toast>");
    xml
}

// ---- Track 6: Win32 Power Status, D3D11 Scissor Clamp & High-Res Wheel Pure Helpers ----

/// Converts raw Win32 `SYSTEM_POWER_STATUS` byte fields into a platform-agnostic
/// [`SystemPowerSnapshot`].
///
/// Win32 field semantics:
/// - `ac_line_status`: `0` = offline (battery), `1` = online (AC), `255` = unknown.
/// - `system_status_flag`: `1` = Battery Saver active, `0` = off.
/// - `battery_flag`: bit `128` (`0x80`, when `!= 255`) = no system battery (desktop/VM).
///
/// Unknown power status (`255`) and no-battery desktops (`battery_flag & 128 != 0 && != 255`)
/// always report `on_external_power = true` so desktops and VMs never spuriously throttle.
pub const fn snapshot_from_win32_status(
    ac_line_status: u8,
    system_status_flag: u8,
    battery_flag: u8,
) -> SystemPowerSnapshot {
    let no_system_battery = battery_flag != 255 && (battery_flag & 128) != 0;
    let on_external_power = if no_system_battery {
        true
    } else {
        ac_line_status != 0
    };
    SystemPowerSnapshot {
        on_external_power,
        low_power_mode: system_status_flag != 0,
        thermal_throttle: false,
    }
}

/// Converts a logical-pt [`RectF`] clip rectangle into a clamped physical-pixel [`WinRect`]
/// suitable for D3D11 `RSSetScissorRects`. Returns `None` when the clip rect is non-finite,
/// empty, or completely outside the `[0..phys_w, 0..phys_h]` render target.
pub fn clamp_scissor_win_rect(
    clip: RectF,
    dpi_scale: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<WinRect> {
    if !clip.x.is_finite()
        || !clip.y.is_finite()
        || !clip.w.is_finite()
        || !clip.h.is_finite()
        || !dpi_scale.is_finite()
        || dpi_scale <= 0.0
        || clip.w <= 0.0
        || clip.h <= 0.0
        || phys_w == 0
        || phys_h == 0
    {
        return None;
    }
    let max_w = phys_w as i32;
    let max_h = phys_h as i32;
    let left = (clip.x * dpi_scale).floor().clamp(0.0, max_w as f32) as i32;
    let top = (clip.y * dpi_scale).floor().clamp(0.0, max_h as f32) as i32;
    let right = ((clip.x + clip.w) * dpi_scale)
        .ceil()
        .clamp(0.0, max_w as f32) as i32;
    let bottom = ((clip.y + clip.h) * dpi_scale)
        .ceil()
        .clamp(0.0, max_h as f32) as i32;
    if left >= right || top >= bottom {
        None
    } else {
        Some(WinRect::new(left, top, right, bottom))
    }
}

/// Classification for a Windows `WM_MOUSEWHEEL` delta (in 1/120th detent units).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WinWheelScrollAction {
    /// Precision touchpad / high-resolution wheel (`0 < |delta| < 120`): apply physical-pixel
    /// sub-row scroll delta directly via `ClientRuntime::on_scroll_px`.
    HighResPx(f32),
    /// Standard notched wheel (`|delta| >= 120`): queue smooth-scroll easing via
    /// `ClientRuntime::on_scroll_wheel_smooth`.
    NotchedSmoothPx(f32),
    /// Mouse-tracking / alternate screen / smooth scrolling disabled: use classic `WHEEL_DELTA`
    /// (`120`) notch accumulation.
    DiscreteAccumulate,
}

/// Classifies a Win32 `WM_MOUSEWHEEL` `delta` (positive = wheel up / scroll into scrollback,
/// negative = wheel down / scroll toward bottom) into direct high-res sub-row scrolling,
/// smooth notched scrolling, or classic discrete notch accumulation.
pub fn classify_win_wheel_scroll(
    delta: i32,
    smooth_scroll: bool,
    mouse_or_alt_screen: bool,
    lines_per_notch: u32,
    cell_h_px: f32,
) -> WinWheelScrollAction {
    const WHEEL_DELTA: i32 = 120;
    if delta == 0
        || !smooth_scroll
        || mouse_or_alt_screen
        || lines_per_notch == 0
        || !cell_h_px.is_finite()
        || cell_h_px <= 0.0
    {
        return WinWheelScrollAction::DiscreteAccumulate;
    }
    let delta_px = (delta as f32 / WHEEL_DELTA as f32) * (lines_per_notch as f32) * cell_h_px;
    if !delta_px.is_finite() || delta_px == 0.0 {
        return WinWheelScrollAction::DiscreteAccumulate;
    }
    if delta.abs() < WHEEL_DELTA {
        WinWheelScrollAction::HighResPx(delta_px)
    } else {
        WinWheelScrollAction::NotchedSmoothPx(delta_px)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dorat_core::keybindings::{KeyActionId, KeyMods, KeybindingsConfig};

    #[test]
    fn win32_vk_to_key_code_maps_alnum_navigation_punctuation_and_function_keys() {
        assert_eq!(win32_vk_to_key_code(0x41), Some(KeyCode::Char('a')));
        assert_eq!(win32_vk_to_key_code(0x5A), Some(KeyCode::Char('z')));
        assert_eq!(win32_vk_to_key_code(0x30), Some(KeyCode::Char('0')));
        assert_eq!(win32_vk_to_key_code(0x39), Some(KeyCode::Char('9')));

        assert_eq!(win32_vk_to_key_code(0xBB), Some(KeyCode::Char('='))); // VK_OEM_PLUS
        assert_eq!(win32_vk_to_key_code(0xBD), Some(KeyCode::Char('-'))); // VK_OEM_MINUS
        assert_eq!(win32_vk_to_key_code(0xBC), Some(KeyCode::Char(','))); // VK_OEM_COMMA
        assert_eq!(win32_vk_to_key_code(0xBE), Some(KeyCode::Char('.'))); // VK_OEM_PERIOD

        assert_eq!(win32_vk_to_key_code(0x08), Some(KeyCode::Backspace));
        assert_eq!(win32_vk_to_key_code(0x09), Some(KeyCode::Tab));
        assert_eq!(win32_vk_to_key_code(0x0D), Some(KeyCode::Enter));
        assert_eq!(win32_vk_to_key_code(0x1B), Some(KeyCode::Escape));
        assert_eq!(win32_vk_to_key_code(0x20), Some(KeyCode::Space));
        assert_eq!(win32_vk_to_key_code(0x21), Some(KeyCode::PageUp));
        assert_eq!(win32_vk_to_key_code(0x22), Some(KeyCode::PageDown));
        assert_eq!(win32_vk_to_key_code(0x23), Some(KeyCode::End));
        assert_eq!(win32_vk_to_key_code(0x24), Some(KeyCode::Home));
        assert_eq!(win32_vk_to_key_code(0x25), Some(KeyCode::ArrowLeft));
        assert_eq!(win32_vk_to_key_code(0x26), Some(KeyCode::ArrowUp));
        assert_eq!(win32_vk_to_key_code(0x27), Some(KeyCode::ArrowRight));
        assert_eq!(win32_vk_to_key_code(0x28), Some(KeyCode::ArrowDown));
        assert_eq!(win32_vk_to_key_code(0x2D), Some(KeyCode::Insert));
        assert_eq!(win32_vk_to_key_code(0x2E), Some(KeyCode::Delete));

        assert_eq!(win32_vk_to_key_code(0x70), Some(KeyCode::F(1)));
        assert_eq!(win32_vk_to_key_code(0x7B), Some(KeyCode::F(12)));
        assert_eq!(win32_vk_to_key_code(0x87), Some(KeyCode::F(24)));

        // Pure modifier & unmapped VK codes return None
        assert_eq!(win32_vk_to_key_code(0x10), None); // VK_SHIFT
        assert_eq!(win32_vk_to_key_code(0x11), None); // VK_CONTROL
        assert_eq!(win32_vk_to_key_code(0x12), None); // VK_MENU
        assert_eq!(win32_vk_to_key_code(0x00), None);
        assert_eq!(win32_vk_to_key_code(0x1_0000), None);
    }

    #[test]
    fn win32_vk_to_key_code_numpad_equivalents_match_windows_default_bindings() {
        assert_eq!(win32_vk_to_key_code(0x6B), Some(KeyCode::NumpadAdd));
        assert_eq!(win32_vk_to_key_code(0x6D), Some(KeyCode::NumpadSubtract));
        assert_eq!(win32_vk_to_key_code(0x60), Some(KeyCode::Numpad0));

        let defaults = KeybindingsConfig::platform_defaults(false);
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBB).unwrap()),
            Some(KeyActionId::FontSizeIncrease)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x6B).unwrap()),
            Some(KeyActionId::FontSizeIncrease)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBD).unwrap()),
            Some(KeyActionId::FontSizeDecrease)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x6D).unwrap()),
            Some(KeyActionId::FontSizeDecrease)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x30).unwrap()),
            Some(KeyActionId::FontSizeReset)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0x60).unwrap()),
            Some(KeyActionId::FontSizeReset)
        );
        assert_eq!(
            defaults.match_binding(KeyMods::CTRL, win32_vk_to_key_code(0xBC).unwrap()),
            Some(KeyActionId::OpenSettings)
        );
        assert_eq!(
            defaults.match_binding(
                KeyMods::new(true, false, true, false),
                win32_vk_to_key_code(0x21).unwrap()
            ),
            Some(KeyActionId::ScrollPageUp)
        );
        assert_eq!(
            defaults.match_binding(
                KeyMods::new(true, false, true, false),
                win32_vk_to_key_code(0x22).unwrap()
            ),
            Some(KeyActionId::ScrollPageDown)
        );
    }
}
