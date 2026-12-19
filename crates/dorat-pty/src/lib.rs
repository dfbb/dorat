use std::collections::HashSet;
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

/// Snapshot of the foreground process currently attached to a PTY.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForegroundProcessInfo {
    /// Short process name (basename or executable name), empty when unreadable.
    pub name: String,
    /// Optional script or module hint extracted from `argv` when the foreground
    /// process is a runtime wrapper (`node`, `bun`, `deno`, `python`, `python3`).
    pub script_hint: Option<String>,
    /// `true` when the tab's root shell itself is in the foreground (no active child).
    pub is_shell: bool,
    /// Foreground process group ID (`tcgetpgrp` / `e_tpgid`) when available on Unix.
    pub pgid: Option<u32>,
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

    /// Returns the resolved Windows shell executable path used to spawn the PTY
    /// (for example `pwsh.exe` or `cmd.exe`), or `None` on Unix.
    pub fn shell_exe(&self) -> Option<&str> {
        self.inner.shell_exe()
    }

    /// Returns the current working directory of the foreground process attached
    /// to the PTY on platforms that support OS-level inspection (macOS via
    /// `proc_pidinfo` and Linux via `/proc/<pid>/cwd`). Returns `None` on
    /// unsupported platforms or once the child has exited.
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        self.inner.foreground_cwd()
    }

    /// Best-effort snapshot of the foreground process attached to the PTY.
    ///
    /// Returns `None` once the child process has exited or when the platform
    /// query fails. On Windows, `recognizes` is consulted while walking the
    /// shell's descendant process tree so known agent executables take priority
    /// over generic wrappers or grandchildren.
    pub fn foreground_process(
        &self,
        recognizes: &dyn Fn(&str) -> bool,
    ) -> Option<ForegroundProcessInfo> {
        self.inner.foreground_process(recognizes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeKind {
    Node,
    Bun,
    Deno,
    Python,
}

fn path_basename(raw: &str) -> &str {
    raw.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
}

fn runtime_kind(executable: &str) -> Option<RuntimeKind> {
    let base = path_basename(executable).trim();
    if base.is_empty() {
        return None;
    }
    let lower = base.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    match stem {
        "node" => Some(RuntimeKind::Node),
        "bun" => Some(RuntimeKind::Bun),
        "deno" => Some(RuntimeKind::Deno),
        "python" | "python3" => Some(RuntimeKind::Python),
        other
            if other.strip_prefix("python3.").is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
            }) =>
        {
            Some(RuntimeKind::Python)
        }
        _ => None,
    }
}

#[cfg(unix)]
pub(crate) fn is_runtime_wrapper(name: &str) -> bool {
    runtime_kind(name).is_some()
}

fn runtime_flag_takes_value(runtime: RuntimeKind, arg: &str) -> bool {
    if arg.contains('=') {
        return false;
    }
    match runtime {
        RuntimeKind::Node => matches!(
            arg,
            "-r" | "--require"
                | "--import"
                | "--loader"
                | "--experimental-loader"
                | "-C"
                | "--conditions"
                | "--env-file"
                | "--env-file-if-exists"
                | "--max-old-space-size"
                | "--title"
                | "--redirect-warnings"
                | "--diagnostic-dir"
                | "--input-type"
                | "--icu-data-dir"
                | "--openssl-config"
                | "--dns-result-order"
        ),
        RuntimeKind::Bun => matches!(
            arg,
            "-r" | "--preload"
                | "--cwd"
                | "--env-file"
                | "--config"
                | "--conditions"
                | "--define"
                | "--tsconfig-override"
        ),
        RuntimeKind::Deno => matches!(
            arg,
            "--config"
                | "--import-map"
                | "--lock"
                | "--cert"
                | "--ext"
                | "--location"
                | "--seed"
                | "--v8-flags"
        ),
        RuntimeKind::Python => matches!(arg, "-W" | "-X" | "--check-hash-based-pycs"),
    }
}

fn path_parent_and_basename(path: &str) -> Option<(&str, &str)> {
    let split = path.rfind(['/', '\\'])?;
    let parent = path[..split].trim_end_matches(['/', '\\']);
    let basename = &path[split + 1..];
    (!parent.is_empty() && !basename.is_empty()).then_some((parent, basename))
}

fn bundled_cursor_or_copilot_hint(runtime_path: &str, script_path: &str) -> Option<String> {
    if let (Some((rt_parent, _)), Some((sc_parent, sc_name))) = (
        path_parent_and_basename(runtime_path),
        path_parent_and_basename(script_path),
    ) && sc_name.eq_ignore_ascii_case("index.js")
        && rt_parent.eq_ignore_ascii_case(sc_parent)
    {
        let mut tail = rt_parent
            .rsplit(['/', '\\'])
            .filter(|component| !component.is_empty());
        if let (Some(version), Some(versions), Some(package)) =
            (tail.next(), tail.next(), tail.next())
            && package.eq_ignore_ascii_case("cursor-agent")
            && versions.eq_ignore_ascii_case("versions")
            && !version.trim().is_empty()
        {
            return Some("cursor-agent".to_string());
        }
    }

    let components: Vec<&str> = script_path
        .split(['/', '\\'])
        .filter(|c| !c.is_empty())
        .collect();
    for window in components.windows(3) {
        if window[0].eq_ignore_ascii_case("node_modules")
            && window[1].eq_ignore_ascii_case("@github")
            && window[2].eq_ignore_ascii_case("copilot")
        {
            return Some("copilot".to_string());
        }
    }
    None
}

fn normalize_script_token(token: &str) -> Option<String> {
    let base = path_basename(token).trim();
    if base.is_empty() {
        return None;
    }
    let lower = base.to_ascii_lowercase();
    let stripped = [".mjs", ".cjs", ".mts", ".cts", ".js", ".ts", ".pyw", ".py"]
        .iter()
        .find_map(|ext| {
            if lower.ends_with(ext) && base.len() > ext.len() {
                Some(&base[..base.len() - ext.len()])
            } else {
                None
            }
        })
        .unwrap_or(base);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn normalize_python_module(module: &str) -> Option<String> {
    let trimmed = module.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let root = trimmed.split('.').next().unwrap_or("").trim();
    if root.is_empty() {
        None
    } else {
        Some(root.to_string())
    }
}

/// Extracts a normalized script or module name when `argv` invokes a supported
/// runtime wrapper (`node`, `bun`, `deno`, `python`, `python3`).
///
/// Returns `None` for non-runtime executables, bare REPL invocations, inline
/// script flags (`-e`/`--eval`/`-p`/`--print`/`-c`/`deno eval`), or malformed
/// argument lists.
pub fn extract_runtime_script_hint(argv: &[&str]) -> Option<String> {
    let first = *argv.first()?;
    let runtime = runtime_kind(first)?;

    let mut i = 1usize;
    let mut allow_subcommand = matches!(runtime, RuntimeKind::Bun | RuntimeKind::Deno);

    while i < argv.len() {
        let arg = argv[i];
        if arg.is_empty() || arg == "-" {
            return None;
        }

        if arg == "--" {
            return argv.get(i + 1).and_then(|s| {
                if runtime == RuntimeKind::Node
                    && let Some(bundled) = bundled_cursor_or_copilot_hint(first, s)
                {
                    return Some(bundled);
                }
                normalize_script_token(s)
            });
        }

        if matches!(arg, "-e" | "--eval" | "-p" | "--print" | "-c")
            || arg.starts_with("--eval=")
            || arg.starts_with("--print=")
            || arg.starts_with("-e=")
            || arg.starts_with("-c=")
        {
            return None;
        }

        if runtime == RuntimeKind::Python {
            if arg == "-m" {
                let module = argv.get(i + 1).copied()?;
                return normalize_python_module(module);
            }
            if let Some(rest) = arg.strip_prefix("-m")
                && !rest.is_empty()
            {
                return normalize_python_module(rest);
            }
            if arg.starts_with("-c") && !arg.starts_with("--") {
                return None;
            }
        }

        if arg.starts_with('-') {
            if runtime_flag_takes_value(runtime, arg) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if allow_subcommand {
            allow_subcommand = false;
            if arg == "run" {
                i += 1;
                continue;
            }
            if runtime == RuntimeKind::Deno && arg == "eval" {
                return None;
            }
        }

        if runtime == RuntimeKind::Node
            && let Some(bundled) = bundled_cursor_or_copilot_hint(first, arg)
        {
            return Some(bundled);
        }

        return normalize_script_token(arg);
    }

    None
}

/// Parses macOS `sysctl([CTL_KERN, KERN_PROCARGS2, pid])` output into `argv[0..argc]`.
///
/// Expected layout: native-endian `i32` `argc`, followed by `exec_path\0`,
/// followed by zero or more contiguous `\0` alignment padding bytes, followed
/// by `argc` NUL-terminated `argv` strings (and trailing `envp` entries, which
/// are ignored). Safely handles truncated buffers (e.g. `ENOMEM` prefixes) by
/// returning any complete NUL-terminated `argv` entries parsed before truncation.
pub fn parse_macos_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if argc <= 0 {
        return None;
    }
    let argc = argc as usize;

    let exec_nul = buf[4..].iter().position(|&b| b == 0)?;
    let mut pos = 4 + exec_nul + 1;

    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    if pos >= buf.len() {
        return None;
    }

    let mut args = Vec::with_capacity(argc.min(64));
    while args.len() < argc && pos < buf.len() {
        let Some(rel_nul) = buf[pos..].iter().position(|&b| b == 0) else {
            break;
        };
        let end = pos + rel_nul;
        args.push(String::from_utf8_lossy(&buf[pos..end]).into_owned());
        pos = end + 1;
    }

    if args.is_empty() { None } else { Some(args) }
}

/// Returns `true` for Windows ConPTY / shell background infrastructure helpers that may stay
/// alive as child processes of an otherwise idle shell and should not trigger active-process
/// close confirmation unless explicitly matched by `recognizes`.
pub fn is_windows_shell_helper_process(exe: &str) -> bool {
    let base = exe
        .trim()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "conhost.exe"
            | "openconsole.exe"
            | "winpty-agent.exe"
            | "ssh-agent.exe"
            | "gpg-agent.exe"
            | "git-credential-manager.exe"
            | "pageant.exe"
    )
}

/// Breadth-first descendant selector for Windows Toolhelp32 process snapshots.
///
/// Walks descendants of `shell_pid` up to `max_depth = 16` while guarding
/// against cycles caused by PID reuse. Prefers the first descendant (in BFS
/// order) matching `recognizes`; otherwise returns the deepest non-helper
/// descendant with `is_shell = false`, or `is_shell = true` when the shell has
/// no active user descendants.
pub fn select_windows_descendant(
    shell_pid: u32,
    entries: &[(u32, u32, &str)],
    recognizes: &dyn Fn(&str) -> bool,
) -> ForegroundProcessInfo {
    const MAX_DEPTH: u8 = 16;

    if shell_pid == 0 || entries.is_empty() {
        return ForegroundProcessInfo {
            name: String::new(),
            script_hint: None,
            is_shell: true,
            pgid: None,
        };
    }

    let mut depths = vec![0u8; entries.len()];
    let mut visited_pids = HashSet::new();
    visited_pids.insert(shell_pid);

    let mut frontier = HashSet::new();
    frontier.insert(shell_pid);

    for depth in 1..=MAX_DEPTH {
        let mut next_frontier = HashSet::new();
        for (i, &(pid, parent_pid, _)) in entries.iter().enumerate() {
            if depths[i] != 0 || pid == 0 {
                continue;
            }
            if frontier.contains(&parent_pid) && visited_pids.insert(pid) {
                depths[i] = depth;
                next_frontier.insert(pid);
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }

    let mut deepest: Option<(u8, &str)> = None;
    for depth in 1..=MAX_DEPTH {
        let mut found_at_depth = false;
        for (i, &(_, _, exe)) in entries.iter().enumerate() {
            if depths[i] != depth {
                continue;
            }
            found_at_depth = true;
            if recognizes(exe) {
                return ForegroundProcessInfo {
                    name: exe.to_string(),
                    script_hint: None,
                    is_shell: false,
                    pgid: None,
                };
            }
            if !is_windows_shell_helper_process(exe)
                && deepest.is_none_or(|(best_depth, _)| depth > best_depth)
            {
                deepest = Some((depth, exe));
            }
        }
        if !found_at_depth {
            break;
        }
    }

    if let Some((_, exe)) = deepest {
        ForegroundProcessInfo {
            name: exe.to_string(),
            script_hint: None,
            is_shell: false,
            pgid: None,
        }
    } else {
        ForegroundProcessInfo {
            name: String::new(),
            script_hint: None,
            is_shell: true,
            pgid: None,
        }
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
