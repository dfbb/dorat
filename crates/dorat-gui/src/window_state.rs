//! Platform-agnostic desktop window geometry clamping (for `window.json` restore across
//! multi-monitor/disconnected-display setups) and safe allowlisted external URL launching.

use dorat_core::history_format::WindowGeometry;

/// Cascade step in logical points/DIPs applied to additional sibling windows so they do not
/// stack directly over the first window.
pub const WINDOW_CASCADE_STEP: f64 = 28.0;

/// Logical work-area rectangle of a connected display (excluding taskbar, Dock, and menu bar).
///
/// Works identically for top-left (Windows DIPs) and bottom-left (macOS AppKit points) coordinate
/// systems as long as `saved` and `monitors` use the same origin convention.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorWorkArea {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl MonitorWorkArea {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns `true` when all fields are finite and both dimensions are strictly positive.
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    /// Returns `true` when `(px, py)` lies inside this monitor work area.
    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }

    /// Returns the non-negative intersection area between this work area and `(x, y, w, h)`.
    pub fn intersection_area(&self, x: f64, y: f64, w: f64, h: f64) -> f64 {
        let left = self.x.max(x);
        let right = (self.x + self.width).min(x + w);
        let top = self.y.max(y);
        let bottom = (self.y + self.height).min(y + h);
        let iw = (right - left).max(0.0);
        let ih = (bottom - top).max(0.0);
        iw * ih
    }
}

/// Clamps a persisted `WindowGeometry` to the currently connected `monitors`, enforcing the
/// desktop minimum dimensions (`min_w × min_h`, e.g. 80×25) and cascading sibling windows by
/// `+28.0 * cascade_index` wrapped within the chosen monitor work area.
///
/// Rules:
/// - If `monitors` has no valid entries, enforces `width >= min_w`, `height >= min_h`, and applies
///   `+28.0 * cascade_index` to `(x, y)`.
/// - Otherwise checks whether the saved window's center or rectangle intersects any connected
///   monitor work area (picking the monitor containing the center first, or the largest overlap).
/// - If the saved window is off-screen / on a disconnected display (or has non-finite coords),
///   moves it safely onto the primary monitor (`monitors[0]`).
/// - Clamps `(width, height)` into `[min_w.min(monitor.width), monitor.width]` and
///   `[min_h.min(monitor.height), monitor.height]` so the window stays `>= min_w × min_h` unless
///   the monitor itself is smaller, and clamps `(x, y)` so the window and titlebar remain fully
///   accessible inside the monitor work area.
pub fn clamp_geometry_to_monitors(
    saved: &WindowGeometry,
    monitors: &[MonitorWorkArea],
    min_w: f64,
    min_h: f64,
    cascade_index: usize,
) -> WindowGeometry {
    let min_w = if min_w.is_finite() && min_w > 0.0 {
        min_w
    } else {
        1.0
    };
    let min_h = if min_h.is_finite() && min_h > 0.0 {
        min_h
    } else {
        1.0
    };

    let coords_finite = saved.x.is_finite() && saved.y.is_finite();
    let saved_x = if coords_finite { saved.x } else { 0.0 };
    let saved_y = if coords_finite { saved.y } else { 0.0 };
    let saved_w = if saved.width.is_finite() && saved.width > 0.0 {
        saved.width
    } else {
        min_w
    };
    let saved_h = if saved.height.is_finite() && saved.height > 0.0 {
        saved.height
    } else {
        min_h
    };

    let cascade_offset = WINDOW_CASCADE_STEP * (cascade_index as f64);

    let valid_monitors: Vec<MonitorWorkArea> = monitors
        .iter()
        .copied()
        .filter(MonitorWorkArea::is_valid)
        .collect();

    if valid_monitors.is_empty() {
        return WindowGeometry {
            x: saved_x + cascade_offset,
            y: saved_y + cascade_offset,
            width: saved_w.max(min_w),
            height: saved_h.max(min_h),
            maximized: saved.maximized,
            screen_hint: saved.screen_hint.clone(),
        };
    }

    let (monitor, on_connected) = if coords_finite {
        let cx = saved_x + saved_w * 0.5;
        let cy = saved_y + saved_h * 0.5;
        if let Some(&m) = valid_monitors.iter().find(|m| m.contains_point(cx, cy)) {
            (m, true)
        } else {
            let best_overlap = valid_monitors
                .iter()
                .copied()
                .map(|m| (m, m.intersection_area(saved_x, saved_y, saved_w, saved_h)))
                .filter(|(_, area)| *area > 0.0)
                .max_by(|a, b| a.1.total_cmp(&b.1));
            match best_overlap {
                Some((m, _)) => (m, true),
                None => (valid_monitors[0], false),
            }
        }
    } else {
        (valid_monitors[0], false)
    };

    let eff_min_w = min_w.min(monitor.width);
    let eff_min_h = min_h.min(monitor.height);
    let width = saved_w.clamp(eff_min_w, monitor.width);
    let height = saved_h.clamp(eff_min_h, monitor.height);

    let span_x = (monitor.width - width).max(0.0);
    let span_y = (monitor.height - height).max(0.0);
    let max_x = monitor.x + span_x;
    let max_y = monitor.y + span_y;

    let (base_x, base_y) = if on_connected {
        (
            saved_x.clamp(monitor.x, max_x),
            saved_y.clamp(monitor.y, max_y),
        )
    } else {
        (monitor.x + span_x * 0.5, monitor.y + span_y * 0.5)
    };

    let wrap_coord = |base: f64, origin: f64, span: f64| -> f64 {
        let limit = origin + span;
        if cascade_index == 0 || span <= 1e-6 {
            return base.clamp(origin, limit);
        }
        let rel = (base - origin) + cascade_offset;
        let wrapped = if rel <= span {
            rel
        } else {
            rel.rem_euclid(span)
        };
        (origin + wrapped).clamp(origin, limit)
    };

    let x = wrap_coord(base_x, monitor.x, span_x);
    let y = wrap_coord(base_y, monitor.y, span_y);

    WindowGeometry {
        x,
        y,
        width,
        height,
        maximized: saved.maximized,
        screen_hint: saved.screen_hint.clone(),
    }
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() >= prefix.len()
        && input.is_char_boundary(prefix.len())
        && input[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

/// Validates that `url` uses an allowlisted external scheme (`http://`, `https://`, or `mailto:`,
/// matched case-insensitively) and rejects empty strings, whitespace, control characters
/// (`<= 0x1F` or `0x7F`), and disallowed schemes (`file://`, `javascript:`, etc.).
pub fn validate_external_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err("external URL must not be empty".to_string());
    }
    if url.chars().any(|c| {
        c.is_control() || c.is_whitespace() || (c as u32) <= 0x1F || c == '\x7F'
    }) {
        return Err(
            "external URL contains forbidden whitespace or control characters".to_string(),
        );
    }

    if let Some(rest) = strip_ascii_prefix_ignore_case(url, "http://")
        .or_else(|| strip_ascii_prefix_ignore_case(url, "https://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return Err("HTTP(S) URL is missing a host".to_string());
        }
        return Ok(());
    }

    if let Some(rest) = strip_ascii_prefix_ignore_case(url, "mailto:") {
        if rest.is_empty() {
            return Err("mailto URL is missing a recipient".to_string());
        }
        return Ok(());
    }

    Err(
        "external URL scheme is not allowed (only http://, https://, and mailto: are permitted)"
            .to_string(),
    )
}

/// Validates `url` via [`validate_external_url`] and opens it non-blockingly in the OS default
/// handler (`/usr/bin/open -- <url>` on macOS, Win32 `ShellExecuteW("open", ...)` on Windows).
pub fn open_external_url(url: &str) -> Result<(), String> {
    validate_external_url(url)?;

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/usr/bin/open")
            .arg("--")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to launch /usr/bin/open: {e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let wide_url: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide_url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = res.0.addr();
        if code <= 32 {
            return Err(format!("ShellExecuteW failed with code {code}"));
        }
        Ok(())
    }

    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom(x: f64, y: f64, width: f64, height: f64) -> WindowGeometry {
        WindowGeometry {
            x,
            y,
            width,
            height,
            maximized: false,
            screen_hint: None,
        }
    }

    #[test]
    fn clamp_preserves_valid_window_on_connected_secondary_monitor() {
        let monitors = [
            MonitorWorkArea::new(0.0, 0.0, 1920.0, 1040.0),
            MonitorWorkArea::new(1920.0, 0.0, 2560.0, 1400.0),
        ];
        let saved = geom(2100.0, 120.0, 1040.0, 680.0);
        let got = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 0);
        assert_eq!(got, saved);
    }

    #[test]
    fn clamp_moves_disconnected_offscreen_window_into_primary_monitor() {
        // Only primary 1920x1040 remains connected; saved window lived on an unplugged right display.
        let monitors = [MonitorWorkArea::new(0.0, 0.0, 1920.0, 1040.0)];
        let saved = geom(2400.0, 150.0, 1040.0, 680.0);
        let got = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 0);

        assert!(got.x >= 0.0 && got.x + got.width <= 1920.0);
        assert!(got.y >= 0.0 && got.y + got.height <= 1040.0);
        assert_eq!(got.width, 1040.0);
        assert_eq!(got.height, 680.0);
    }

    #[test]
    fn clamp_enforces_min_80x25_dimensions_and_fits_monitor() {
        let monitors = [MonitorWorkArea::new(0.0, 0.0, 1440.0, 900.0)];
        // Saved size smaller than 80x25 minimum (e.g. 680x460).
        let tiny_saved = geom(1200.0, 750.0, 300.0, 200.0);
        let got = clamp_geometry_to_monitors(&tiny_saved, &monitors, 680.0, 460.0, 0);

        assert_eq!(got.width, 680.0);
        assert_eq!(got.height, 460.0);
        // Position must also shift inward so expanded window stays inside monitor bounds.
        assert!(got.x >= 0.0 && got.x + got.width <= 1440.0);
        assert!(got.y >= 0.0 && got.y + got.height <= 900.0);

        // Oversized saved window clamps to monitor work area dimensions.
        let huge_saved = geom(10.0, 10.0, 3000.0, 2000.0);
        let got_huge = clamp_geometry_to_monitors(&huge_saved, &monitors, 680.0, 460.0, 0);
        assert_eq!(got_huge.width, 1440.0);
        assert_eq!(got_huge.height, 900.0);
        assert_eq!(got_huge.x, 0.0);
        assert_eq!(got_huge.y, 0.0);

        // If the monitor itself is smaller than min_w/min_h, clamp safely without panicking.
        let small_monitor = [MonitorWorkArea::new(0.0, 0.0, 600.0, 400.0)];
        let got_small = clamp_geometry_to_monitors(&tiny_saved, &small_monitor, 680.0, 460.0, 0);
        assert_eq!(got_small.width, 600.0);
        assert_eq!(got_small.height, 400.0);
        assert_eq!(got_small.x, 0.0);
        assert_eq!(got_small.y, 0.0);
    }

    #[test]
    fn clamp_cascades_additional_windows_by_28pt_and_wraps_within_monitor() {
        let monitors = [MonitorWorkArea::new(0.0, 0.0, 1280.0, 800.0)];
        let saved = geom(100.0, 80.0, 1040.0, 680.0);

        let w0 = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 0);
        let w1 = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 1);
        let w2 = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 2);
        let w_many = clamp_geometry_to_monitors(&saved, &monitors, 680.0, 460.0, 20);

        assert_eq!((w0.x, w0.y), (100.0, 80.0));
        assert_eq!((w1.x, w1.y), (128.0, 108.0));
        // span_y = 800 - 680 = 120; 80 + 56 = 136 wraps cleanly inside [0, 120].
        assert_eq!(w2.x, 156.0);
        assert!(w2.y >= 0.0 && w2.y + w2.height <= 800.0);
        assert!(w_many.x >= 0.0 && w_many.x + w_many.width <= 1280.0);
        assert!(w_many.y >= 0.0 && w_many.y + w_many.height <= 800.0);
    }

    #[test]
    fn clamp_with_empty_monitors_enforces_min_size_and_cascade() {
        let saved = geom(50.0, 60.0, 200.0, 150.0);
        let got = clamp_geometry_to_monitors(&saved, &[], 680.0, 460.0, 2);
        assert_eq!(got.width, 680.0);
        assert_eq!(got.height, 460.0);
        assert_eq!(got.x, 50.0 + 56.0);
        assert_eq!(got.y, 60.0 + 56.0);
    }

    #[test]
    fn validate_external_url_allows_only_http_https_mailto() {
        assert!(validate_external_url("http://example.com").is_ok());
        assert!(validate_external_url("https://example.com/path?a=1&b=2#frag").is_ok());
        assert!(validate_external_url("HTTPS://EXAMPLE.COM/UPPER").is_ok());
        assert!(validate_external_url("HTTP://localhost:3000/test").is_ok());
        assert!(validate_external_url("mailto:alice@example.com").is_ok());
        assert!(validate_external_url("MAILTO:bob@example.com?subject=Hello%20World").is_ok());
    }

    #[test]
    fn validate_and_open_external_url_reject_disallowed_schemes_and_control_chars() {
        let invalid_cases = [
            "",
            "file:///etc/passwd",
            "FILE:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "data:text/html,<script>alert(1)</script>",
            "ssh://host.example",
            "http://",
            "https:///missing-host",
            "mailto:",
            "https://example.com/with space",
            "https://example.com/\tfoo",
            "https://example.com/\nfoo",
            "https://example.com/\rfoo",
            "https://example.com/\x00foo",
            "https://example.com/\x1ffoo",
            "https://example.com/\x7ffoo",
        ];

        for bad in invalid_cases {
            assert!(
                validate_external_url(bad).is_err(),
                "expected validate_external_url to reject {bad:?}"
            );
            assert!(
                open_external_url(bad).is_err(),
                "expected open_external_url to reject {bad:?} before OS spawn"
            );
        }
    }
}
