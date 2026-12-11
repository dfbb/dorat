use std::ptr;

use ghostty_vt_sys as sys;

use crate::{Terminal, VtError};

/// Formats active screen + bounded scrollback into VT replay bytes.
///
/// Enforces:
/// - `OPT_EMIT = GHOSTTY_FORMATTER_FORMAT_VT`
/// - `OPT_TRIM = false` (preserving trailing blank lines for exact cursor alignment)
/// - `OPT_EXTRAS = EXTRAS_ALL & !EXTRA_PALETTE` when `!include_palette`
/// - Strips `?1004h`, `?2048h`, `?9001h` private modes from formatted replay
/// - Optionally appends `continuation_bytes()` when `append_continuation == true`
pub fn format_vt_replay(
    term: &Terminal,
    max_scrollback_rows: usize,
    include_palette: bool,
    append_continuation: bool,
) -> Result<Vec<u8>, VtError> {
    let mut fmt: sys::GhosttyFormatter = ptr::null_mut();
    VtError::check(unsafe {
        sys::ghostty_formatter_terminal_new(ptr::null(), &mut fmt, term.raw)
    })?;

    struct Guard(sys::GhosttyFormatter);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    sys::ghostty_formatter_free(self.0);
                }
            }
        }
    }
    let _guard = Guard(fmt);

    let emit = sys::GHOSTTY_FORMATTER_FORMAT_VT;
    let trim = false;
    let extras = if include_palette {
        sys::GHOSTTY_FORMATTER_EXTRAS_ALL
    } else {
        sys::GHOSTTY_FORMATTER_EXTRAS_ALL & !sys::GHOSTTY_FORMATTER_EXTRA_PALETTE
    };

    unsafe {
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_EMIT,
            (&emit as *const sys::GhosttyFormatterFormat).cast(),
        ))?;
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_TRIM,
            (&trim as *const bool).cast(),
        ))?;
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_EXTRAS,
            (&extras as *const u32).cast(),
        ))?;
    }

    let (cols, rows) = term.size();
    let sb_rows = term.scrollback_rows();
    if sb_rows > max_scrollback_rows && cols > 0 && rows > 0 {
        let start_y = (sb_rows - max_scrollback_rows) as u32;
        let end_y = (sb_rows + rows as usize).saturating_sub(1) as u32;
        let p_start = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_SCREEN,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate { x: 0, y: start_y },
            },
        };
        let p_end = sys::GhosttyPoint {
            tag: sys::GHOSTTY_POINT_TAG_SCREEN,
            value: sys::GhosttyPointValue {
                coordinate: sys::GhosttyPointCoordinate {
                    x: cols - 1,
                    y: end_y,
                },
            },
        };
        let mut sel = sys::GhosttySelection::default();
        let r1 = unsafe { sys::ghostty_terminal_grid_ref(term.raw, p_start, &mut sel.start) };
        let r2 = unsafe { sys::ghostty_terminal_grid_ref(term.raw, p_end, &mut sel.end) };
        if r1 == sys::GHOSTTY_SUCCESS && r2 == sys::GHOSTTY_SUCCESS {
            let _ = unsafe {
                sys::ghostty_formatter_set(
                    fmt,
                    sys::GHOSTTY_FORMATTER_OPT_SELECTION,
                    (&sel as *const sys::GhosttySelection).cast(),
                )
            };
        }
    }

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    VtError::check(unsafe {
        sys::ghostty_formatter_format_alloc(fmt, ptr::null(), &mut out_ptr, &mut out_len)
    })?;

    let mut bytes = if !out_ptr.is_null() && out_len > 0 {
        let v = unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec();
        unsafe {
            sys::ghostty_free(ptr::null(), out_ptr, out_len);
        }
        v
    } else {
        if !out_ptr.is_null() {
            unsafe {
                sys::ghostty_free(ptr::null(), out_ptr, out_len);
            }
        }
        Vec::new()
    };

    strip_disallowed_private_modes(&mut bytes);

    if append_continuation {
        if let Ok(cont) = term.continuation_bytes() {
            bytes.extend_from_slice(&cont);
        }
    }

    Ok(bytes)
}

pub(crate) fn format_plain_viewport_selection(
    term: &Terminal,
    start: (u16, u16),
    end: (u16, u16),
) -> Result<String, VtError> {
    let mut fmt: sys::GhosttyFormatter = ptr::null_mut();
    VtError::check(unsafe {
        sys::ghostty_formatter_terminal_new(ptr::null(), &mut fmt, term.raw)
    })?;
    struct Guard(sys::GhosttyFormatter);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    sys::ghostty_formatter_free(self.0);
                }
            }
        }
    }
    let _guard = Guard(fmt);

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
    let mut sel = sys::GhosttySelection::default();
    VtError::check(unsafe { sys::ghostty_terminal_grid_ref(term.raw, p_start, &mut sel.start) })?;
    VtError::check(unsafe { sys::ghostty_terminal_grid_ref(term.raw, p_end, &mut sel.end) })?;

    let emit = sys::GHOSTTY_FORMATTER_FORMAT_PLAIN;
    unsafe {
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_EMIT,
            (&emit as *const sys::GhosttyFormatterFormat).cast(),
        ))?;
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_SELECTION,
            (&sel as *const sys::GhosttySelection).cast(),
        ))?;
    }

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    VtError::check(unsafe {
        sys::ghostty_formatter_format_alloc(fmt, ptr::null(), &mut out_ptr, &mut out_len)
    })?;

    if !out_ptr.is_null() && out_len > 0 {
        let s = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(out_ptr, out_len) })
            .into_owned();
        unsafe {
            sys::ghostty_free(ptr::null(), out_ptr, out_len);
        }
        Ok(s)
    } else {
        if !out_ptr.is_null() {
            unsafe {
                sys::ghostty_free(ptr::null(), out_ptr, out_len);
            }
        }
        Ok(String::new())
    }
}

/// Removes `?1004h`, `?2048h`, and `?9001h` emitted by `ghostty_formatter` (which emits one sequence per mode).
fn strip_disallowed_private_modes(bytes: &mut Vec<u8>) {
    const PATTERNS: &[&[u8]] = &[b"\x1b[?1004h", b"\x1b[?2048h", b"\x1b[?9001h"];
    for pat in PATTERNS {
        let mut i = 0;
        while i + pat.len() <= bytes.len() {
            if &bytes[i..i + pat.len()] == *pat {
                bytes.drain(i..i + pat.len());
            } else {
                i += 1;
            }
        }
    }
}
