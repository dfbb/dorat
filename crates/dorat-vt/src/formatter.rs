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

    if append_continuation
        && let Ok(cont) = term.continuation_bytes()
    {
        bytes.extend_from_slice(&cont);
    }

    Ok(bytes)
}

/// Formats primary screen + bounded scrollback into VT replay bytes.
///
/// - When `!term.is_alt_screen()`, delegates directly to [`format_vt_replay`]
///   with `include_palette = false`, `append_continuation = false`.
/// - When `term.is_alt_screen()`, performs a single-pass in-process clone via
///   `ghostty_snapshot_encode_alloc` -> `ghostty_snapshot_decoder_new_buf` ->
///   `ghostty_snapshot_decoder_decode` into a silent temporary `Terminal`,
///   exits the alternate screen (`\x1b[?1049l\x1b[?1047l\x1b[?47l`), and
///   formats the primary screen without mutating `term`.
pub fn format_primary_screen_replay(
    term: &Terminal,
    max_scrollback_rows: usize,
) -> Result<Vec<u8>, VtError> {
    if !term.is_alt_screen() {
        return format_vt_replay(term, max_scrollback_rows, false, false);
    }

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    VtError::check(unsafe {
        sys::ghostty_snapshot_encode_alloc(term.raw, ptr::null(), &mut out_ptr, &mut out_len)
    })?;

    struct SnapshotBufGuard {
        ptr: *mut u8,
        len: usize,
    }
    impl Drop for SnapshotBufGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    sys::ghostty_free(ptr::null(), self.ptr, self.len);
                }
            }
        }
    }
    let buf_guard = SnapshotBufGuard {
        ptr: out_ptr,
        len: out_len,
    };
    if buf_guard.ptr.is_null() || buf_guard.len == 0 {
        return Err(VtError::Code(sys::GHOSTTY_INVALID_VALUE));
    }

    let mut dec: sys::GhosttySnapshotDecoder = ptr::null_mut();
    VtError::check(unsafe {
        sys::ghostty_snapshot_decoder_new_buf(
            ptr::null(),
            &mut dec,
            buf_guard.ptr,
            buf_guard.len,
        )
    })?;

    struct DecoderGuard(sys::GhosttySnapshotDecoder);
    impl Drop for DecoderGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    sys::ghostty_snapshot_decoder_free(self.0);
                }
            }
        }
    }
    let dec_guard = DecoderGuard(dec);

    let mut raw_clone: sys::GhosttyTerminal = ptr::null_mut();
    VtError::check(unsafe { sys::ghostty_snapshot_decoder_decode(dec_guard.0, &mut raw_clone) })?;

    // Drop decoder before its borrowed snapshot buffer, freeing both before formatting.
    drop(dec_guard);
    drop(buf_guard);

    if raw_clone.is_null() {
        return Err(VtError::Code(sys::GHOSTTY_INVALID_VALUE));
    }

    let mut tmp = match unsafe { Terminal::from_raw_silent(raw_clone) } {
        Ok(t) => t,
        Err(e) => {
            unsafe {
                sys::ghostty_terminal_free(raw_clone);
            }
            return Err(e);
        }
    };

    tmp.vt_write(b"\x1b[?1049l\x1b[?1047l\x1b[?47l");
    tmp.format_vt_replay(max_scrollback_rows, false, false)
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

fn try_active_grid_ref(
    raw: sys::GhosttyTerminal,
    x: u16,
    y: u32,
) -> Result<Option<sys::GhosttyGridRef>, VtError> {
    let point = sys::GhosttyPoint {
        tag: sys::GHOSTTY_POINT_TAG_ACTIVE,
        value: sys::GhosttyPointValue {
            coordinate: sys::GhosttyPointCoordinate { x, y },
        },
    };
    let mut grid_ref = sys::GhosttyGridRef::default();
    let rc = unsafe { sys::ghostty_terminal_grid_ref(raw, point, &mut grid_ref) };
    if rc == sys::GHOSTTY_SUCCESS {
        Ok(Some(grid_ref))
    } else if rc == sys::GHOSTTY_INVALID_VALUE {
        Ok(None)
    } else {
        Err(VtError::Code(rc))
    }
}

/// Formats the live active screen area (`GHOSTTY_POINT_TAG_ACTIVE`, strictly excluding
/// scrollback regardless of viewport scroll position) as unwrapped, trailing-whitespace-trimmed
/// plain text with `\n` line endings.
pub fn format_plain_active_screen(term: &Terminal) -> Result<String, VtError> {
    let (cols, rows) = term.size();
    if cols == 0 || rows == 0 {
        return Ok(String::new());
    }

    let Some(start_ref) = try_active_grid_ref(term.raw, 0, 0)? else {
        return Ok(String::new());
    };

    let max_col = cols - 1;
    let max_row = (rows - 1) as u32;
    let end_ref = if let Some(r) = try_active_grid_ref(term.raw, max_col, max_row)? {
        r
    } else {
        // Fallback when `(cols - 1, rows - 1)` is temporarily out of bounds (e.g. un-reflowed
        // resize): locate the largest valid active row and binary-search its largest valid column.
        let (valid_y, mut best_ref) = if let Some(r) = try_active_grid_ref(term.raw, 0, max_row)? {
            (max_row, r)
        } else {
            let mut lo = 0u32;
            let mut hi = max_row;
            let mut row_ref = start_ref;
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                if let Some(r) = try_active_grid_ref(term.raw, 0, mid)? {
                    lo = mid;
                    row_ref = r;
                } else {
                    hi = mid;
                }
            }
            (lo, row_ref)
        };

        if valid_y < max_row
            && let Some(r) = try_active_grid_ref(term.raw, max_col, valid_y)?
        {
            best_ref = r;
        } else {
            let mut lo_x = 0u16;
            let mut hi_x = max_col;
            while lo_x + 1 < hi_x {
                let mid = lo_x + (hi_x - lo_x) / 2;
                if let Some(r) = try_active_grid_ref(term.raw, mid, valid_y)? {
                    lo_x = mid;
                    best_ref = r;
                } else {
                    hi_x = mid;
                }
            }
        }
        best_ref
    };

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

    let sel = sys::GhosttySelection {
        start: start_ref,
        end: end_ref,
        rectangle: false,
    };
    let emit = sys::GHOSTTY_FORMATTER_FORMAT_PLAIN;
    let unwrap = true;
    let trim = true;

    unsafe {
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_EMIT,
            (&emit as *const sys::GhosttyFormatterFormat).cast(),
        ))?;
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_UNWRAP,
            (&unwrap as *const bool).cast(),
        ))?;
        VtError::check(sys::ghostty_formatter_set(
            fmt,
            sys::GHOSTTY_FORMATTER_OPT_TRIM,
            (&trim as *const bool).cast(),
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
        if s.contains("\r\n") {
            Ok(s.replace("\r\n", "\n"))
        } else {
            Ok(s)
        }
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
