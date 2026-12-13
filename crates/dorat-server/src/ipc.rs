use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dorat_core::local_ipc_endpoint;
use dorat_core::protocol::{
    ClientControl, ServerControl, WireFrame, read_ipc_frame, write_ipc_frame,
};
use tokio::task::JoinSet;

use crate::ServerError;
use crate::manager::{ServerManager, ServerOpts};

const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(5);
const REPLACE_POLL_INTERVAL: Duration = Duration::from_millis(15);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const ADMIN_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const REPLACE_GRACEFUL_TIMEOUT: Duration = Duration::from_millis(2500);
const REPLACE_FORCE_TIMEOUT: Duration = Duration::from_millis(2500);

#[cfg(any(unix, test))]
fn is_dorat_exe_basename(path: &str) -> bool {
    let clean = path.trim().trim_matches('"').trim_matches('\'');
    if clean.is_empty() {
        return false;
    }
    let basename = clean.rsplit(['/', '\\']).next().unwrap_or(clean);
    basename == "dorat" || basename.eq_ignore_ascii_case("dorat.exe")
}

/// Strictly verifies a parsed null-separated `(exec_path, argv)` belongs to a `dorat server`
/// daemon process (exactly 2 args: `<.../>dorat` and `server`), preventing false positives from
/// commands like `ssh host /path/to/dorat server` or `grep /path/to/dorat server`.
#[cfg(any(unix, test))]
pub(crate) fn is_dorat_server_argv(exec_path: Option<&str>, argv: &[&str]) -> bool {
    if argv.len() != 2 || argv[1] != "server" {
        return false;
    }
    if !is_dorat_exe_basename(argv[0]) {
        return false;
    }
    if let Some(exec) = exec_path
        && !exec.trim().is_empty()
        && !is_dorat_exe_basename(exec)
    {
        return false;
    }
    true
}

#[cfg(any(unix, test))]
fn paths_refer_to_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Returns `true` iff a candidate server process's environment targets the same `state_dir`
/// as the newly launching server (so default servers NEVER terminate isolated `DORAT_STATE_DIR`
/// test/profile instances).
#[cfg(any(unix, test))]
pub(crate) fn env_matches_target_state_dir(
    envp: &[&str],
    target_state_dir: &Path,
    target_is_default: bool,
) -> bool {
    let mut found_state_dir: Option<&str> = None;
    for entry in envp {
        if let Some(val) = entry.strip_prefix("DORAT_STATE_DIR=") {
            found_state_dir = Some(val.trim());
        }
    }
    match found_state_dir {
        Some(val) if !val.is_empty() => paths_refer_to_same_dir(Path::new(val), target_state_dir),
        _ => target_is_default,
    }
}

/// Parses Darwin `KERN_PROCARGS2` buffer into `(exec_path, argv, envp)`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_procargs2(buf: &[u8]) -> Option<(String, Vec<String>, Vec<String>)> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if !(1..=1024).contains(&argc) {
        return None;
    }
    let mut pos = 4usize;

    // 1. NUL-terminated exec_path
    let exec_end = pos + buf[pos..].iter().position(|&b| b == 0)?;
    let exec_path = String::from_utf8_lossy(&buf[pos..exec_end]).into_owned();
    pos = exec_end + 1;

    // 2. Skip NUL padding bytes between exec_path and argv[0]
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }

    // 3. Read `argc` NUL-terminated argv strings
    let mut argv = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if pos >= buf.len() {
            return None;
        }
        let end = pos + buf[pos..].iter().position(|&b| b == 0)?;
        argv.push(String::from_utf8_lossy(&buf[pos..end]).into_owned());
        pos = end + 1;
    }

    // 4. Read remaining NUL-terminated envp strings (`KEY=VALUE`)
    let mut envp = Vec::new();
    while pos < buf.len() {
        let Some(rel_end) = buf[pos..].iter().position(|&b| b == 0) else {
            break;
        };
        if rel_end == 0 {
            break;
        }
        envp.push(String::from_utf8_lossy(&buf[pos..pos + rel_end]).into_owned());
        pos += rel_end + 1;
    }

    Some((exec_path, argv, envp))
}

pub(crate) async fn wait_for_remote_port_released(config_path: &Path, timeout: Duration) {
    let (cfg, _) = dorat_core::config::load_config_lenient(config_path);
    if !cfg.remote.enabled || cfg.remote.port == 0 {
        return;
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], cfg.remote.port));
    let deadline = Instant::now() + timeout;
    loop {
        match std::net::TcpListener::bind(addr) {
            Ok(probe) => {
                drop(probe);
                return;
            }
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
            }
            Err(e) => {
                tracing::warn!(
                    addr = %addr,
                    error = %e,
                    "timed out waiting for previous server's remote HTTP port to release"
                );
                return;
            }
        }
    }
}

/// Starts the full `dorat server` daemon (local IPC listener, background compression,
/// config hot-reload watcher, and optional remote HTTP/WS listener) and runs until shutdown.
///
/// When `opts.replace_existing` is `true`, terminates any previously running `dorat server`
/// targeting the same `state_dir` BEFORE acquiring the lock and constructing `ServerManager`
/// (so the new server reads the freshly persisted `state.json`). Local IPC binds only after
/// `ServerManager::new()` succeeds and immediately enters `accept()`, while background remote
/// HTTP/tunnel/config-watcher services initialize asynchronously without blocking local clients.
pub async fn run_server(opts: ServerOpts) -> Result<(), ServerError> {
    #[cfg(unix)]
    {
        let replaced_previous = if opts.replace_existing {
            unix_impl::terminate_previous_servers(&opts).await
        } else {
            false
        };
        let lock_guard =
            unix_impl::acquire_unix_lock_with_retry(&opts.state_dir, opts.replace_existing)
                .await?;
        let manager = ServerManager::new(opts.clone())?;
        let (listener, ipc_guard) = unix_impl::bind_unix_listener(lock_guard)?;
        unix_impl::run_unix_server_with_listener(
            manager,
            opts,
            listener,
            ipc_guard,
            replaced_previous,
        )
        .await
    }
    #[cfg(windows)]
    {
        let replaced_previous = if opts.replace_existing {
            windows_impl::terminate_previous_servers(&opts).await
        } else {
            false
        };
        let (server, sd, pid_guard) =
            windows_impl::acquire_windows_pipe_with_retry(&opts.state_dir, opts.replace_existing)
                .await?;
        let manager = ServerManager::new(opts.clone())?;
        windows_impl::run_windows_server_with_pipe(
            manager,
            opts,
            server,
            sd,
            pid_guard,
            replaced_previous,
        )
        .await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let manager = ServerManager::new(opts.clone())?;
        run_server_with_manager(manager, opts).await
    }
}

/// Runs the local IPC listener and background services using a pre-constructed `ServerManager`.
pub async fn run_server_with_manager(
    manager: Arc<ServerManager>,
    opts: ServerOpts,
) -> Result<(), ServerError> {
    #[cfg(unix)]
    {
        unix_impl::run_unix_server(manager, opts).await
    }
    #[cfg(windows)]
    {
        windows_impl::run_windows_server(manager, opts).await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (manager, opts);
        Err(ServerError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "local IPC server is only supported on Unix and Windows",
        )))
    }
}

/// Checks whether a local `dorat server` instance is currently listening for `state_dir`.
pub fn is_local_server_running(state_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        unix_impl::is_running(state_dir)
    }
    #[cfg(windows)]
    {
        windows_impl::is_running(state_dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state_dir;
        false
    }
}

/// Resolves the `DORAT_HISTORY_DIR` value to propagate when spawning a detached server for `state_dir`.
///
/// When `state_dir` matches the ambient `dorat_core::state_dir()`, delegates to
/// `dorat_core::ipc_path::history_dir(None)` so default GUI and detached server both share
/// `~/.dorat/history` (preventing the `~/.dorat/history` vs `~/.local/state/dorat/history` split
/// caused by setting `DORAT_STATE_DIR` on the child process). When `state_dir` is an explicit
/// custom override (e.g. an isolated test temp dir), passes `Some(state_dir)` so history stays
/// isolated inside `<state_dir>/history` unless `DORAT_HISTORY_DIR` is explicitly set.
pub(crate) fn resolve_detached_history_dir(state_dir: &Path) -> PathBuf {
    let default_state = dorat_core::state_dir();
    if state_dir == default_state {
        dorat_core::ipc_path::history_dir(None)
    } else {
        dorat_core::ipc_path::history_dir(Some(state_dir))
    }
}

/// Ensures a background `dorat server` is running for `state_dir`, automatically propagating
/// `DORAT_HISTORY_DIR` alongside `DORAT_STATE_DIR` so GUI and server share the same history root.
pub fn ensure_local_server_running(state_dir: &Path, exe: &Path) -> Result<(), ServerError> {
    let history_dir = resolve_detached_history_dir(state_dir);
    ensure_local_server_running_with_history_dir(state_dir, &history_dir, exe)
}

/// Ensures a background `dorat server` is running for `(state_dir, history_dir)`.
///
/// If no server is currently reachable, spawns `<exe> server` detached from the
/// current terminal/session (`setsid` on Unix; `DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB`
/// on Windows) with explicit `DORAT_STATE_DIR` and `DORAT_HISTORY_DIR` environment variables,
/// and polls until the local IPC endpoint accepts connections.
pub fn ensure_local_server_running_with_history_dir(
    state_dir: &Path,
    history_dir: &Path,
    exe: &Path,
) -> Result<(), ServerError> {
    if is_local_server_running(state_dir) {
        return Ok(());
    }

    std::fs::create_dir_all(state_dir)?;
    std::fs::create_dir_all(history_dir)?;
    let mut child = spawn_detached_server(state_dir, history_dir, exe)?;

    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if is_local_server_running(state_dir) {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            // Another instance may have won the startup race.
            if is_local_server_running(state_dir) {
                return Ok(());
            }
            return Err(ServerError::SpawnFailed(format!(
                "background server exited prematurely with status {status}"
            )));
        }
        std::thread::sleep(STARTUP_POLL_INTERVAL);
    }

    if is_local_server_running(state_dir) {
        return Ok(());
    }
    Err(ServerError::StartupTimeout)
}

/// Sends a single local IPC admin control command (`QueryServerStatus`, `ShutdownServer`,
/// `RequestNewLocalWindow`, etc.) to the running daemon and awaits its `ServerControl` reply.
pub async fn send_server_admin_cmd(
    state_dir: &Path,
    cmd: ClientControl,
) -> Result<ServerControl, ServerError> {
    #[cfg(unix)]
    {
        unix_impl::send_admin_cmd(state_dir, cmd).await
    }
    #[cfg(windows)]
    {
        windows_impl::send_admin_cmd(state_dir, cmd).await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state_dir, cmd);
        Err(ServerError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "local IPC client is only supported on Unix and Windows",
        )))
    }
}

fn spawn_detached_server(
    state_dir: &Path,
    history_dir: &Path,
    exe: &Path,
) -> Result<std::process::Child, ServerError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(exe);
        cmd.arg("server")
            .env("DORAT_STATE_DIR", state_dir)
            .env("DORAT_HISTORY_DIR", history_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid()` is async-signal-safe and detaches the daemon into its own session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
            .map_err(|e| ServerError::SpawnFailed(e.to_string()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

        let build_cmd = |flags: u32| {
            let mut cmd = Command::new(exe);
            cmd.arg("server")
                .env("DORAT_STATE_DIR", state_dir)
                .env("DORAT_HISTORY_DIR", history_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags);
            cmd
        };

        match build_cmd(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB).spawn() {
            Ok(child) => Ok(child),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => build_cmd(DETACHED_PROCESS)
                .spawn()
                .map_err(|err| ServerError::SpawnFailed(err.to_string())),
            Err(e) => Err(ServerError::SpawnFailed(e.to_string())),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state_dir, history_dir, exe);
        Err(ServerError::SpawnFailed(
            "unsupported platform for detached server spawn".to_string(),
        ))
    }
}

async fn drain_connection_tasks(tasks: &mut JoinSet<()>) {
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while !tasks.is_empty() {
        let now = Instant::now();
        if now >= deadline {
            tasks.abort_all();
            break;
        }
        if tokio::time::timeout(deadline - now, tasks.join_next())
            .await
            .is_err()
        {
            tasks.abort_all();
            break;
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use std::collections::BTreeSet;
    use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    pub(super) struct UnixLockGuard {
        sock_path: PathBuf,
        lock_file: File,
    }

    pub(super) struct UnixIpcGuard {
        sock_path: PathBuf,
        _lock_file: File,
    }

    impl Drop for UnixIpcGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    fn ensure_secure_ipc_parent_dir(parent: &Path) -> Result<(), ServerError> {
        // Pre-check before DirBuilder so a pre-existing symlink is never followed.
        if let Ok(existing) = fs::symlink_metadata(parent) {
            let ft = existing.file_type();
            if ft.is_symlink() || !ft.is_dir() {
                return Err(ServerError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to use unsafe IPC parent path (not a real directory): {}",
                        parent.display()
                    ),
                )));
            }
        }

        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;

        let meta = fs::symlink_metadata(parent)?;
        let ft = meta.file_type();
        let euid = unsafe { libc::geteuid() };
        if ft.is_symlink() || !ft.is_dir() || meta.uid() != euid {
            return Err(ServerError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "IPC parent directory failed security check (symlink={}, is_dir={}, owner_uid={}, expected_uid={}): {}",
                    ft.is_symlink(),
                    ft.is_dir(),
                    meta.uid(),
                    euid,
                    parent.display()
                ),
            )));
        }

        if (meta.mode() & 0o777) != 0o700 {
            fs::set_permissions(parent, Permissions::from_mode(0o700))?;
            let post_meta = fs::symlink_metadata(parent)?;
            let post_ft = post_meta.file_type();
            if post_ft.is_symlink()
                || !post_ft.is_dir()
                || post_meta.uid() != euid
                || (post_meta.mode() & 0o777) != 0o700
            {
                return Err(ServerError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "IPC parent directory failed post-chmod security check: {}",
                        parent.display()
                    ),
                )));
            }
        }

        Ok(())
    }

    fn acquire_unix_lock(state_dir: &Path) -> Result<UnixLockGuard, ServerError> {
        let sock_path = local_ipc_endpoint(state_dir);
        let parent = sock_path.parent().ok_or_else(|| {
            ServerError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC socket path has no parent directory",
            ))
        })?;

        ensure_secure_ipc_parent_dir(parent)?;

        let lock_path = parent.join("server.lock");
        let mut lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)?;

        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN) {
                return Err(ServerError::AlreadyRunning);
            }
            return Err(ServerError::Io(err));
        }

        // Write PID into lock file for diagnostics while holding the exclusive flock.
        let _ = lock_file.set_len(0);
        let _ = writeln!(lock_file, "{}", std::process::id());
        let _ = lock_file.flush();

        // Safe to unlink stale socket now that we hold LOCK_EX on server.lock.
        if sock_path.exists() {
            let _ = fs::remove_file(&sock_path);
        }

        Ok(UnixLockGuard {
            sock_path,
            lock_file,
        })
    }

    pub(super) fn bind_unix_listener(
        lock: UnixLockGuard,
    ) -> Result<(UnixListener, UnixIpcGuard), ServerError> {
        let listener = UnixListener::bind(&lock.sock_path)?;
        fs::set_permissions(&lock.sock_path, Permissions::from_mode(0o600))?;
        Ok((
            listener,
            UnixIpcGuard {
                sock_path: lock.sock_path,
                _lock_file: lock.lock_file,
            },
        ))
    }

    fn read_lock_pid(state_dir: &Path) -> Option<u32> {
        let sock_path = local_ipc_endpoint(state_dir);
        let lock_path = sock_path.parent()?.join("server.lock");
        let text = fs::read_to_string(lock_path).ok()?;
        let pid = text.trim().parse::<u32>().ok()?;
        if pid == 0 || pid == std::process::id() {
            None
        } else {
            Some(pid)
        }
    }

    fn is_lock_held(state_dir: &Path) -> bool {
        let sock_path = local_ipc_endpoint(state_dir);
        let Some(parent) = sock_path.parent() else {
            return false;
        };
        let lock_path = parent.join("server.lock");
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
        else {
            return false;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            )
        }
    }

    fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            true
        } else {
            io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }

    #[cfg(target_os = "macos")]
    fn inspect_pid_argv_env(pid: u32) -> Option<(Option<String>, Vec<String>, Vec<String>)> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
        let mut size: libc::size_t = 0;
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || !(4..=4 * 1024 * 1024).contains(&size) {
            return None;
        }
        let mut buf = vec![0u8; size];
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        buf.truncate(size);
        let (exec_path, argv, envp) = parse_macos_procargs2(&buf)?;
        Some((Some(exec_path), argv, envp))
    }

    #[cfg(target_os = "linux")]
    fn inspect_pid_argv_env(pid: u32) -> Option<(Option<String>, Vec<String>, Vec<String>)> {
        let raw_cmd = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let argv: Vec<String> = raw_cmd
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if argv.is_empty() {
            return None;
        }
        let exec_path = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let envp = fs::read(format!("/proc/{pid}/environ"))
            .map(|raw| {
                raw.split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        Some((exec_path, argv, envp))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn inspect_pid_argv_env(pid: u32) -> Option<(Option<String>, Vec<String>, Vec<String>)> {
        let output = Command::new("/bin/ps")
            .args(["-ww", "-p", &pid.to_string(), "-o", "args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let argv: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        if argv.is_empty() {
            None
        } else {
            Some((None, argv, Vec::new()))
        }
    }

    fn is_pid_dorat_server_for_state(
        pid: u32,
        target_state_dir: &Path,
        target_is_default: bool,
        require_env_match: bool,
    ) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let Some((exec_path, argv, envp)) = inspect_pid_argv_env(pid) else {
            return false;
        };
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        if !is_dorat_server_argv(exec_path.as_deref(), &argv_refs) {
            return false;
        }
        if !require_env_match {
            return true;
        }
        let env_refs: Vec<&str> = envp.iter().map(String::as_str).collect();
        env_matches_target_state_dir(&env_refs, target_state_dir, target_is_default)
    }

    fn find_other_user_dorat_server_pids(
        target_state_dir: &Path,
        target_is_default: bool,
    ) -> Vec<u32> {
        let euid = unsafe { libc::geteuid() };
        let Ok(output) = Command::new("/bin/ps")
            .args(["-u", &euid.to_string(), "-o", "pid="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let self_pid = std::process::id();
        let mut pids = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Ok(pid) = line.trim().parse::<u32>() else {
                continue;
            };
            if pid != 0
                && pid != self_pid
                && is_pid_dorat_server_for_state(pid, target_state_dir, target_is_default, true)
            {
                pids.push(pid);
            }
        }
        pids
    }

    pub(super) async fn terminate_previous_servers(opts: &ServerOpts) -> bool {
        let default_state = dorat_core::ipc_path::default_state_dir();
        let target_is_default = paths_refer_to_same_dir(&opts.state_dir, &default_state);
        let mut target_pids: BTreeSet<u32> = BTreeSet::new();
        if let Some(pid) = read_lock_pid(&opts.state_dir)
            && is_pid_dorat_server_for_state(pid, &opts.state_dir, target_is_default, false)
        {
            target_pids.insert(pid);
        }
        if opts.replace_all_user_servers {
            for pid in find_other_user_dorat_server_pids(&opts.state_dir, target_is_default) {
                target_pids.insert(pid);
            }
        }

        let ipc_was_running = is_running(&opts.state_dir);
        if target_pids.is_empty() && !ipc_was_running && !is_lock_held(&opts.state_dir) {
            return false;
        }

        tracing::info!(
            pids = ?target_pids,
            ipc_was_running,
            "replacing previously running dorat server instance(s)"
        );

        // 1. Attempt graceful IPC shutdown so the previous server flushes `state.json` & histories.
        if ipc_was_running {
            let _ = tokio::time::timeout(
                Duration::from_millis(1500),
                send_admin_cmd(&opts.state_dir, ClientControl::ShutdownServer),
            )
            .await;
        }

        // 2. Send SIGTERM to any verified previous `dorat server` PID still alive.
        for &pid in &target_pids {
            if is_pid_alive(pid)
                && is_pid_dorat_server_for_state(pid, &opts.state_dir, target_is_default, false)
            {
                unsafe {
                    let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }

        let graceful_deadline = Instant::now() + REPLACE_GRACEFUL_TIMEOUT;
        while Instant::now() < graceful_deadline {
            let any_alive = target_pids.iter().any(|&p| is_pid_alive(p));
            if !any_alive && !is_lock_held(&opts.state_dir) {
                return true;
            }
            tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
        }

        // 3. Force-kill any stubborn previous `dorat server` PIDs via SIGKILL.
        for &pid in &target_pids {
            if is_pid_alive(pid)
                && is_pid_dorat_server_for_state(pid, &opts.state_dir, target_is_default, false)
            {
                tracing::warn!(pid, "previous dorat server did not exit on SIGTERM; sending SIGKILL");
                unsafe {
                    let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }

        let force_deadline = Instant::now() + REPLACE_FORCE_TIMEOUT;
        while Instant::now() < force_deadline {
            let any_alive = target_pids.iter().any(|&p| is_pid_alive(p));
            if !any_alive && !is_lock_held(&opts.state_dir) {
                return true;
            }
            tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
        }
        true
    }

    pub(super) async fn acquire_unix_lock_with_retry(
        state_dir: &Path,
        retry_on_busy: bool,
    ) -> Result<UnixLockGuard, ServerError> {
        if !retry_on_busy {
            return acquire_unix_lock(state_dir);
        }
        let deadline = Instant::now() + REPLACE_FORCE_TIMEOUT;
        loop {
            match acquire_unix_lock(state_dir) {
                Ok(guard) => return Ok(guard),
                Err(ServerError::AlreadyRunning) if Instant::now() < deadline => {
                    tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn run_unix_server(
        manager: Arc<ServerManager>,
        opts: ServerOpts,
    ) -> Result<(), ServerError> {
        let lock_guard = acquire_unix_lock(&opts.state_dir)?;
        let (listener, ipc_guard) = bind_unix_listener(lock_guard)?;
        run_unix_server_with_listener(manager, opts, listener, ipc_guard, false).await
    }

    pub(super) async fn run_unix_server_with_listener(
        manager: Arc<ServerManager>,
        opts: ServerOpts,
        listener: UnixListener,
        _ipc_guard: UnixIpcGuard,
        replaced_previous: bool,
    ) -> Result<(), ServerError> {
        let bg_mgr = Arc::clone(&manager);
        let bg_task = tokio::spawn(async move {
            bg_mgr
                .start_background_services_with_port_wait(replaced_previous)
                .await;
        });

        let mut sigterm = if opts.install_signal_handlers {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok()
        } else {
            None
        };

        let mut conn_tasks: JoinSet<()> = JoinSet::new();

        loop {
            let sigterm_fut = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let ctrl_c_fut = async {
                if opts.install_signal_handlers {
                    let _ = tokio::signal::ctrl_c().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                _ = manager.shutdown_notified() => {
                    break;
                }
                _ = sigterm_fut => {
                    tracing::info!("received SIGTERM; shutting down dorat server");
                    manager.shutdown();
                    break;
                }
                _ = ctrl_c_fut => {
                    tracing::info!("received SIGINT; shutting down dorat server");
                    manager.shutdown();
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let mgr = Arc::clone(&manager);
                            conn_tasks.spawn(async move {
                                mgr.handle_client_connection(stream, true, None).await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "UDS accept error");
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
            // Reap finished connection tasks opportunistically.
            while conn_tasks.try_join_next().is_some() {}
        }

        bg_task.abort();
        let _ = bg_task.await;
        manager.shutdown_async().await;
        drain_connection_tasks(&mut conn_tasks).await;
        drop(listener);
        Ok(())
    }

    pub fn is_running(state_dir: &Path) -> bool {
        let sock_path = local_ipc_endpoint(state_dir);
        if !sock_path.exists() {
            return false;
        }
        StdUnixStream::connect(&sock_path).is_ok()
    }

    pub async fn send_admin_cmd(
        state_dir: &Path,
        cmd: ClientControl,
    ) -> Result<ServerControl, ServerError> {
        let sock_path = local_ipc_endpoint(state_dir);
        let mut stream = UnixStream::connect(&sock_path).await.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ServerError::NotRunning,
            _ => ServerError::Io(e),
        })?;

        let frame = WireFrame::client_control(&cmd)?;
        tokio::time::timeout(ADMIN_CMD_TIMEOUT, write_ipc_frame(&mut stream, &frame))
            .await
            .map_err(|_| {
                ServerError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out writing admin command",
                ))
            })??;

        let reply_frame = tokio::time::timeout(ADMIN_CMD_TIMEOUT, read_ipc_frame(&mut stream))
            .await
            .map_err(|_| {
                ServerError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out reading admin reply",
                ))
            })??
            .ok_or_else(|| {
                ServerError::UnexpectedResponse("server closed connection without reply".to_string())
            })?;

        reply_frame
            .parse_server_control()?
            .ok_or_else(|| ServerError::UnexpectedResponse("expected ControlJson frame".to_string()))
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, FALSE,
        GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::*;

    pub(super) struct WindowsPidGuard {
        pid_path: PathBuf,
    }

    impl Drop for WindowsPidGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.pid_path);
        }
    }

    struct OwnedProcessHandle(HANDLE);

    // SAFETY: Win32 process HANDLEs are kernel-object handles safe to move/wait across threads;
    // ownership is exclusive and closed exactly once on Drop.
    unsafe impl Send for OwnedProcessHandle {}

    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn pid_file_path(state_dir: &Path) -> PathBuf {
        state_dir.join("server.pid")
    }

    fn write_windows_pid(state_dir: &Path) -> WindowsPidGuard {
        let _ = fs::create_dir_all(state_dir);
        let pid_path = pid_file_path(state_dir);
        let _ = fs::write(&pid_path, format!("{}\n", std::process::id()));
        WindowsPidGuard { pid_path }
    }

    /// Queries the live Named Pipe server process via `GetNamedPipeServerProcessId` and opens a
    /// verified `dorat.exe` process handle BEFORE sending shutdown, preventing PID-reuse races
    /// and guaranteeing we never kill a `dorat.exe` GUI window process.
    fn query_live_pipe_server_process(state_dir: &Path) -> Option<(u32, OwnedProcessHandle)> {
        let pipe_name = local_ipc_endpoint(state_dir);
        let client = ClientOptions::new().open(&pipe_name).ok()?;
        let raw_pipe = client.as_raw_handle();
        if verify_named_pipe_server_same_user(raw_pipe).is_err() {
            return None;
        }
        let mut pid: u32 = 0;
        let ok = unsafe { GetNamedPipeServerProcessId(HANDLE(raw_pipe), &mut pid).is_ok() };
        drop(client);
        if !ok || pid == 0 || pid == std::process::id() {
            return None;
        }
        let proc_handle = unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
            .ok()?
        };
        let owned = OwnedProcessHandle(proc_handle);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let is_dorat = unsafe {
            QueryFullProcessImageNameW(
                owned.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok()
        } && {
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit(['\\', '/'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("dorat.exe"))
        };
        if !is_dorat {
            return None;
        }
        Some((pid, owned))
    }

    fn process_has_exited(handle: &OwnedProcessHandle) -> bool {
        unsafe { WaitForSingleObject(handle.0, 0) == WAIT_OBJECT_0 }
    }

    pub(super) async fn terminate_previous_servers(opts: &ServerOpts) -> bool {
        let live_pipe_proc = query_live_pipe_server_process(&opts.state_dir);
        let ipc_was_running = live_pipe_proc.is_some() || is_running(&opts.state_dir);
        if !ipc_was_running {
            return false;
        }

        tracing::info!(
            old_pid = live_pipe_proc.as_ref().map(|(p, _)| *p),
            "replacing previously running dorat server instance on Windows"
        );

        let _ = tokio::time::timeout(
            Duration::from_millis(1500),
            send_admin_cmd(&opts.state_dir, ClientControl::ShutdownServer),
        )
        .await;

        let graceful_deadline = Instant::now() + REPLACE_GRACEFUL_TIMEOUT;
        let mut exited_gracefully = false;
        while Instant::now() < graceful_deadline {
            let proc_done = live_pipe_proc
                .as_ref()
                .is_none_or(|(_, h)| process_has_exited(h));
            if proc_done && !is_running(&opts.state_dir) {
                exited_gracefully = true;
                break;
            }
            tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
        }

        // Only force-terminate if the verified pipe server process failed to exit gracefully.
        if !exited_gracefully
            && let Some((pid, handle)) = live_pipe_proc
            && !process_has_exited(&handle)
        {
            tracing::warn!(
                pid,
                "previous Windows dorat server did not exit gracefully; calling TerminateProcess"
            );
            unsafe {
                let _ = TerminateProcess(handle.0, 1);
                let _ = WaitForSingleObject(handle.0, 2500);
            }
        }
        true
    }

    pub(super) async fn acquire_windows_pipe_with_retry(
        state_dir: &Path,
        retry_on_busy: bool,
    ) -> Result<(NamedPipeServer, OwnedSecurityDescriptor, WindowsPidGuard), ServerError> {
        let pipe_name = local_ipc_endpoint(state_dir);
        let sd = OwnedSecurityDescriptor::current_user_only()?;
        if !retry_on_busy {
            let server = create_pipe_instance(&pipe_name, &sd, true)?;
            let pid_guard = write_windows_pid(state_dir);
            return Ok((server, sd, pid_guard));
        }
        let deadline = Instant::now() + REPLACE_FORCE_TIMEOUT;
        loop {
            match create_pipe_instance(&pipe_name, &sd, true) {
                Ok(server) => {
                    let pid_guard = write_windows_pid(state_dir);
                    return Ok((server, sd, pid_guard));
                }
                Err(ServerError::AlreadyRunning) if Instant::now() < deadline => {
                    tokio::time::sleep(REPLACE_POLL_INTERVAL).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) struct OwnedSecurityDescriptor {
        sd: PSECURITY_DESCRIPTOR,
    }

    // SAFETY: `sd` points to an immutable Win32 self-relative `SECURITY_DESCRIPTOR`
    // allocated via `ConvertStringSecurityDescriptorToSecurityDescriptorW` and freed
    // exclusively in `Drop`; transferring it across async worker threads is safe.
    unsafe impl Send for OwnedSecurityDescriptor {}
    unsafe impl Sync for OwnedSecurityDescriptor {}

    impl OwnedSecurityDescriptor {
        fn current_user_only() -> io::Result<Self> {
            unsafe {
                let mut token = HANDLE::default();
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                    .map_err(|e| io::Error::other(format!("OpenProcessToken failed: {e}")))?;

                struct TokenGuard(HANDLE);
                impl Drop for TokenGuard {
                    fn drop(&mut self) {
                        unsafe {
                            let _ = CloseHandle(self.0);
                        }
                    }
                }
                let _token_guard = TokenGuard(token);

                let mut needed: u32 = 0;
                let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
                if needed == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut buf = vec![0u8; needed as usize];
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buf.as_mut_ptr().cast::<c_void>()),
                    needed,
                    &mut needed,
                )
                .map_err(|e| io::Error::other(format!("GetTokenInformation failed: {e}")))?;

                let token_user = &*(buf.as_ptr().cast::<TOKEN_USER>());
                let mut sid_pwstr = PWSTR::null();
                ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr)
                    .map_err(|e| io::Error::other(format!("ConvertSidToStringSidW failed: {e}")))?;

                let sid_str = sid_pwstr
                    .to_string()
                    .map_err(|e| io::Error::other(format!("SID UTF-16 decode failed: {e}")))?;
                let _ = LocalFree(Some(HLOCAL(sid_pwstr.0.cast::<c_void>())));

                // Protected DACL granting Generic All ONLY to the current user SID.
                let sddl = format!("D:P(A;;GA;;;{sid_str})");
                let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
                let mut sd = PSECURITY_DESCRIPTOR::default();
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl_wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .map_err(|e| {
                    io::Error::other(format!(
                        "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"
                    ))
                })?;

                Ok(Self { sd })
            }
        }

        fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.sd.0,
                bInheritHandle: FALSE,
            }
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.sd.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.sd.0)));
                }
                self.sd.0 = ptr::null_mut();
            }
        }
    }

    fn create_pipe_instance(
        pipe_name: &Path,
        sd: &OwnedSecurityDescriptor,
        first_instance: bool,
    ) -> Result<NamedPipeServer, ServerError> {
        let mut sa = sd.security_attributes();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first_instance)
            .reject_remote_clients(true);
        // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` + `SECURITY_DESCRIPTOR` for the duration of the syscall.
        unsafe {
            opts.create_with_security_attributes_raw(
                pipe_name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            )
        }
        .map_err(|e| {
            if first_instance
                && matches!(
                    e.raw_os_error().map(|c| c as u32),
                    Some(c) if c == ERROR_ACCESS_DENIED.0 || c == ERROR_PIPE_BUSY.0
                )
            {
                ServerError::AlreadyRunning
            } else {
                ServerError::Io(e)
            }
        })
    }

    pub async fn run_windows_server(
        manager: Arc<ServerManager>,
        opts: ServerOpts,
    ) -> Result<(), ServerError> {
        let pipe_name = local_ipc_endpoint(&opts.state_dir);
        let sd = OwnedSecurityDescriptor::current_user_only()?;
        // First listener instance MUST specify FILE_FLAG_FIRST_PIPE_INSTANCE to prevent squatting.
        let server = create_pipe_instance(&pipe_name, &sd, true)?;
        let pid_guard = write_windows_pid(&opts.state_dir);
        run_windows_server_with_pipe(manager, opts, server, sd, pid_guard, false).await
    }

    pub(super) async fn run_windows_server_with_pipe(
        manager: Arc<ServerManager>,
        opts: ServerOpts,
        mut server: NamedPipeServer,
        sd: OwnedSecurityDescriptor,
        _pid_guard: WindowsPidGuard,
        replaced_previous: bool,
    ) -> Result<(), ServerError> {
        let pipe_name = local_ipc_endpoint(&opts.state_dir);
        let bg_mgr = Arc::clone(&manager);
        let bg_task = tokio::spawn(async move {
            bg_mgr
                .start_background_services_with_port_wait(replaced_previous)
                .await;
        });
        let mut conn_tasks: JoinSet<()> = JoinSet::new();

        loop {
            let ctrl_c_fut = async {
                if opts.install_signal_handlers {
                    let _ = tokio::signal::ctrl_c().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                _ = manager.shutdown_notified() => {
                    break;
                }
                _ = ctrl_c_fut => {
                    tracing::info!("received Ctrl-C; shutting down dorat server");
                    manager.shutdown();
                    break;
                }
                conn_res = server.connect() => {
                    match conn_res {
                        Ok(()) => {
                            let connected = server;
                            let mgr = Arc::clone(&manager);
                            conn_tasks.spawn(async move {
                                mgr.handle_client_connection(connected, true, None).await;
                            });
                            server = create_pipe_instance(&pipe_name, &sd, false)?;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Named Pipe connect error");
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
            while conn_tasks.try_join_next().is_some() {}
        }

        bg_task.abort();
        let _ = bg_task.await;
        manager.shutdown_async().await;
        drain_connection_tasks(&mut conn_tasks).await;
        Ok(())
    }

    pub fn is_running(state_dir: &Path) -> bool {
        let pipe_name = local_ipc_endpoint(state_dir);
        let wide: Vec<u16> = pipe_name
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            if WaitNamedPipeW(PCWSTR(wide.as_ptr()), 50).as_bool() {
                return true;
            }
            GetLastError() == ERROR_SEM_TIMEOUT
        }
    }

    fn verify_named_pipe_server_same_user(raw_pipe_handle: *mut c_void) -> io::Result<()> {
        struct OwnedHandle(HANDLE);
        impl Drop for OwnedHandle {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }

        fn read_token_user_buf(token: HANDLE) -> io::Result<Vec<u8>> {
            let mut needed: u32 = 0;
            let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
            if needed == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "failed to query token user buffer length",
                ));
            }
            let mut buf = vec![0u8; needed as usize];
            unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buf.as_mut_ptr().cast::<c_void>()),
                    needed,
                    &mut needed,
                )
            }
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("GetTokenInformation failed: {e}"),
                )
            })?;
            Ok(buf)
        }

        unsafe {
            let mut server_pid: u32 = 0;
            GetNamedPipeServerProcessId(HANDLE(raw_pipe_handle), &mut server_pid).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("GetNamedPipeServerProcessId failed: {e}"),
                )
            })?;

            let server_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid)
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("OpenProcess({server_pid}) failed: {e}"),
                    )
                })?;
            let server_proc = OwnedHandle(server_proc);

            let mut server_token_raw = HANDLE::default();
            OpenProcessToken(server_proc.0, TOKEN_QUERY, &mut server_token_raw).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("OpenProcessToken(server) failed: {e}"),
                )
            })?;
            let server_token = OwnedHandle(server_token_raw);

            let mut self_token_raw = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token_raw).map_err(
                |e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("OpenProcessToken(current) failed: {e}"),
                    )
                },
            )?;
            let self_token = OwnedHandle(self_token_raw);

            let server_buf = read_token_user_buf(server_token.0)?;
            let self_buf = read_token_user_buf(self_token.0)?;

            let server_sid = (*(server_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid;
            let self_sid = (*(self_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid;

            EqualSid(server_sid, self_sid).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "named pipe server PID {server_pid} does not run under current user SID"
                    ),
                )
            })?;
        }

        Ok(())
    }

    pub async fn send_admin_cmd(
        state_dir: &Path,
        cmd: ClientControl,
    ) -> Result<ServerControl, ServerError> {
        let pipe_name = local_ipc_endpoint(state_dir);
        let deadline = Instant::now() + ADMIN_CMD_TIMEOUT;
        let mut client = loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(c) => break c,
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                        && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(ServerError::NotRunning);
                }
                Err(e) => return Err(ServerError::Io(e)),
            }
        };

        verify_named_pipe_server_same_user(client.as_raw_handle())?;

        let frame = WireFrame::client_control(&cmd)?;
        tokio::time::timeout(ADMIN_CMD_TIMEOUT, write_ipc_frame(&mut client, &frame))
            .await
            .map_err(|_| {
                ServerError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out writing admin command",
                ))
            })??;

        let reply_frame = tokio::time::timeout(ADMIN_CMD_TIMEOUT, read_ipc_frame(&mut client))
            .await
            .map_err(|_| {
                ServerError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out reading admin reply",
                ))
            })??
            .ok_or_else(|| {
                ServerError::UnexpectedResponse("server closed connection without reply".to_string())
            })?;

        reply_frame
            .parse_server_control()?
            .ok_or_else(|| ServerError::UnexpectedResponse("expected ControlJson frame".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_history_dir_matches_default_or_custom_state_dir() {
        let default_state = dorat_core::state_dir();
        assert_eq!(
            resolve_detached_history_dir(&default_state),
            dorat_core::ipc_path::history_dir(None),
            "default state_dir must resolve identical history_dir to GUI (preventing ~/.dorat/history split)"
        );

        let custom_state = PathBuf::from("/tmp/dorat-custom-isolated-state-test");
        assert_eq!(
            resolve_detached_history_dir(&custom_state),
            dorat_core::ipc_path::history_dir(Some(&custom_state)),
            "non-default custom state_dir must resolve isolated history_dir"
        );
    }

    #[test]
    fn dorat_server_argv_matcher_strictly_rejects_unrelated_commands() {
        assert!(is_dorat_server_argv(
            Some("/Users/dfbb/Sites/apps/dorat/dist/macos/dorat.app/Contents/MacOS/dorat"),
            &[
                "/Users/dfbb/Sites/apps/dorat/dist/macos/dorat.app/Contents/MacOS/dorat",
                "server"
            ]
        ));
        assert!(is_dorat_server_argv(
            Some("/Applications/My Apps/dorat.app/Contents/MacOS/dorat"),
            &[
                "/Applications/My Apps/dorat.app/Contents/MacOS/dorat",
                "server"
            ]
        ));
        assert!(is_dorat_server_argv(
            None,
            &["./target-macos/debug/dorat", "server"]
        ));
        assert!(is_dorat_server_argv(None, &["dorat", "server"]));
        assert!(is_dorat_server_argv(
            None,
            &[r"C:\Program Files\dorat\dorat.exe", "server"]
        ));

        // GUI invocation, subcommands, and unrelated commands passing a dorat path must be rejected!
        assert!(!is_dorat_server_argv(
            Some("/Users/dfbb/dorat"),
            &["/Users/dfbb/dorat"]
        ));
        assert!(!is_dorat_server_argv(
            Some("/Users/dfbb/dorat"),
            &["dorat", "server", "status"]
        ));
        assert!(!is_dorat_server_argv(
            Some("/Users/dfbb/dorat"),
            &["dorat", "server", "stop"]
        ));
        assert!(!is_dorat_server_argv(
            Some("/usr/bin/ssh"),
            &["ssh", "box", "/usr/local/bin/dorat", "server"]
        ));
        assert!(!is_dorat_server_argv(
            Some("/usr/bin/grep"),
            &["grep", "/path/to/dorat", "server"]
        ));
        assert!(!is_dorat_server_argv(
            Some("/usr/bin/lldb"),
            &["/usr/local/bin/dorat", "server"]
        ));
    }

    #[test]
    fn env_state_dir_matcher_protects_isolated_instances() {
        let default_dir = Path::new("/Users/dfbb/.local/state/dorat");
        let isolated_dir = Path::new("/tmp/dorat-test-isolated/state");

        // Default server matches process without DORAT_STATE_DIR or with identical default path.
        assert!(env_matches_target_state_dir(
            &["HOME=/Users/dfbb"],
            default_dir,
            true
        ));
        assert!(env_matches_target_state_dir(
            &["DORAT_STATE_DIR=/Users/dfbb/.local/state/dorat"],
            default_dir,
            true
        ));
        // Default server MUST NOT match an isolated DORAT_STATE_DIR server.
        assert!(!env_matches_target_state_dir(
            &["DORAT_STATE_DIR=/tmp/dorat-test-isolated/state"],
            default_dir,
            true
        ));
        // Isolated server MUST NOT match default server without DORAT_STATE_DIR.
        assert!(!env_matches_target_state_dir(
            &["HOME=/Users/dfbb"],
            isolated_dir,
            false
        ));
        assert!(env_matches_target_state_dir(
            &["DORAT_STATE_DIR=/tmp/dorat-test-isolated/state"],
            isolated_dir,
            false
        ));
    }

    #[test]
    fn parse_macos_procargs2_handles_long_paths_and_env() {
        let long_path = format!(
            "/Users/dfbb/{}/dorat.app/Contents/MacOS/dorat",
            "nested-folder-".repeat(8)
        );
        let mut buf = Vec::new();
        buf.extend_from_slice(&2i32.to_ne_bytes());
        buf.extend_from_slice(long_path.as_bytes());
        buf.extend_from_slice(b"\0\0\0");
        buf.extend_from_slice(long_path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(b"server\0");
        buf.extend_from_slice(b"HOME=/Users/dfbb\0");
        buf.extend_from_slice(b"DORAT_STATE_DIR=/tmp/isolated\0\0");

        let (exec, argv, envp) = parse_macos_procargs2(&buf).expect("parse procargs2");
        assert_eq!(exec, long_path);
        assert_eq!(argv, vec![long_path.clone(), "server".to_string()]);
        assert_eq!(
            envp,
            vec![
                "HOME=/Users/dfbb".to_string(),
                "DORAT_STATE_DIR=/tmp/isolated".to_string()
            ]
        );
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        assert!(is_dorat_server_argv(Some(&exec), &argv_refs));
    }
}
