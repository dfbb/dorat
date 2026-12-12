use std::io;
use std::path::PathBuf;

#[cfg(unix)]
mod posix;
pub mod shell_hook;
#[cfg(windows)]
mod windows;

/// Logical character grid size and unscaled physical cell dimensions in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub cell_w_px: u32,
    pub cell_h_px: u32,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
        }
    }
}

/// Options for spawning a child process inside a native PTY.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PtySpawnOpts {
    /// Explicit shell/executable path. When `None` (or empty), spawns the
    /// platform default shell (on Unix: login shell from `$SHELL` or `/bin/sh`
    /// with leading `-` in `argv[0]`; on Windows: `pwsh.exe`, then
    /// `powershell.exe`, then `%COMSPEC%` / `cmd.exe`).
    pub shell: Option<String>,
    /// Additional arguments passed after `argv[0]`.
    pub args: Vec<String>,
    /// Initial working directory. Falls back to the user's home directory if
    /// absent or inaccessible.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables merged on top of the inherited environment
    /// and dorat defaults (`TERM`, `COLORTERM`, `TERM_PROGRAM`).
    pub env: Vec<(String, String)>,
    /// Initial PTY grid dimensions.
    pub size: PtySize,
    /// Optional stable tab identifier exported to the child shell as `DORAT_TAB_ID`.
    pub tab_id: Option<String>,
    /// Optional per-tab isolated shell history file path.
    pub history_file: Option<PathBuf>,
    /// Maximum history entries retained in `history_file` (`0` disables shell
    /// history hook injection).
    pub history_max_entries: usize,
}

/// Process termination status delivered after PTY output has been drained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyExitStatus {
    /// Exit code (`0..=255` on normal exit, or `128 + sig` when terminated by a
    /// POSIX signal).
    pub code: i32,
    /// POSIX signal name (e.g. `"SIGKILL"`, `"SIGTERM"`) when terminated by a
    /// signal, or `None` for normal exit.
    pub signal: Option<String>,
}

impl PtyExitStatus {
    /// Returns `true` only for a clean, non-signaled exit with code `0`.
    pub fn is_clean_zero(&self) -> bool {
        self.code == 0 && self.signal.is_none()
    }
}

/// Messages delivered sequentially to the `on_output` callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyOutputMsg {
    /// Raw bytes read from the PTY master / ConPTY output pipe.
    Data(Vec<u8>),
    /// Final exit notification emitted only after pending PTY output has been
    /// drained (or the post-exit drain window expires).
    Exited(PtyExitStatus),
}

/// Thread-safe handle owning a spawned native PTY session.
pub struct PtyHandle {
    #[cfg(unix)]
    inner: posix::PosixPty,
    #[cfg(windows)]
    inner: windows::WindowsPty,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PtyHandle>();
};

impl PtyHandle {
    /// Writes all bytes to the PTY input side.
    pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
        self.inner.write_all(data)
    }

    /// Resizes the PTY grid and notifies the child process.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        self.inner.resize(size)
    }

    /// Terminates the PTY child process (Unix: `SIGHUP` to `-pgid`, 300ms grace,
    /// then `SIGKILL`; Windows: close pseudoconsole, 1000ms grace, then
    /// `TerminateProcess` + `CancelIoEx`).
    pub fn kill(&self) -> io::Result<()> {
        self.inner.kill()
    }

    /// Signals blocked I/O operations (`write_all` and background reader) to
    /// abort immediately so closing a tab cannot deadlock threads holding an
    /// `Arc<PtyHandle>`. Idempotent and safe to call multiple times.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }

    /// Returns `true` on Windows when bundled `_internal\conpty.dll` /
    /// `_internal\OpenConsole.exe` could not be loaded and system
    /// `kernel32.dll` ConPTY fallback is active. Always `false` on Unix.
    pub fn is_conpty_fallback(&self) -> bool {
        self.inner.is_conpty_fallback()
    }

    /// Returns the OS process ID of the spawned child process.
    pub fn child_pid(&self) -> u32 {
        self.inner.child_pid()
    }

    /// Returns the current working directory of the foreground process attached
    /// to the PTY on platforms that support OS-level inspection (currently macOS
    /// via `proc_pidinfo`). Returns `None` on unsupported platforms or once the
    /// child has exited.
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        self.inner.foreground_cwd()
    }
}

/// Spawns a child process attached to a native PTY and streams output + exit
/// notifications to `on_output` on a dedicated background reader thread.
pub fn spawn_pty<F>(opts: PtySpawnOpts, on_output: F) -> io::Result<PtyHandle>
where
    F: FnMut(PtyOutputMsg) + Send + 'static,
{
    #[cfg(unix)]
    {
        let inner = posix::PosixPty::spawn(opts, on_output)?;
        Ok(PtyHandle { inner })
    }
    #[cfg(windows)]
    {
        let inner = windows::WindowsPty::spawn(opts, on_output)?;
        Ok(PtyHandle { inner })
    }
}
