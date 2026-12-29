use std::ptr;

use ghostty_vt_sys as sys;

use crate::{Rgb, Terminal, VtError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Release,
    Press,
    Repeat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods(pub u16);

impl Mods {
    pub const SHIFT: u16 = sys::GHOSTTY_MODS_SHIFT;
    pub const CTRL: u16 = sys::GHOSTTY_MODS_CTRL;
    pub const ALT: u16 = sys::GHOSTTY_MODS_ALT;
    pub const SUPER: u16 = sys::GHOSTTY_MODS_SUPER;
    pub const CAPS_LOCK: u16 = sys::GHOSTTY_MODS_CAPS_LOCK;
    pub const NUM_LOCK: u16 = sys::GHOSTTY_MODS_NUM_LOCK;
    pub const ALT_SIDE: u16 = sys::GHOSTTY_MODS_ALT_SIDE;
}

/// Maps directly to `GhosttyOptionAsAlt` (`GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OptionAsAlt {
    #[default]
    False,
    True,
    Left,
    Right,
}

impl OptionAsAlt {
    const fn to_raw(self) -> sys::GhosttyOptionAsAlt {
        match self {
            Self::False => sys::GHOSTTY_OPTION_AS_ALT_FALSE,
            Self::True => sys::GHOSTTY_OPTION_AS_ALT_TRUE,
            Self::Left => sys::GHOSTTY_OPTION_AS_ALT_LEFT,
            Self::Right => sys::GHOSTTY_OPTION_AS_ALT_RIGHT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KeyInput {
    pub action: KeyAction,
    /// `GhosttyKey` W3C code value (from `ghostty_vt_sys::GHOSTTY_KEY_*`).
    pub key: i32,
    pub mods: Mods,
    pub consumed_mods: Mods,
    pub composing: bool,
    pub utf8: String,
    pub unshifted_codepoint: u32,
}

pub struct KeyEncoder {
    encoder: sys::GhosttyKeyEncoder,
    event: sys::GhosttyKeyEvent,
    macos_option_as_alt: OptionAsAlt,
}

unsafe impl Send for KeyEncoder {}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.event.is_null() {
                sys::ghostty_key_event_free(self.event);
            }
            if !self.encoder.is_null() {
                sys::ghostty_key_encoder_free(self.encoder);
            }
        }
    }
}

impl KeyEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder = ptr::null_mut();
        let mut event = ptr::null_mut();
        unsafe {
            VtError::check(sys::ghostty_key_encoder_new(ptr::null(), &mut encoder))?;
            if let Err(e) = VtError::check(sys::ghostty_key_event_new(ptr::null(), &mut event)) {
                sys::ghostty_key_encoder_free(encoder);
                return Err(e);
            }
            let win32_false = false;
            let _ = sys::ghostty_key_encoder_set(
                encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_WIN32_INPUT,
                (&win32_false as *const bool).cast(),
            );
        }
        Ok(Self {
            encoder,
            event,
            macos_option_as_alt: OptionAsAlt::False,
        })
    }

    /// Configures macOS Option-as-Alt behavior on the encoder (re-applied after every mode sync).
    pub fn set_macos_option_as_alt(&mut self, mode: OptionAsAlt) {
        self.macos_option_as_alt = mode;
        let raw = mode.to_raw();
        unsafe {
            let _ = sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&raw as *const sys::GhosttyOptionAsAlt).cast(),
            );
        }
    }

    /// Syncs terminal keyboard modes while strictly enforcing `WIN32_INPUT = false` and
    /// re-applying `macos_option_as_alt` (which `ghostty_key_encoder_set_from_terminal` resets).
    pub fn sync_from_terminal(&mut self, term: &Terminal) {
        unsafe {
            let _ = sys::ghostty_key_encoder_set_from_terminal(self.encoder, term.raw);
            let win32_false = false;
            let _ = sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_WIN32_INPUT,
                (&win32_false as *const bool).cast(),
            );
            let opt_alt = self.macos_option_as_alt.to_raw();
            let _ = sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&opt_alt as *const sys::GhosttyOptionAsAlt).cast(),
            );
        }
    }

    pub fn encode(&self, input: &KeyInput) -> Vec<u8> {
        let action = match input.action {
            KeyAction::Release => sys::GHOSTTY_KEY_ACTION_RELEASE,
            KeyAction::Press => sys::GHOSTTY_KEY_ACTION_PRESS,
            KeyAction::Repeat => sys::GHOSTTY_KEY_ACTION_REPEAT,
        };
        let utf8 = sys::GhosttyString {
            ptr: if input.utf8.is_empty() {
                ptr::null()
            } else {
                input.utf8.as_ptr()
            },
            len: input.utf8.len(),
        };
        unsafe {
            let _ = sys::ghostty_key_event_set_action(self.event, action);
            let _ = sys::ghostty_key_event_set_key(self.event, input.key);
            let _ = sys::ghostty_key_event_set_mods(self.event, input.mods.0);
            let _ = sys::ghostty_key_event_set_consumed_mods(self.event, input.consumed_mods.0);
            let _ = sys::ghostty_key_event_set_composing(self.event, input.composing);
            let _ = sys::ghostty_key_event_set_utf8(self.event, utf8);
            let _ = sys::ghostty_key_event_set_unshifted_codepoint(
                self.event,
                input.unshifted_codepoint,
            );
        }
        let mut buf = [0u8; 128];
        let mut written: usize = 0;
        let rc = unsafe {
            sys::ghostty_key_encoder_encode(
                self.encoder,
                self.event,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            buf[..written].to_vec()
        } else if rc == sys::GHOSTTY_OUT_OF_SPACE && written > 0 {
            let mut large = vec![0u8; written];
            let mut w2 = 0;
            let rc2 = unsafe {
                sys::ghostty_key_encoder_encode(
                    self.encoder,
                    self.event,
                    large.as_mut_ptr(),
                    large.len(),
                    &mut w2,
                )
            };
            if rc2 == sys::GHOSTTY_SUCCESS {
                large.truncate(w2);
                large
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub mods: Mods,
    pub x_px: f32,
    pub y_px: f32,
    pub screen_w_px: u32,
    pub screen_h_px: u32,
    pub cell_w_px: u32,
    pub cell_h_px: u32,
    pub any_button_pressed: bool,
}

pub struct MouseEncoder {
    encoder: sys::GhosttyMouseEncoder,
    event: sys::GhosttyMouseEvent,
}

unsafe impl Send for MouseEncoder {}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.event.is_null() {
                sys::ghostty_mouse_event_free(self.event);
            }
            if !self.encoder.is_null() {
                sys::ghostty_mouse_encoder_free(self.encoder);
            }
        }
    }
}

impl MouseEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder = ptr::null_mut();
        let mut event = ptr::null_mut();
        unsafe {
            VtError::check(sys::ghostty_mouse_encoder_new(ptr::null(), &mut encoder))?;
            if let Err(e) = VtError::check(sys::ghostty_mouse_event_new(ptr::null(), &mut event)) {
                sys::ghostty_mouse_encoder_free(encoder);
                return Err(e);
            }
            let track = true;
            let _ = sys::ghostty_mouse_encoder_set(
                encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                (&track as *const bool).cast(),
            );
        }
        Ok(Self { encoder, event })
    }

    pub fn sync_from_terminal(&mut self, term: &Terminal) {
        unsafe {
            let _ = sys::ghostty_mouse_encoder_set_from_terminal(self.encoder, term.raw);
        }
    }

    pub fn encode(&mut self, input: &MouseInput) -> Vec<u8> {
        let size = sys::GhosttyMouseEncoderSize {
            size: std::mem::size_of::<sys::GhosttyMouseEncoderSize>(),
            screen_width: input.screen_w_px.max(1),
            screen_height: input.screen_h_px.max(1),
            cell_width: input.cell_w_px.max(1),
            cell_height: input.cell_h_px.max(1),
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let action = match input.action {
            MouseAction::Press => sys::GHOSTTY_MOUSE_ACTION_PRESS,
            MouseAction::Release => sys::GHOSTTY_MOUSE_ACTION_RELEASE,
            MouseAction::Motion => sys::GHOSTTY_MOUSE_ACTION_MOTION,
        };
        unsafe {
            let _ = sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&size as *const sys::GhosttyMouseEncoderSize).cast(),
            );
            let _ = sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&input.any_button_pressed as *const bool).cast(),
            );
            let _ = sys::ghostty_mouse_event_set_action(self.event, action);
            match input.button {
                Some(b) => {
                    let gb = match b {
                        MouseButton::Left => sys::GHOSTTY_MOUSE_BUTTON_LEFT,
                        MouseButton::Right => sys::GHOSTTY_MOUSE_BUTTON_RIGHT,
                        MouseButton::Middle => sys::GHOSTTY_MOUSE_BUTTON_MIDDLE,
                        MouseButton::WheelUp => sys::GHOSTTY_MOUSE_BUTTON_FOUR,
                        MouseButton::WheelDown => sys::GHOSTTY_MOUSE_BUTTON_FIVE,
                    };
                    let _ = sys::ghostty_mouse_event_set_button(self.event, gb);
                }
                None => {
                    let _ = sys::ghostty_mouse_event_clear_button(self.event);
                }
            }
            let _ = sys::ghostty_mouse_event_set_mods(self.event, input.mods.0);
            let _ = sys::ghostty_mouse_event_set_position(
                self.event,
                sys::GhosttyMousePosition {
                    x: input.x_px,
                    y: input.y_px,
                },
            );
        }

        let mut buf = [0u8; 128];
        let mut written: usize = 0;
        let rc = unsafe {
            sys::ghostty_mouse_encoder_encode(
                self.encoder,
                self.event,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            buf[..written].to_vec()
        } else {
            Vec::new()
        }
    }
}

pub fn encode_focus(focused: bool) -> Vec<u8> {
    let ev = if focused {
        sys::GHOSTTY_FOCUS_GAINED
    } else {
        sys::GHOSTTY_FOCUS_LOST
    };
    let mut buf = [0u8; 16];
    let mut written: usize = 0;
    let rc = unsafe { sys::ghostty_focus_encode(ev, buf.as_mut_ptr(), buf.len(), &mut written) };
    if rc == sys::GHOSTTY_SUCCESS {
        buf[..written].to_vec()
    } else {
        Vec::new()
    }
}

pub fn encode_color_scheme_report(is_dark: bool) -> Vec<u8> {
    let scheme = if is_dark {
        sys::GHOSTTY_COLOR_SCHEME_DARK
    } else {
        sys::GHOSTTY_COLOR_SCHEME_LIGHT
    };
    let mut buf = [0u8; 32];
    let mut written: usize = 0;
    let rc = unsafe {
        sys::ghostty_color_scheme_report_encode(scheme, buf.as_mut_ptr(), buf.len(), &mut written)
    };
    if rc == sys::GHOSTTY_SUCCESS {
        buf[..written].to_vec()
    } else {
        Vec::new()
    }
}

pub fn encode_paste(text: &[u8], bracketed: bool) -> Vec<u8> {
    if text.is_empty() && !bracketed {
        return Vec::new();
    }
    let mut scratch = text.to_vec();
    let mut needed: usize = 0;
    let rc = unsafe {
        sys::ghostty_paste_encode(
            scratch.as_mut_ptr().cast(),
            scratch.len(),
            bracketed,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if rc != sys::GHOSTTY_OUT_OF_SPACE && rc != sys::GHOSTTY_SUCCESS {
        return Vec::new();
    }
    if needed == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; needed];
    let mut written: usize = 0;
    let rc2 = unsafe {
        sys::ghostty_paste_encode(
            scratch.as_mut_ptr().cast(),
            scratch.len(),
            bracketed,
            out.as_mut_ptr(),
            out.len(),
            &mut written,
        )
    };
    if rc2 == sys::GHOSTTY_SUCCESS {
        out.truncate(written);
        out
    } else {
        Vec::new()
    }
}

pub fn default_palette_256() -> [Rgb; 256] {
    let mut raw = [sys::GhosttyColorRgb::default(); 256];
    unsafe {
        sys::ghostty_color_palette_default(raw.as_mut_ptr());
    }
    let mut out = [Rgb::default(); 256];
    for (i, c) in raw.iter().enumerate() {
        out[i] = (*c).into();
    }
    out
}

pub fn color_luminance(rgb: Rgb) -> f64 {
    let c: sys::GhosttyColorRgb = rgb.into();
    unsafe { sys::ghostty_color_luminance(&c) }
}

pub fn color_contrast(a: Rgb, b: Rgb) -> f64 {
    let ca: sys::GhosttyColorRgb = a.into();
    let cb: sys::GhosttyColorRgb = b.into();
    unsafe { sys::ghostty_color_contrast(&ca, &cb) }
}
