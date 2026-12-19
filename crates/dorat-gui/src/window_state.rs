//! Platform-agnostic desktop window geometry clamping (for `window.json` restore across
//! multi-monitor/disconnected-display setups), safe allowlisted external URL launching, and
//! safety-gated local file/directory opening.

use std::path::Path;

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

/// Strategy returned by [`classify_local_open_path`] indicating how a validated local filesystem
/// target may be opened safely without silently executing untrusted payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalOpenStrategy {
    /// Open the file or directory with the operating system's default handler.
    DefaultApp,
    /// Reveal the item in the OS file manager (e.g. Finder via `/usr/bin/open -R --`) instead of
    /// directly launching an executable bundle, script, or extensionless `+x` binary.
    RevealInFileManager,
}

const WINDOWS_DANGEROUS_EXTENSIONS: &[&str] = &[
    "exe", "bat", "cmd", "com", "msi", "ps1", "vbs", "vbe", "wsf", "wsh", "scr", "pif", "lnk",
    "hta", "cpl", "reg", "inf",
];

const MACOS_REVEAL_ONLY_EXTENSIONS: &[&str] = &[
    "app", "command", "pkg", "dmg", "workflow", "action", "scpt",
];

fn path_has_forbidden_control_chars(path: &Path) -> bool {
    if let Some(s) = path.to_str() {
        return s
            .chars()
            .any(|c| c.is_control() || (c as u32) <= 0x1F || c == '\x7F');
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str()
            .as_bytes()
            .iter()
            .any(|&b| b <= 0x1F || b == 0x7F)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .any(|u| u <= 0x1F || u == 0x7F)
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        false
    }
}

fn is_unix_executable_metadata(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn classify_local_open_target(
    path: &Path,
    is_file: bool,
    is_unix_executable: bool,
) -> Result<LocalOpenStrategy, String> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if is_file && WINDOWS_DANGEROUS_EXTENSIONS.contains(&lower.as_str()) {
            return Err(format!(
                "refusing to execute local file with dangerous extension .{lower}"
            ));
        }
        if MACOS_REVEAL_ONLY_EXTENSIONS.contains(&lower.as_str()) {
            return Ok(LocalOpenStrategy::RevealInFileManager);
        }
        return Ok(LocalOpenStrategy::DefaultApp);
    }

    if is_file && is_unix_executable {
        return Ok(LocalOpenStrategy::RevealInFileManager);
    }

    Ok(LocalOpenStrategy::DefaultApp)
}

/// Validates that `path` is an existing, absolute, control-character-free local filesystem path
/// and determines a safe [`LocalOpenStrategy`]:
/// - Rejects empty paths, relative paths, control characters / NUL bytes, and non-existent paths.
/// - Rejects Windows executable/script extensions (`.exe`, `.bat`, `.cmd`, `.com`, `.msi`, `.ps1`,
///   `.vbs`, `.vbe`, `.wsf`, `.wsh`, `.scr`, `.pif`, `.lnk`, `.hta`, `.cpl`, `.reg`, `.inf`).
/// - Downgrades macOS executable bundles/scripts (`.app`, `.command`, `.pkg`, `.dmg`, `.workflow`,
///   `.action`, `.scpt`) and extensionless Unix `+x` regular files to
///   [`LocalOpenStrategy::RevealInFileManager`].
/// - Permits normal files (`.rs`, `.md`, `.ts`, `.json`, `.png`, `.pdf`, `.txt`, `.toml`, `.sh`,
///   etc.) and directories via [`LocalOpenStrategy::DefaultApp`].
pub fn classify_local_open_path(path: &Path) -> Result<LocalOpenStrategy, String> {
    if path.as_os_str().is_empty() {
        return Err("local path must not be empty".to_string());
    }
    if path_has_forbidden_control_chars(path) {
        return Err("local path contains forbidden control characters".to_string());
    }
    if !path.is_absolute() {
        return Err("local path must be absolute".to_string());
    }

    let meta = std::fs::metadata(path)
        .map_err(|e| format!("local path does not exist or is inaccessible: {e}"))?;
    let is_file = meta.is_file();
    let is_unix_exec = is_unix_executable_metadata(&meta);

    let primary = classify_local_open_target(path, is_file, is_unix_exec)?;
    if let Ok(canonical) = std::fs::canonicalize(path)
        && canonical != path
    {
        let resolved = classify_local_open_target(&canonical, is_file, is_unix_exec)?;
        if primary == LocalOpenStrategy::RevealInFileManager
            || resolved == LocalOpenStrategy::RevealInFileManager
        {
            return Ok(LocalOpenStrategy::RevealInFileManager);
        }
    }
    Ok(primary)
}

/// Validates `path` via [`classify_local_open_path`] and opens (or safely reveals) it using the
/// native OS API (`/usr/bin/open [--|-R --]` on macOS, Win32 `ShellExecuteW` directly on Windows;
/// never shells out to `cmd /C start`).
pub fn open_local_path(path: &Path) -> Result<(), String> {
    let strategy = classify_local_open_path(path)?;

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let mut cmd = Command::new("/usr/bin/open");
        if strategy == LocalOpenStrategy::RevealInFileManager {
            cmd.arg("-R");
        }
        let mut child = cmd
            .arg("--")
            .arg(path)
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
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let target = match strategy {
            LocalOpenStrategy::DefaultApp => path,
            LocalOpenStrategy::RevealInFileManager => path.parent().unwrap_or(path),
        };
        let wide_path: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide_path.as_ptr()),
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
        let _ = strategy;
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

    struct TempTestDir(std::path::PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dorat-window-state-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_local_open_path_safety_gate_blocks_windows_executables_and_reveals_macos_bundles() {
        let tmp = TempTestDir::new("safety-gate");

        // 1. Invalid paths: empty, relative, control chars, non-existent.
        assert!(classify_local_open_path(Path::new("")).is_err());
        assert!(classify_local_open_path(Path::new("relative/file.rs")).is_err());
        assert!(classify_local_open_path(&tmp.path().join("missing.rs")).is_err());
        assert!(classify_local_open_path(&tmp.path().join("bad\nname.txt")).is_err());
        assert!(classify_local_open_path(&tmp.path().join("bad\x1bname.txt")).is_err());
        assert!(classify_local_open_path(&tmp.path().join("bad\x7fname.txt")).is_err());
        assert!(open_local_path(Path::new("relative/file.rs")).is_err());
        assert!(open_local_path(&tmp.path().join("missing.rs")).is_err());

        // 2. Normal files (including spaces and .sh scripts) and plain directories -> DefaultApp.
        let sub_dir = tmp.path().join("nested_dir");
        std::fs::create_dir_all(&sub_dir).unwrap();
        assert_eq!(
            classify_local_open_path(&sub_dir).unwrap(),
            LocalOpenStrategy::DefaultApp
        );

        for name in [
            "main.rs",
            "README.md",
            "My Report.pdf",
            "config.toml",
            "deploy.sh",
            "Makefile",
            ".gitignore",
        ] {
            let file = tmp.path().join(name);
            std::fs::write(&file, b"ok").unwrap();
            assert_eq!(
                classify_local_open_path(&file).unwrap(),
                LocalOpenStrategy::DefaultApp,
                "expected DefaultApp for {name}"
            );
        }

        // 3. Windows dangerous executable extensions (case-insensitive) -> Err.
        for ext in [
            "exe", "EXE", "bat", "cmd", "com", "msi", "ps1", "vbs", "vbe", "wsf", "wsh", "scr",
            "pif", "lnk", "hta", "cpl", "reg", "inf",
        ] {
            let file = tmp.path().join(format!("payload.{ext}"));
            std::fs::write(&file, b"binary").unwrap();
            let err = classify_local_open_path(&file)
                .expect_err(&format!("expected Err for .{ext}"));
            assert!(
                err.contains("refusing to execute"),
                "unexpected error message for .{ext}: {err}"
            );
            assert!(open_local_path(&file).is_err());
        }

        // 4. macOS dangerous bundles/scripts -> RevealInFileManager.
        let app_bundle = tmp.path().join("Installer.app");
        std::fs::create_dir_all(&app_bundle).unwrap();
        assert_eq!(
            classify_local_open_path(&app_bundle).unwrap(),
            LocalOpenStrategy::RevealInFileManager
        );
        let workflow_bundle = tmp.path().join("Task.workflow");
        std::fs::create_dir_all(&workflow_bundle).unwrap();
        assert_eq!(
            classify_local_open_path(&workflow_bundle).unwrap(),
            LocalOpenStrategy::RevealInFileManager
        );
        for name in [
            "run.command",
            "RUN.COMMAND",
            "setup.pkg",
            "archive.dmg",
            "macro.action",
            "script.scpt",
        ] {
            let file = tmp.path().join(name);
            std::fs::write(&file, b"payload").unwrap();
            assert_eq!(
                classify_local_open_path(&file).unwrap(),
                LocalOpenStrategy::RevealInFileManager,
                "expected RevealInFileManager for {name}"
            );
        }

        // 5. Pure cross-platform helper covers extensionless +x binary even on non-Unix hosts.
        assert_eq!(
            classify_local_open_target(Path::new("/usr/local/bin/tool"), true, true).unwrap(),
            LocalOpenStrategy::RevealInFileManager
        );
        assert_eq!(
            classify_local_open_target(Path::new("/usr/local/bin/tool"), true, false).unwrap(),
            LocalOpenStrategy::DefaultApp
        );
        assert_eq!(
            classify_local_open_target(Path::new("/usr/local/bin"), false, true).unwrap(),
            LocalOpenStrategy::DefaultApp
        );

        // 6. Real Unix +x extensionless regular file -> RevealInFileManager, while +x .sh stays DefaultApp.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let bin_file = tmp.path().join("compiled_tool");
            std::fs::write(&bin_file, b"#!/bin/sh\necho hi\n").unwrap();
            std::fs::set_permissions(&bin_file, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                classify_local_open_path(&bin_file).unwrap(),
                LocalOpenStrategy::RevealInFileManager
            );

            let sh_file = tmp.path().join("editable.sh");
            std::fs::write(&sh_file, b"#!/bin/sh\necho hi\n").unwrap();
            std::fs::set_permissions(&sh_file, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                classify_local_open_path(&sh_file).unwrap(),
                LocalOpenStrategy::DefaultApp
            );
        }

        // 7. Existing external URL allowlist still strictly rejects file://.
        assert!(validate_external_url("file:///tmp/README.md").is_err());
    }
}
