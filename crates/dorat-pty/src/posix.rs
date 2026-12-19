use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{ForegroundProcessInfo, PtyExitStatus, PtyOutputMsg, PtySize, PtySpawnOpts};

const READ_BUF_SIZE: usize = 65_536;
const DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(200);
const DRAIN_MAX_TOTAL: Duration = Duration::from_secs(5);
const KILL_GRACE_TIMEOUT: Duration = Duration::from_millis(300);

struct OwnedFd(RawFd);

impl OwnedFd {
    fn raw(&self) -> RawFd {
        self.0
    }

    fn into_raw(self) -> RawFd {
        let fd = self.0;
        std::mem::forget(self);
        fd
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

struct SharedState {
    child_exited: AtomicBool,
    shutdown_requested: AtomicBool,
    exit_status: Mutex<Option<PtyExitStatus>>,
    exit_cv: Condvar,
}

pub(crate) struct PosixPty {
    master_fd: RawFd,
    exit_pipe_rd: RawFd,
    exit_pipe_wr: RawFd,
    shutdown_pipe_rd: RawFd,
    shutdown_pipe_wr: RawFd,
    child_pid: libc::pid_t,
    shared: Arc<SharedState>,
    write_lock: Mutex<()>,
    kill_lock: Mutex<()>,
    read_thread: Mutex<Option<JoinHandle<()>>>,
    wait_thread: Mutex<Option<JoinHandle<()>>>,
}

impl PosixPty {
    pub(crate) fn spawn<F>(opts: PtySpawnOpts, on_output: F) -> io::Result<Self>
    where
        F: FnMut(PtyOutputMsg) + Send + 'static,
    {
        let ws = make_winsize(opts.size);
        let (master_fd, slave_fd) = open_pty_pair(ws)?;

        set_cloexec(master_fd.raw())?;
        set_cloexec(slave_fd.raw())?;
        set_iutf8(slave_fd.raw());
        apply_winsize(master_fd.raw(), ws)?;

        let (exit_pipe_rd, exit_pipe_wr) = open_cloexec_pipe(true)?;
        let (shutdown_pipe_rd, shutdown_pipe_wr) = open_cloexec_pipe(true)?;
        // Blocking read / blocking write on exec-err pipe so parent synchronizes on child execve.
        let (exec_err_rd, exec_err_wr) = open_cloexec_pipe(false)?;

        let (shell_str, exec_path, argv_cstrings) = prepare_exec_and_argv(&opts)?;
        let (env_cstrings, home_cstr) = prepare_envp(&opts, &shell_str)?;
        let cwd_cstr = match &opts.cwd {
            Some(path) => Some(path_to_cstring(path)?),
            None => None,
        };

        let argv_ptrs: Vec<*const libc::c_char> = argv_cstrings
            .iter()
            .map(|s| s.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let envp_ptrs: Vec<*const libc::c_char> = env_cstrings
            .iter()
            .map(|s| s.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();

        // Safety: all allocations and CString preparations are completed above.
        // Between fork() and execve()/_exit(), the child executes only async-signal-safe syscalls.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }

        if pid == 0 {
            unsafe {
                child_exec(
                    master_fd.raw(),
                    slave_fd.raw(),
                    exit_pipe_rd.raw(),
                    exit_pipe_wr.raw(),
                    shutdown_pipe_rd.raw(),
                    shutdown_pipe_wr.raw(),
                    exec_err_rd.raw(),
                    exec_err_wr.raw(),
                    exec_path.as_ptr(),
                    argv_ptrs.as_ptr(),
                    envp_ptrs.as_ptr(),
                    cwd_cstr
                        .as_ref()
                        .map_or(std::ptr::null(), |s| s.as_ptr()),
                    home_cstr
                        .as_ref()
                        .map_or(std::ptr::null(), |s| s.as_ptr()),
                );
            }
        }

        // Parent: close child-side FDs immediately.
        drop(slave_fd);
        drop(exec_err_wr);

        // Wait for child execve (CLOEXEC closes exec_err_wr -> EOF = success; 4 bytes = errno).
        if let Some(child_errno) = read_exec_errno(exec_err_rd.raw()) {
            drop(exec_err_rd);
            reap_pid_blocking(pid);
            return Err(io::Error::from_raw_os_error(child_errno));
        }
        drop(exec_err_rd);

        set_nonblock(master_fd.raw())?;

        let shared = Arc::new(SharedState {
            child_exited: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            exit_status: Mutex::new(None),
            exit_cv: Condvar::new(),
        });

        let master_raw = master_fd.raw();
        let exit_rd_raw = exit_pipe_rd.raw();
        let exit_wr_raw = exit_pipe_wr.raw();
        let shutdown_rd_raw = shutdown_pipe_rd.raw();

        let shared_read = Arc::clone(&shared);
        let read_thread = match thread::Builder::new()
            .name("dorat-pty-read".to_string())
            .spawn(move || {
                read_loop(
                    master_raw,
                    exit_rd_raw,
                    shutdown_rd_raw,
                    shared_read,
                    on_output,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                reap_pid_blocking(pid);
                return Err(err);
            }
        };

        let shared_wait = Arc::clone(&shared);
        let wait_thread = match thread::Builder::new()
            .name("dorat-pty-wait".to_string())
            .spawn(move || {
                wait_loop(pid, exit_wr_raw, shared_wait);
            }) {
            Ok(handle) => handle,
            Err(err) => {
                shared.shutdown_requested.store(true, Ordering::Release);
                let byte = [1u8];
                unsafe {
                    let _ = libc::write(shutdown_pipe_wr.raw(), byte.as_ptr().cast(), 1);
                    libc::kill(-pid, libc::SIGKILL);
                }
                let _ = read_thread.join();
                reap_pid_blocking(pid);
                return Err(err);
            }
        };

        Ok(Self {
            master_fd: master_fd.into_raw(),
            exit_pipe_rd: exit_pipe_rd.into_raw(),
            exit_pipe_wr: exit_pipe_wr.into_raw(),
            shutdown_pipe_rd: shutdown_pipe_rd.into_raw(),
            shutdown_pipe_wr: shutdown_pipe_wr.into_raw(),
            child_pid: pid,
            shared,
            write_lock: Mutex::new(()),
            kill_lock: Mutex::new(()),
            read_thread: Mutex::new(Some(read_thread)),
            wait_thread: Mutex::new(Some(wait_thread)),
        })
    }

    pub(crate) fn write_all(&self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.shared.shutdown_requested.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pty handle is shutting down",
            ));
        }
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut offset = 0usize;
        while offset < data.len() {
            if self.shared.shutdown_requested.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pty handle is shutting down",
                ));
            }
            let rc = unsafe {
                libc::write(
                    self.master_fd,
                    data[offset..].as_ptr().cast(),
                    data.len() - offset,
                )
            };
            if rc > 0 {
                offset += rc as usize;
                continue;
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pty master write returned 0 bytes",
                ));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => {
                    let mut fds = [
                        libc::pollfd {
                            fd: self.master_fd,
                            events: libc::POLLOUT,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: self.shutdown_pipe_rd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let pr = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                    if pr < 0 {
                        let poll_err = io::Error::last_os_error();
                        if poll_err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(poll_err);
                    }
                    if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "pty handle is shutting down",
                        ));
                    }
                    if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "pty master closed while writing",
                        ));
                    }
                }
                _ => return Err(err),
            }
        }
        Ok(())
    }

    pub(crate) fn resize(&self, size: PtySize) -> io::Result<()> {
        let ws = make_winsize(size);
        apply_winsize(self.master_fd, ws)
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        if self.shared.child_exited.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.kill_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.child_exited.load(Ordering::Acquire) {
            return Ok(());
        }

        let pgid = -self.child_pid;
        send_signal_to_pgrp_or_pid(pgid, self.child_pid, libc::SIGHUP);

        let deadline = Instant::now() + KILL_GRACE_TIMEOUT;
        let mut status_guard = self
            .shared
            .exit_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while status_guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .shared
                .exit_cv
                .wait_timeout(status_guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            status_guard = guard;
        }
        let still_running = status_guard.is_none();
        drop(status_guard);

        if still_running {
            tracing::debug!(
                pid = self.child_pid,
                "child did not exit after SIGHUP grace; escalating to SIGKILL"
            );
            send_signal_to_pgrp_or_pid(pgid, self.child_pid, libc::SIGKILL);
        }

        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        if !self.shared.shutdown_requested.swap(true, Ordering::AcqRel) {
            let byte = [1u8];
            unsafe {
                let _ = libc::write(self.shutdown_pipe_wr, byte.as_ptr().cast(), 1);
            }
        }
    }

    pub(crate) fn is_conpty_fallback(&self) -> bool {
        false
    }

    pub(crate) fn child_pid(&self) -> u32 {
        self.child_pid as u32
    }

    pub(crate) fn shell_exe(&self) -> Option<&str> {
        None
    }

    pub(crate) fn foreground_cwd(&self) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            if self.child_pid <= 0 || self.shared.child_exited.load(Ordering::Acquire) {
                return None;
            }
            macos_foreground_cwd(self.child_pid)
        }
        #[cfg(target_os = "linux")]
        {
            if self.child_pid <= 0 || self.shared.child_exited.load(Ordering::Acquire) {
                return None;
            }
            linux_foreground_cwd(self.master_fd, self.child_pid)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            None
        }
    }

    pub(crate) fn foreground_process(
        &self,
        _recognizes: &dyn Fn(&str) -> bool,
    ) -> Option<ForegroundProcessInfo> {
        if self.child_pid <= 0 || self.shared.child_exited.load(Ordering::Acquire) {
            return None;
        }

        #[cfg(target_os = "macos")]
        let pgid = macos_foreground_pgid(self.child_pid)?;

        #[cfg(not(target_os = "macos"))]
        let pgid = {
            let pgid = unsafe { libc::tcgetpgrp(self.master_fd) };
            if pgid <= 0 {
                return None;
            }
            pgid
        };

        let pgid_u32 = u32::try_from(pgid).ok();
        if pgid == self.child_pid {
            // Check whether the root shell was replaced in-place via `exec <program>` (same
            // PID/PGID, non-shell executable name). If the executable still looks like a POSIX
            // shell (or cannot be resolved), report `is_shell = true` as normal.
            if let Some(name) = posix_process_name(pgid)
                && !name.is_empty()
                && !is_known_posix_shell_name(&name)
            {
                let script_hint = if crate::is_runtime_wrapper(&name) {
                    posix_runtime_script_hint(pgid)
                } else {
                    None
                };
                return Some(ForegroundProcessInfo {
                    name,
                    script_hint,
                    is_shell: false,
                    pgid: pgid_u32,
                });
            }
            return Some(ForegroundProcessInfo {
                name: String::new(),
                script_hint: None,
                is_shell: true,
                pgid: pgid_u32,
            });
        }

        let name = posix_process_name(pgid).unwrap_or_default();
        let script_hint = if crate::is_runtime_wrapper(&name) {
            posix_runtime_script_hint(pgid)
        } else {
            None
        };

        Some(ForegroundProcessInfo {
            name,
            script_hint,
            is_shell: false,
            pgid: pgid_u32,
        })
    }
}

fn is_known_posix_shell_name(raw_name: &str) -> bool {
    let trimmed = raw_name.trim().trim_start_matches('-');
    let base = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "ksh93"
            | "mksh"
            | "ash"
            | "tcsh"
            | "csh"
            | "nu"
            | "nushell"
            | "elvish"
            | "pwsh"
            | "ion"
            | "xonsh"
            | "login"
    )
}

#[cfg(target_os = "macos")]
fn macos_foreground_pgid(child_pid: libc::pid_t) -> Option<libc::pid_t> {
    let mut bsd_info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let bsd_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            child_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut bsd_info).cast(),
            bsd_size,
        )
    };
    if rc != bsd_size {
        return None;
    }
    let tpgid = bsd_info.e_tpgid as libc::pid_t;
    if tpgid > 0 { Some(tpgid) } else { None }
}

#[cfg(target_os = "macos")]
fn macos_foreground_cwd(child_pid: libc::pid_t) -> Option<PathBuf> {
    let fg_pid = macos_foreground_pgid(child_pid).unwrap_or(child_pid);

    if let Some(path) = macos_pid_cwd(fg_pid) {
        return Some(path);
    }
    if fg_pid != child_pid {
        return macos_pid_cwd(child_pid);
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_foreground_cwd(master_fd: RawFd, child_pid: libc::pid_t) -> Option<PathBuf> {
    let tc_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    let fg_pid = if tc_pgid > 0 { tc_pgid } else { child_pid };

    if let Ok(path) = std::fs::read_link(format!("/proc/{fg_pid}/cwd")) {
        return Some(path);
    }
    if fg_pid != child_pid {
        return std::fs::read_link(format!("/proc/{child_pid}/cwd")).ok();
    }
    None
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_name(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn posix_process_name(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut buf = [0u8; 256];
    let n = unsafe { proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let raw_len = (n as usize).min(buf.len());
    let nul_pos = buf[..raw_len]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_len);
    let name = String::from_utf8_lossy(&buf[..nul_pos]).trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(target_os = "macos")]
fn posix_runtime_script_hint(pid: libc::pid_t) -> Option<String> {
    const MAX_PROCARGS2_BYTES: usize = 256 * 1024;
    if pid <= 0 {
        return None;
    }

    let mut mib: [libc::c_int; 3] = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let probe_rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if probe_rc != 0 || size < 4 {
        return None;
    }

    let cap = size.min(MAX_PROCARGS2_BYTES);
    let mut buf = vec![0u8; cap];
    let mut len: libc::size_t = cap;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };

    let valid_len = if rc == 0
        || (io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) && len > 0)
    {
        len.min(buf.len())
    } else {
        return None;
    };

    let args = crate::parse_macos_procargs2(&buf[..valid_len])?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    crate::extract_runtime_script_hint(&refs)
}

#[cfg(not(target_os = "macos"))]
fn posix_process_name(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = raw.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(not(target_os = "macos"))]
fn posix_runtime_script_hint(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(&bytes);
    if trimmed.is_empty() {
        return None;
    }
    let args: Vec<std::borrow::Cow<'_, str>> = trimmed
        .split(|&b| b == 0)
        .map(String::from_utf8_lossy)
        .collect();
    let refs: Vec<&str> = args.iter().map(std::borrow::Cow::as_ref).collect();
    crate::extract_runtime_script_hint(&refs)
}

#[cfg(target_os = "macos")]
fn macos_pid_cwd(pid: libc::c_int) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let mut vnode_info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let vnode_size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut vnode_info).cast(),
            vnode_size,
        )
    };
    if rc != vnode_size {
        return None;
    }
    let max_len = std::mem::size_of_val(&vnode_info.pvi_cdir.vip_path);
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const vnode_info.pvi_cdir.vip_path).cast::<u8>(),
            max_len,
        )
    };
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(max_len);
    if nul_pos == 0 {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(&bytes[..nul_pos])))
}

impl Drop for PosixPty {
    fn drop(&mut self) {
        // 1. Stop the reader thread first so no thread touches `master_fd` after we close it.
        self.shutdown();

        if let Some(handle) = self
            .read_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }

        // 2. Close `master_fd` BEFORE killing/waiting on the child: on macOS XNU, closing
        //    the master side immediately unblocks any slave `tty_close`/`ttydrain` flush so
        //    the child can never deadlock in `?Es` (`P_WEXIT`) while `waitpid` waits for it.
        if self.master_fd >= 0 {
            unsafe {
                libc::close(self.master_fd);
            }
            self.master_fd = -1;
        }

        // 3. Ensure child process group terminates and reap via `wait_thread`.
        if !self.shared.child_exited.load(Ordering::Acquire) {
            let _ = self.kill();
        }

        if let Some(handle) = self
            .wait_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }

        unsafe {
            libc::close(self.exit_pipe_rd);
            libc::close(self.exit_pipe_wr);
            libc::close(self.shutdown_pipe_rd);
            libc::close(self.shutdown_pipe_wr);
        }
    }
}

fn make_winsize(size: PtySize) -> libc::winsize {
    let xpixel = (size.cols as u32)
        .saturating_mul(size.cell_w_px)
        .min(u16::MAX as u32) as u16;
    let ypixel = (size.rows as u32)
        .saturating_mul(size.cell_h_px)
        .min(u16::MAX as u32) as u16;
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: xpixel,
        ws_ypixel: ypixel,
    }
}

fn open_pty_pair(#[allow(unused_mut)] mut ws: libc::winsize) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master_fd: RawFd = -1;
    let mut slave_fd: RawFd = -1;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            &ws,
        )
    };

    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((OwnedFd(master_fd), OwnedFd(slave_fd)))
}

fn apply_winsize(fd: RawFd, ws: libc::winsize) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_iutf8(fd: RawFd) {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) == 0 {
            tio.c_iflag |= libc::IUTF8;
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &tio);
        }
    }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_cloexec_pipe(nonblock: bool) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [RawFd; 2] = [-1, -1];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let rd = OwnedFd(fds[0]);
    let wr = OwnedFd(fds[1]);
    set_cloexec(rd.raw())?;
    set_cloexec(wr.raw())?;
    if nonblock {
        set_nonblock(rd.raw())?;
        set_nonblock(wr.raw())?;
    }
    Ok((rd, wr))
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

fn resolve_executable(program: &str) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(program);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    PathBuf::from(program)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn prepare_exec_and_argv(opts: &PtySpawnOpts) -> io::Result<(String, CString, Vec<CString>)> {
    let explicit_shell = opts.shell.as_deref().filter(|s| !s.is_empty());

    let (shell_str, argv0) = match explicit_shell {
        Some(shell) => (shell.to_string(), shell.to_string()),
        None => {
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/bin/sh".to_string());
            let argv0 = {
                let base = Path::new(&shell)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("sh");
                format!("-{base}")
            };
            (shell, argv0)
        }
    };

    let exec_path = resolve_executable(&shell_str);
    let exec_cstr = path_to_cstring(&exec_path)?;

    let mut argv = Vec::with_capacity(1 + opts.args.len());
    argv.push(CString::new(argv0).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "argv[0] contains interior NUL byte",
        )
    })?);
    for arg in &opts.args {
        argv.push(CString::new(arg.as_str()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "argument contains interior NUL byte",
            )
        })?);
    }

    Ok((shell_str, exec_cstr, argv))
}

fn prepare_envp(opts: &PtySpawnOpts, shell_path: &str) -> io::Result<(Vec<CString>, Option<CString>)> {
    let mut env_map: BTreeMap<OsString, OsString> = std::env::vars_os().collect();

    // Required dorat defaults
    env_map.insert(OsString::from("TERM"), OsString::from("xterm-256color"));
    env_map.insert(OsString::from("COLORTERM"), OsString::from("truecolor"));
    env_map.insert(OsString::from("TERM_PROGRAM"), OsString::from("dorat"));

    // Caller overrides take precedence over defaults
    for (k, v) in &opts.env {
        env_map.insert(OsString::from(k), OsString::from(v));
    }

    // Apply shell-specific tab ID & history integration (Bash/Zsh) while preserving
    // any inherited or caller-provided PROMPT_COMMAND.
    crate::shell_hook::apply_posix_shell_integration(shell_path, opts, &mut env_map);
    crate::shell_hook::apply_zsh_zdotdir_shim(shell_path, opts, &mut env_map);

    let home_cstr = env_map
        .get(OsStr::new("HOME"))
        .and_then(|v| CString::new(v.as_bytes()).ok());

    let mut envp = Vec::with_capacity(env_map.len());
    for (k, v) in env_map {
        let mut entry = Vec::with_capacity(k.as_bytes().len() + 1 + v.as_bytes().len());
        entry.extend_from_slice(k.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        if let Ok(cstr) = CString::new(entry) {
            envp.push(cstr);
        }
    }

    Ok((envp, home_cstr))
}

fn read_exec_errno(fd: RawFd) -> Option<i32> {
    let mut buf = [0u8; 4];
    let mut got = 0usize;
    while got < buf.len() {
        let rc = unsafe { libc::read(fd, buf[got..].as_mut_ptr().cast(), buf.len() - got) };
        if rc > 0 {
            got += rc as usize;
        } else if rc == 0 {
            break;
        } else {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            break;
        }
    }
    if got == 4 {
        Some(i32::from_ne_bytes(buf))
    } else {
        None
    }
}

fn reap_pid_blocking(pid: libc::pid_t) {
    loop {
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn send_signal_to_pgrp_or_pid(pgid: libc::pid_t, pid: libc::pid_t, sig: libc::c_int) {
    let rc = unsafe { libc::kill(pgid, sig) };
    if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        unsafe {
            let _ = libc::kill(pid, sig);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn child_exec(
    master_fd: RawFd,
    slave_fd: RawFd,
    exit_pipe_rd: RawFd,
    exit_pipe_wr: RawFd,
    shutdown_pipe_rd: RawFd,
    shutdown_pipe_wr: RawFd,
    exec_err_rd: RawFd,
    mut exec_err_wr: RawFd,
    exec_path: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
    cwd: *const libc::c_char,
    home: *const libc::c_char,
) -> ! {
    unsafe {
        libc::close(master_fd);
        libc::close(exit_pipe_rd);
        libc::close(exit_pipe_wr);
        libc::close(shutdown_pipe_rd);
        libc::close(shutdown_pipe_wr);
        libc::close(exec_err_rd);

        // Restore default signal dispositions (Rust runtime ignores SIGPIPE!) and clear mask.
        let mut empty_set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty_set);
        libc::sigprocmask(libc::SIG_SETMASK, &empty_set, std::ptr::null_mut());
        for sig in [
            libc::SIGPIPE,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGCHLD,
        ] {
            libc::signal(sig, libc::SIG_DFL);
        }

        // Ensure exec_err_wr does not occupy stdio FDs 0..=2 before login_tty dup2s them.
        if exec_err_wr <= 2 {
            let duped = libc::fcntl(exec_err_wr, libc::F_DUPFD_CLOEXEC, 3);
            if duped >= 3 {
                libc::close(exec_err_wr);
                exec_err_wr = duped;
            }
        }

        if libc::login_tty(slave_fd) < 0 {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            let bytes = errno.to_ne_bytes();
            let _ = libc::write(exec_err_wr, bytes.as_ptr().cast(), bytes.len());
            libc::_exit(127);
        }

        // Defensive: clear FD_CLOEXEC on stdio in case slave_fd was already 0, 1, or 2.
        for std_fd in [0, 1, 2] {
            let flags = libc::fcntl(std_fd, libc::F_GETFD);
            if flags >= 0 && (flags & libc::FD_CLOEXEC) != 0 {
                let _ = libc::fcntl(std_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
        }

        let moved = if !cwd.is_null() {
            libc::chdir(cwd) == 0
        } else {
            false
        };
        if !moved && !home.is_null() {
            let _ = libc::chdir(home);
        }

        libc::execve(exec_path, argv, envp);

        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::ENOENT);
        let bytes = errno.to_ne_bytes();
        let _ = libc::write(exec_err_wr, bytes.as_ptr().cast(), bytes.len());
        libc::_exit(127);
    }
}

fn wait_loop(child_pid: libc::pid_t, exit_pipe_wr: RawFd, shared: Arc<SharedState>) {
    let status = loop {
        let mut raw_status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(child_pid, &mut raw_status, 0) };
        if rc < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            break PtyExitStatus {
                code: -1,
                signal: None,
            };
        }
        if libc::WIFEXITED(raw_status) {
            break PtyExitStatus {
                code: libc::WEXITSTATUS(raw_status),
                signal: None,
            };
        }
        if libc::WIFSIGNALED(raw_status) {
            let sig = libc::WTERMSIG(raw_status);
            break PtyExitStatus {
                code: 128 + sig,
                signal: Some(signal_name(sig)),
            };
        }
    };

    {
        let mut slot = shared.exit_status.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(status);
        shared.child_exited.store(true, Ordering::Release);
        shared.exit_cv.notify_all();
    }

    let byte = [1u8];
    unsafe {
        let _ = libc::write(exit_pipe_wr, byte.as_ptr().cast(), 1);
    }
}

fn read_loop<F>(
    master_fd: RawFd,
    exit_pipe_rd: RawFd,
    shutdown_pipe_rd: RawFd,
    shared: Arc<SharedState>,
    mut on_output: F,
) where
    F: FnMut(PtyOutputMsg) + Send + 'static,
{
    let mut buf = vec![0u8; READ_BUF_SIZE];
    let mut master_eof = false;
    let mut exit_notified = false;
    let mut idle_deadline: Option<Instant> = None;
    let mut hard_deadline: Option<Instant> = None;
    let mut poll_fatal = false;

    while !(master_eof && exit_notified) {
        if shared.shutdown_requested.load(Ordering::Acquire) {
            return;
        }

        let timeout_ms: libc::c_int = if exit_notified && !master_eof {
            let now = Instant::now();
            let idle = idle_deadline.unwrap_or_else(|| now + DRAIN_IDLE_TIMEOUT);
            let hard = hard_deadline.unwrap_or_else(|| now + DRAIN_MAX_TOTAL);
            let deadline = idle.min(hard);
            if now >= deadline {
                break;
            }
            deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, libc::c_int::MAX as u128) as libc::c_int
        } else {
            -1
        };

        let mut fds = [
            libc::pollfd {
                fd: if master_eof { -1 } else { master_fd },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if exit_notified { -1 } else { exit_pipe_rd },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown_pipe_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let pr = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if pr < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            tracing::warn!(errno, "pty read_loop poll failed; terminating reader");
            poll_fatal = true;
            break;
        }

        // Teardown requested by Drop.
        if (fds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return;
        }

        // Post-exit drain idle window elapsed with no new output.
        if pr == 0 {
            if exit_notified {
                break;
            }
            continue;
        }

        let mut exit_just_notified = false;
        if !exit_notified && (fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut drain_buf = [0u8; 16];
            unsafe {
                let _ = libc::read(
                    exit_pipe_rd,
                    drain_buf.as_mut_ptr().cast(),
                    drain_buf.len(),
                );
            }
            let now = Instant::now();
            exit_notified = true;
            exit_just_notified = true;
            idle_deadline = Some(now + DRAIN_IDLE_TIMEOUT);
            hard_deadline = Some(now + DRAIN_MAX_TOTAL);
        }

        let master_revents = fds[0].revents;
        if !master_eof
            && ((master_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
                || exit_just_notified)
        {
            if (master_revents & libc::POLLNVAL) != 0 {
                master_eof = true;
                continue;
            }

            let mut since_wake: usize = 0;
            let mut hit_eof = false;
            let mut hit_eagain = false;

            while since_wake < buf.len() {
                let rc = unsafe {
                    libc::read(
                        master_fd,
                        buf[since_wake..].as_mut_ptr().cast(),
                        buf.len() - since_wake,
                    )
                };
                if rc > 0 {
                    since_wake += rc as usize;
                } else if rc == 0 {
                    hit_eof = true;
                    break;
                } else {
                    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if errno == libc::EINTR {
                        continue;
                    } else if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                        hit_eagain = true;
                        break;
                    } else {
                        // EIO (Linux when all slave FDs close) or fatal error.
                        hit_eof = true;
                        break;
                    }
                }
            }

            if since_wake > 0 {
                on_output(PtyOutputMsg::Data(buf[..since_wake].to_vec()));
                if shared.shutdown_requested.load(Ordering::Acquire) {
                    return;
                }
                if exit_notified {
                    idle_deadline = Some(Instant::now() + DRAIN_IDLE_TIMEOUT);
                }
            }

            let hup_without_data = hit_eagain
                && since_wake == 0
                && (master_revents & (libc::POLLHUP | libc::POLLERR)) != 0
                && (master_revents & libc::POLLIN) == 0;
            if hit_eof || hup_without_data {
                master_eof = true;
            }
        }
    }

    if (exit_notified || poll_fatal) && !shared.shutdown_requested.load(Ordering::Acquire) {
        let status = shared
            .exit_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or(PtyExitStatus {
                code: -1,
                signal: None,
            });
        on_output(PtyOutputMsg::Exited(status));
    }
}

fn signal_name(sig: libc::c_int) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".to_string(),
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGQUIT => "SIGQUIT".to_string(),
        libc::SIGILL => "SIGILL".to_string(),
        libc::SIGTRAP => "SIGTRAP".to_string(),
        libc::SIGABRT => "SIGABRT".to_string(),
        libc::SIGBUS => "SIGBUS".to_string(),
        libc::SIGFPE => "SIGFPE".to_string(),
        libc::SIGKILL => "SIGKILL".to_string(),
        libc::SIGUSR1 => "SIGUSR1".to_string(),
        libc::SIGSEGV => "SIGSEGV".to_string(),
        libc::SIGUSR2 => "SIGUSR2".to_string(),
        libc::SIGPIPE => "SIGPIPE".to_string(),
        libc::SIGALRM => "SIGALRM".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        libc::SIGCHLD => "SIGCHLD".to_string(),
        libc::SIGCONT => "SIGCONT".to_string(),
        libc::SIGSTOP => "SIGSTOP".to_string(),
        libc::SIGTSTP => "SIGTSTP".to_string(),
        libc::SIGTTIN => "SIGTTIN".to_string(),
        libc::SIGTTOU => "SIGTTOU".to_string(),
        libc::SIGURG => "SIGURG".to_string(),
        libc::SIGXCPU => "SIGXCPU".to_string(),
        libc::SIGXFSZ => "SIGXFSZ".to_string(),
        libc::SIGVTALRM => "SIGVTALRM".to_string(),
        libc::SIGPROF => "SIGPROF".to_string(),
        libc::SIGWINCH => "SIGWINCH".to_string(),
        libc::SIGIO => "SIGIO".to_string(),
        libc::SIGSYS => "SIGSYS".to_string(),
        other => format!("SIG({other})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_winsize_includes_pixel_dimensions() {
        let size = PtySize {
            cols: 100,
            rows: 40,
            cell_w_px: 9,
            cell_h_px: 18,
        };
        let ws = make_winsize(size);
        assert_eq!(ws.ws_col, 100);
        assert_eq!(ws.ws_row, 40);
        assert_eq!(ws.ws_xpixel, 900);
        assert_eq!(ws.ws_ypixel, 720);

        let (master, _slave) = open_pty_pair(ws).expect("open_pty_pair failed");
        apply_winsize(master.raw(), ws).expect("apply_winsize failed");

        let mut queried: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(master.raw(), libc::TIOCGWINSZ, &mut queried) };
        assert_eq!(rc, 0);
        assert_eq!(queried.ws_col, 100);
        assert_eq!(queried.ws_row, 40);
        assert_eq!(queried.ws_xpixel, 900);
        assert_eq!(queried.ws_ypixel, 720);
    }

    #[test]
    fn test_signal_name_mappings() {
        assert_eq!(signal_name(libc::SIGKILL), "SIGKILL");
        assert_eq!(signal_name(libc::SIGTERM), "SIGTERM");
        assert_eq!(signal_name(libc::SIGHUP), "SIGHUP");
        assert_eq!(signal_name(libc::SIGINT), "SIGINT");
    }
}
