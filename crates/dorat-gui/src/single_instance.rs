//! Strict single-instance foreground GUI handoff (`<state_dir>/gui.sock` on Unix with
//! `< 100`-byte `/tmp/dorat-<uid>-<hash>/gui.sock` fallback & `0700`/`0600` ownership checks;
//! `\\.\pipe\dorat-gui-<sha256_prefix>` with `FILE_FLAG_FIRST_PIPE_INSTANCE`, current-user DACL,
//! and client-side server process SID verification on Windows).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dorat_core::security::NormalizedRemoteUrl;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const MAX_CMD_BYTES: usize = 16 * 1024;
const ACK_BYTES: &[u8] = b"ok\n";

/// Command forwarded from a newly launched `dorat` CLI process to the single running
/// foreground GUI instance for the same `state_dir`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SingleInstanceCmd {
    /// Raise/unminimize and focus the existing foreground GUI window.
    Activate,
    /// Raise the existing foreground GUI window and switch it to the specified remote host.
    ConnectRemote {
        url: NormalizedRemoteUrl,
        password: String,
    },
}

/// Custom `Debug` redacts `ConnectRemote.password` so remote credentials never leak into logs.
impl fmt::Debug for SingleInstanceCmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Activate => f.write_str("Activate"),
            Self::ConnectRemote { url, password: _ } => f
                .debug_struct("ConnectRemote")
                .field("url", url)
                .field("password", &"[REDACTED]")
                .finish(),
        }
    }
}

#[derive(Debug, Error)]
pub enum SingleInstanceBindError {
    #[error("another foreground dorat GUI instance is already running for this state_dir")]
    AlreadyRunning,
    #[error("single-instance I/O error: {0}")]
    Io(#[from] io::Error),
}

fn state_dir_sha256_hex(state_dir: &Path) -> String {
    let mut h = Sha256::new();
    h.update(state_dir.to_string_lossy().as_bytes());
    format!("{:x}", h.finalize())
}

fn encode_cmd_line(cmd: &SingleInstanceCmd) -> io::Result<Vec<u8>> {
    let mut payload = serde_json::to_vec(cmd).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize single-instance command: {e}"),
        )
    })?;
    payload.push(b'\n');
    if payload.len() > MAX_CMD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "single-instance command exceeds maximum payload size",
        ));
    }
    Ok(payload)
}

/// Computes the per-`state_dir` single-instance IPC endpoint path.
///
/// - On Unix: `<state_dir>/gui.sock`, falling back to `/tmp/dorat-<euid>-<hash>/gui.sock`
///   whenever the direct path is `>= 100` bytes (preserving macOS `sun_path` 104-byte limit).
/// - On Windows: `\\.\pipe\dorat-gui-<sha256_prefix_16>`.
pub fn single_instance_endpoint_path(state_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let hex = state_dir_sha256_hex(state_dir);
        PathBuf::from(format!(r"\\.\pipe\dorat-gui-{}", &hex[..16]))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let direct = state_dir.join("gui.sock");
        if direct.as_os_str().as_bytes().len() < 100 {
            return direct;
        }
        let hex = state_dir_sha256_hex(state_dir);
        let uid = unix_impl::current_euid();
        PathBuf::from(format!("/tmp/dorat-{uid}-{}", &hex[..12])).join("gui.sock")
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state_dir_sha256_hex;
        state_dir.join("gui.sock")
    }
}

/// Attempts to deliver `cmd` to an already-running foreground GUI instance for `state_dir`.
///
/// Returns `Ok(true)` if an active foreground GUI acknowledged the command, `Ok(false)` if no
/// active GUI is listening (cleaning up stale Unix sockets automatically), or `Err(...)` on
/// security/ownership failures or unexpected I/O errors.
pub fn try_notify_existing_gui(state_dir: &Path, cmd: &SingleInstanceCmd) -> io::Result<bool> {
    #[cfg(unix)]
    {
        unix_impl::try_notify(state_dir, cmd)
    }
    #[cfg(windows)]
    {
        windows_impl::try_notify(state_dir, cmd)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state_dir, cmd, encode_cmd_line);
        Ok(false)
    }
}

/// Active single-instance foreground GUI listener that dispatches incoming commands from
/// newly launched `dorat` processes and cleans up its socket/pipe on `Drop`.
pub struct SingleInstanceServer {
    #[cfg(unix)]
    _inner: unix_impl::UnixServer,
    #[cfg(windows)]
    _inner: windows_impl::WindowsServer,
    #[cfg(not(any(unix, windows)))]
    _unsupported: (),
}

impl SingleInstanceServer {
    /// Binds the single-instance listener for `state_dir`, invoking `on_cmd` on a background
    /// thread for each authenticated command received.
    pub fn bind(
        state_dir: &Path,
        on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync>,
    ) -> Result<Self, SingleInstanceBindError> {
        #[cfg(unix)]
        {
            Ok(Self {
                _inner: unix_impl::UnixServer::bind(state_dir, on_cmd)?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                _inner: windows_impl::WindowsServer::bind(state_dir, on_cmd)?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (state_dir, on_cmd);
            Ok(Self { _unsupported: () })
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use std::fs::{self, DirBuilder, Permissions};
    use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{
        ACK_BYTES, MAX_CMD_BYTES, SingleInstanceBindError, SingleInstanceCmd, encode_cmd_line,
        single_instance_endpoint_path,
    };

    const IO_TIMEOUT: Duration = Duration::from_secs(2);
    const MAX_ACK_BYTES: usize = 64;

    pub(super) fn current_euid() -> u32 {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: POSIX `geteuid(2)` is always safe to call and never fails.
        unsafe { geteuid() }
    }

    fn ensure_secure_parent_dir(parent: &Path) -> io::Result<()> {
        if let Ok(existing) = fs::symlink_metadata(parent) {
            let ft = existing.file_type();
            if ft.is_symlink() || !ft.is_dir() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to use unsafe single-instance parent path (not a real directory): {}",
                        parent.display()
                    ),
                ));
            }
        }

        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;

        let meta = fs::symlink_metadata(parent)?;
        let ft = meta.file_type();
        let euid = current_euid();
        if ft.is_symlink() || !ft.is_dir() || meta.uid() != euid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "single-instance parent directory failed security check (symlink={}, is_dir={}, owner_uid={}, expected_uid={}): {}",
                    ft.is_symlink(),
                    ft.is_dir(),
                    meta.uid(),
                    euid,
                    parent.display()
                ),
            ));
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
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "single-instance parent directory failed post-chmod security check: {}",
                        parent.display()
                    ),
                ));
            }
        }

        Ok(())
    }

    fn verify_existing_parent_and_socket(sock_path: &Path) -> io::Result<bool> {
        let sock_meta = match fs::symlink_metadata(sock_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };

        let euid = current_euid();
        if sock_meta.file_type().is_symlink() || sock_meta.uid() != euid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "single-instance socket failed ownership/symlink check: {}",
                    sock_path.display()
                ),
            ));
        }

        if let Some(parent) = sock_path.parent() {
            let parent_meta = fs::symlink_metadata(parent)?;
            let ft = parent_meta.file_type();
            if ft.is_symlink() || !ft.is_dir() || parent_meta.uid() != euid {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "single-instance parent directory failed ownership/symlink check: {}",
                        parent.display()
                    ),
                ));
            }
        }

        Ok(true)
    }

    fn read_bounded_line(stream: &mut UnixStream, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        let limit = (max_bytes + 1) as u64;
        let read_n =
            BufReader::new(std::io::Read::by_ref(stream).take(limit)).read_until(b'\n', &mut buf)?;
        if read_n == 0 {
            return Ok(None);
        }
        if buf.len() > max_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "single-instance message exceeded size limit",
            ));
        }
        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        Ok(Some(buf))
    }

    pub(super) fn try_notify(state_dir: &Path, cmd: &SingleInstanceCmd) -> io::Result<bool> {
        let sock_path = single_instance_endpoint_path(state_dir);
        if !verify_existing_parent_and_socket(&sock_path)? {
            return Ok(false);
        }

        let mut stream = match UnixStream::connect(&sock_path) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                // Socket exists and passed ownership/non-symlink verification, but has no listener.
                let _ = fs::remove_file(&sock_path);
                return Ok(false);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };

        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        let payload = encode_cmd_line(cmd)?;
        if let Err(e) = stream.write_all(&payload).and_then(|()| stream.flush()) {
            if matches!(
                e.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
            ) {
                return Ok(false);
            }
            return Err(e);
        }

        match read_bounded_line(&mut stream, MAX_ACK_BYTES) {
            Ok(Some(reply)) => Ok(reply.trim_ascii() == b"ok"),
            Ok(None) => Ok(false),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) struct UnixServer {
        sock_path: PathBuf,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl UnixServer {
        pub(super) fn bind(
            state_dir: &Path,
            on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync>,
        ) -> Result<Self, SingleInstanceBindError> {
            let sock_path = single_instance_endpoint_path(state_dir);
            let parent = sock_path.parent().ok_or_else(|| {
                SingleInstanceBindError::Io(io::Error::new(
                    ErrorKind::InvalidInput,
                    "single-instance socket path has no parent directory",
                ))
            })?;
            ensure_secure_parent_dir(parent)?;

            let listener = match UnixListener::bind(&sock_path) {
                Ok(l) => l,
                Err(e) if e.kind() == ErrorKind::AddrInUse => {
                    // Reject symlink/foreign-owned paths before probing or unlinking.
                    verify_existing_parent_and_socket(&sock_path)?;
                    match UnixStream::connect(&sock_path) {
                        Ok(_) => return Err(SingleInstanceBindError::AlreadyRunning),
                        Err(ce) if ce.kind() == ErrorKind::ConnectionRefused => {
                            let _ = fs::remove_file(&sock_path);
                            UnixListener::bind(&sock_path).map_err(|be| {
                                if be.kind() == ErrorKind::AddrInUse {
                                    SingleInstanceBindError::AlreadyRunning
                                } else {
                                    SingleInstanceBindError::Io(be)
                                }
                            })?
                        }
                        Err(ce) if ce.kind() == ErrorKind::NotFound => {
                            UnixListener::bind(&sock_path).map_err(|be| {
                                if be.kind() == ErrorKind::AddrInUse {
                                    SingleInstanceBindError::AlreadyRunning
                                } else {
                                    SingleInstanceBindError::Io(be)
                                }
                            })?
                        }
                        Err(ce) => return Err(SingleInstanceBindError::Io(ce)),
                    }
                }
                Err(e) => return Err(SingleInstanceBindError::Io(e)),
            };

            if let Err(e) = fs::set_permissions(&sock_path, Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&sock_path);
                return Err(SingleInstanceBindError::Io(e));
            }

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let thread = thread::Builder::new()
                .name("dorat-single-inst".to_string())
                .spawn(move || {
                    run_accept_loop(listener, stop_bg, on_cmd);
                })
                .map_err(|e| {
                    let _ = fs::remove_file(&sock_path);
                    SingleInstanceBindError::Io(e)
                })?;

            Ok(Self {
                sock_path,
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for UnixServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // Wake the blocking `accept()` loop cleanly before joining.
            let _ = UnixStream::connect(&self.sock_path);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    fn run_accept_loop(
        listener: UnixListener,
        stop: Arc<AtomicBool>,
        on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync>,
    ) {
        while !stop.load(Ordering::SeqCst) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    tracing::warn!(error = %e, "single-instance Unix socket accept error");
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
            };

            if stop.load(Ordering::SeqCst) {
                break;
            }

            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

            match read_bounded_line(&mut stream, MAX_CMD_BYTES) {
                Ok(Some(line)) if !line.is_empty() => {
                    match serde_json::from_slice::<SingleInstanceCmd>(&line) {
                        Ok(cmd) => {
                            on_cmd(cmd);
                            let _ = stream.write_all(ACK_BYTES);
                            let _ = stream.flush();
                        }
                        Err(_) => {
                            // Never log raw bytes in case payload contained a remote password.
                            tracing::warn!("ignoring malformed single-instance JSON command");
                        }
                    }
                }
                Ok(_) => {
                    // Empty EOF from probe or Drop wakeup; ignore quietly.
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed reading single-instance Unix command");
                }
            }
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::io::{self, ErrorKind};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND,
        ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, FALSE,
        GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_EVENT, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
        ReadFile, WriteFile,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
        PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent, WaitForMultipleObjects,
        WaitForSingleObject,
    };
    use windows::core::{HRESULT, PCWSTR, PWSTR};

    use super::{
        ACK_BYTES, MAX_CMD_BYTES, SingleInstanceBindError, SingleInstanceCmd, encode_cmd_line,
        single_instance_endpoint_path,
    };

    const IO_TIMEOUT_MS: u32 = 2_000;
    const MAX_ACK_BYTES: usize = 64;
    const PIPE_BUF_SIZE: u32 = 16 * 1024;

    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 kernel object HANDLEs (Named Pipe / Event / Process / Token) are safe to
    // transfer or signal across threads; ownership is unique and closed exactly once on Drop.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedSecurityDescriptor {
        sd: PSECURITY_DESCRIPTOR,
    }

    // SAFETY: `sd` points to an immutable self-relative Win32 `SECURITY_DESCRIPTOR` freed once
    // in `Drop`.
    unsafe impl Send for OwnedSecurityDescriptor {}
    unsafe impl Sync for OwnedSecurityDescriptor {}

    impl OwnedSecurityDescriptor {
        fn current_user_only() -> io::Result<Self> {
            unsafe {
                let mut token_raw = HANDLE::default();
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw)
                    .map_err(|e| io::Error::other(format!("OpenProcessToken failed: {e}")))?;
                let token = OwnedHandle(token_raw);

                let buf = read_token_user_buf(token.0)?;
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

    fn win_err_to_io(err: windows::core::Error) -> io::Error {
        io::Error::other(err.to_string())
    }

    fn read_token_user_buf(token: HANDLE) -> io::Result<Vec<u8>> {
        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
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
                ErrorKind::PermissionDenied,
                format!("GetTokenInformation failed: {e}"),
            )
        })?;
        Ok(buf)
    }

    /// Verifies that the Named Pipe server process runs under the exact same user SID as the
    /// current client process BEFORE transmitting `SingleInstanceCmd` (especially `ConnectRemote`).
    fn verify_pipe_server_same_user(pipe: HANDLE) -> io::Result<()> {
        unsafe {
            let mut server_pid: u32 = 0;
            GetNamedPipeServerProcessId(pipe, &mut server_pid).map_err(|e| {
                io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("GetNamedPipeServerProcessId failed: {e}"),
                )
            })?;

            let server_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid)
                .map_err(|e| {
                    io::Error::new(
                        ErrorKind::PermissionDenied,
                        format!("OpenProcess({server_pid}) failed: {e}"),
                    )
                })?;
            let server_proc = OwnedHandle(server_proc);

            let mut server_token_raw = HANDLE::default();
            OpenProcessToken(server_proc.0, TOKEN_QUERY, &mut server_token_raw).map_err(|e| {
                io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("OpenProcessToken(server) failed: {e}"),
                )
            })?;
            let server_token = OwnedHandle(server_token_raw);

            let mut self_token_raw = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token_raw).map_err(
                |e| {
                    io::Error::new(
                        ErrorKind::PermissionDenied,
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
                    ErrorKind::PermissionDenied,
                    format!(
                        "single-instance pipe server PID {server_pid} does not run under current user SID"
                    ),
                )
            })?;
            // Grant the verified existing GUI process permission to bring its window to foreground.
            let _ = AllowSetForegroundWindow(server_pid);
        }
        Ok(())
    }

    fn create_manual_event() -> io::Result<OwnedHandle> {
        let ev =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win_err_to_io)?;
        Ok(OwnedHandle(ev))
    }

    fn wait_for_io_or_stop(io_event: HANDLE, stop_event: Option<HANDLE>, timeout_ms: u32) -> bool {
        match stop_event {
            Some(stop) => {
                let handles = [stop, io_event];
                let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
                wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
            }
            None => {
                let wait = unsafe { WaitForSingleObject(io_event, timeout_ms) };
                wait == WAIT_OBJECT_0
            }
        }
    }

    fn overlapped_read_chunk(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> io::Result<usize> {
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut ov = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        match unsafe { ReadFile(pipe, Some(buf), None, Some(&raw mut ov)) } {
            Ok(()) => {
                let mut transferred: u32 = 0;
                unsafe { GetOverlappedResult(pipe, &raw const ov, &mut transferred, false) }
                    .map_err(win_err_to_io)?;
                Ok(transferred as usize)
            }
            Err(e) if e.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                if !wait_for_io_or_stop(io_event, stop_event, timeout_ms) {
                    let mut canceled: u32 = 0;
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&raw const ov));
                        let _ = GetOverlappedResult(pipe, &raw const ov, &mut canceled, true);
                    }
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "single-instance pipe read timed out or canceled",
                    ));
                }
                let mut transferred: u32 = 0;
                match unsafe { GetOverlappedResult(pipe, &raw const ov, &mut transferred, false) } {
                    Ok(()) => Ok(transferred as usize),
                    Err(err)
                        if err.code() == HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
                            || err.code() == HRESULT::from_win32(ERROR_NO_DATA.0) =>
                    {
                        Ok(0)
                    }
                    Err(err) => Err(win_err_to_io(err)),
                }
            }
            Err(e)
                if e.code() == HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
                    || e.code() == HRESULT::from_win32(ERROR_NO_DATA.0) =>
            {
                Ok(0)
            }
            Err(e) => Err(win_err_to_io(e)),
        }
    }

    fn overlapped_write_all(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        mut data: &[u8],
        timeout_ms: u32,
    ) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        while !data.is_empty() {
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX)) as u32;
            if remaining_ms == 0 {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "single-instance pipe write timed out",
                ));
            }
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let written = match unsafe { WriteFile(pipe, Some(data), None, Some(&raw mut ov)) } {
                Ok(()) => {
                    let mut transferred: u32 = 0;
                    unsafe { GetOverlappedResult(pipe, &raw const ov, &mut transferred, false) }
                        .map_err(win_err_to_io)?;
                    transferred as usize
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                    if !wait_for_io_or_stop(io_event, stop_event, remaining_ms) {
                        let mut canceled: u32 = 0;
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&raw const ov));
                            let _ = GetOverlappedResult(pipe, &raw const ov, &mut canceled, true);
                        }
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "single-instance pipe write timed out or canceled",
                        ));
                    }
                    let mut transferred: u32 = 0;
                    unsafe { GetOverlappedResult(pipe, &raw const ov, &mut transferred, false) }
                        .map_err(win_err_to_io)?;
                    transferred as usize
                }
                Err(e) => return Err(win_err_to_io(e)),
            };
            if written == 0 {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "single-instance pipe wrote zero bytes",
                ));
            }
            data = &data[written..];
        }
        Ok(())
    }

    fn read_bounded_line_overlapped(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        max_bytes: usize,
        timeout_ms: u32,
    ) -> io::Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let mut line = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX)) as u32;
            if remaining_ms == 0 {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "single-instance pipe read timed out",
                ));
            }
            let n = overlapped_read_chunk(pipe, io_event, stop_event, &mut chunk, remaining_ms)?;
            if n == 0 {
                if line.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(nl_pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                if line.len() + nl_pos > max_bytes {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "single-instance message exceeded size limit",
                    ));
                }
                line.extend_from_slice(&chunk[..nl_pos]);
                break;
            }
            if line.len() + n > max_bytes {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "single-instance message exceeded size limit",
                ));
            }
            line.extend_from_slice(&chunk[..n]);
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        Ok(Some(line))
    }

    pub(super) fn try_notify(state_dir: &Path, cmd: &SingleInstanceCmd) -> io::Result<bool> {
        let pipe_name = single_instance_endpoint_path(state_dir);
        let wide: Vec<u16> = pipe_name
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut attempts = 0u32;
        let pipe = loop {
            match unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            } {
                Ok(handle) => break OwnedHandle(handle),
                Err(e) if e.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {
                    return Ok(false);
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_PIPE_BUSY.0) && attempts < 8 => {
                    attempts += 1;
                    unsafe {
                        let _ = WaitNamedPipeW(PCWSTR(wide.as_ptr()), 250);
                    }
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0) => {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        format!("access denied opening single-instance pipe: {e}"),
                    ));
                }
                Err(e) => return Err(win_err_to_io(e)),
            }
        };

        // CRITICAL: Verify server process SID matches current user BEFORE writing credentials!
        verify_pipe_server_same_user(pipe.0)?;

        let io_event = create_manual_event()?;
        let payload = encode_cmd_line(cmd)?;
        overlapped_write_all(pipe.0, io_event.0, None, &payload, IO_TIMEOUT_MS)?;

        match read_bounded_line_overlapped(pipe.0, io_event.0, None, MAX_ACK_BYTES, IO_TIMEOUT_MS) {
            Ok(Some(reply)) => Ok(reply.trim_ascii() == b"ok"),
            Ok(None) => Ok(false),
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn create_first_pipe(
        pipe_wide: &[u16],
        sd: &OwnedSecurityDescriptor,
    ) -> Result<OwnedHandle, SingleInstanceBindError> {
        let sa = sd.security_attributes();
        let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE;
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let raw = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_wide.as_ptr()),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUF_SIZE,
                PIPE_BUF_SIZE,
                IO_TIMEOUT_MS,
                Some(&raw const sa),
            )
        };
        if raw == INVALID_HANDLE_VALUE || raw.is_invalid() {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED || err == ERROR_PIPE_BUSY {
                return Err(SingleInstanceBindError::AlreadyRunning);
            }
            return Err(SingleInstanceBindError::Io(io::Error::from_raw_os_error(
                err.0 as i32,
            )));
        }
        Ok(OwnedHandle(raw))
    }

    pub(super) struct WindowsServer {
        stop_event: Arc<OwnedHandle>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsServer {
        pub(super) fn bind(
            state_dir: &Path,
            on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync>,
        ) -> Result<Self, SingleInstanceBindError> {
            let pipe_name = single_instance_endpoint_path(state_dir);
            let pipe_wide: Vec<u16> = pipe_name
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let sd = OwnedSecurityDescriptor::current_user_only()?;
            let pipe = create_first_pipe(&pipe_wide, &sd)?;
            let stop_event = Arc::new(create_manual_event()?);
            let io_event = create_manual_event()?;

            let stop_bg = Arc::clone(&stop_event);
            let thread = thread::Builder::new()
                .name("dorat-single-inst".to_string())
                .spawn(move || {
                    // Keep `sd` alive alongside `pipe` for clarity; reuse `pipe` across
                    // `DisconnectNamedPipe` -> `ConnectNamedPipe` so `FILE_FLAG_FIRST_PIPE_INSTANCE`
                    // remains continuously held with zero squatting gap.
                    let _sd = sd;
                    run_pipe_loop(pipe, stop_bg, io_event, on_cmd);
                })
                .map_err(SingleInstanceBindError::Io)?;

            Ok(Self {
                stop_event,
                thread: Some(thread),
            })
        }
    }

    impl Drop for WindowsServer {
        fn drop(&mut self) {
            unsafe {
                let _ = SetEvent(self.stop_event.0);
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn run_pipe_loop(
        pipe: OwnedHandle,
        stop_event: Arc<OwnedHandle>,
        io_event: OwnedHandle,
        on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync>,
    ) {
        loop {
            unsafe {
                let _ = ResetEvent(io_event.0);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event.0,
                ..Default::default()
            };
            let connected = match unsafe { ConnectNamedPipe(pipe.0, Some(&raw mut ov)) } {
                Ok(()) => true,
                Err(e) if e.code() == HRESULT::from_win32(ERROR_PIPE_CONNECTED.0) => true,
                Err(e) if e.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                    let handles = [stop_event.0, io_event.0];
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        let mut canceled: u32 = 0;
                        unsafe {
                            let _ = CancelIoEx(pipe.0, Some(&raw const ov));
                            let _ = GetOverlappedResult(pipe.0, &raw const ov, &mut canceled, true);
                        }
                        break;
                    }
                    if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                        let mut transferred: u32 = 0;
                        unsafe {
                            GetOverlappedResult(pipe.0, &raw const ov, &mut transferred, false)
                                .is_ok()
                        }
                    } else {
                        let mut canceled: u32 = 0;
                        unsafe {
                            let _ = CancelIoEx(pipe.0, Some(&raw const ov));
                            let _ = GetOverlappedResult(pipe.0, &raw const ov, &mut canceled, true);
                        }
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "single-instance ConnectNamedPipe failed");
                    if unsafe { WaitForSingleObject(stop_event.0, 25) } == WAIT_OBJECT_0 {
                        break;
                    }
                    false
                }
            };

            if !connected {
                unsafe {
                    let _ = DisconnectNamedPipe(pipe.0);
                }
                continue;
            }

            match read_bounded_line_overlapped(
                pipe.0,
                io_event.0,
                Some(stop_event.0),
                MAX_CMD_BYTES,
                IO_TIMEOUT_MS,
            ) {
                Ok(Some(line)) if !line.is_empty() => {
                    match serde_json::from_slice::<SingleInstanceCmd>(&line) {
                        Ok(cmd) => {
                            on_cmd(cmd);
                            let _ = overlapped_write_all(
                                pipe.0,
                                io_event.0,
                                Some(stop_event.0),
                                ACK_BYTES,
                                IO_TIMEOUT_MS,
                            );
                            unsafe {
                                let _ = FlushFileBuffers(pipe.0);
                            }
                        }
                        Err(_) => {
                            tracing::warn!("ignoring malformed single-instance JSON command");
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "failed reading single-instance pipe command");
                }
            }

            unsafe {
                let _ = DisconnectNamedPipe(pipe.0);
            }
        }
    }
}
