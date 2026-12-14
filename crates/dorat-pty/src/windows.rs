use std::collections::BTreeMap;
use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{ForegroundProcessInfo, PtyExitStatus, PtyOutputMsg, PtySize, PtySpawnOpts};

#[allow(clippy::upper_case_acronyms)]
type HANDLE = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HMODULE = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HPCON = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type BOOL = i32;
#[allow(clippy::upper_case_acronyms)]
type DWORD = u32;
#[allow(clippy::upper_case_acronyms)]
type HRESULT = i32;
#[allow(clippy::upper_case_acronyms)]
type NTSTATUS = i32;
#[allow(clippy::upper_case_acronyms)]
type WCHAR = u16;

const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
const INVALID_FILE_ATTRIBUTES: DWORD = 0xFFFF_FFFF;
const FILE_ATTRIBUTE_DIRECTORY: DWORD = 0x0000_0010;
const TH32CS_SNAPPROCESS: DWORD = 0x0000_0002;
const MAX_PATH: usize = 260;
const MAX_SNAPSHOT_PROCESSES: usize = 4096;

const EXTENDED_STARTUPINFO_PRESENT: DWORD = 0x0008_0000;
const CREATE_UNICODE_ENVIRONMENT: DWORD = 0x0000_0400;
const STARTF_USESTDHANDLES: DWORD = 0x0000_0100;
const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
const PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES: DWORD = 0x0000_0008;

const PIPE_ACCESS_INBOUND: DWORD = 0x0000_0001;
const FILE_FLAG_FIRST_PIPE_INSTANCE: DWORD = 0x0008_0000;
const FILE_FLAG_OVERLAPPED: DWORD = 0x4000_0000;
const PIPE_TYPE_BYTE: DWORD = 0x0000_0000;
const PIPE_WAIT: DWORD = 0x0000_0000;
const PIPE_REJECT_REMOTE_CLIENTS: DWORD = 0x0000_0008;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: DWORD = 0x0000_0002;
const GENERIC_WRITE: DWORD = 0x4000_0000;
const OPEN_EXISTING: DWORD = 3;

const INFINITE: DWORD = 0xFFFF_FFFF;
const WAIT_OBJECT_0: DWORD = 0;
const WAIT_TIMEOUT: DWORD = 0x0000_0102;
const ERROR_IO_PENDING: DWORD = 997;
const ERROR_OPERATION_ABORTED: DWORD = 995;

const CHILD_EXIT_GRACE_MS: DWORD = 1000;
const CHILD_TERMINATE_WAIT_MS: DWORD = 500;
const DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(200);
const DRAIN_MAX_TOTAL: Duration = Duration::from_secs(5);
const READ_BUF_SIZE: usize = 128 * 1024;

static PIPE_SEQ: AtomicU32 = AtomicU32::new(0);
static CONPTY_API: OnceLock<Result<ConPtyApi, String>> = OnceLock::new();

#[repr(C)]
#[derive(Clone, Copy)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
struct SecurityAttributes {
    n_length: DWORD,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: BOOL,
}

#[repr(C)]
struct StartupInfoW {
    cb: DWORD,
    lp_reserved: *mut WCHAR,
    lp_desktop: *mut WCHAR,
    lp_title: *mut WCHAR,
    dw_x: DWORD,
    dw_y: DWORD,
    dw_x_size: DWORD,
    dw_y_size: DWORD,
    dw_x_count_chars: DWORD,
    dw_y_count_chars: DWORD,
    dw_fill_attribute: DWORD,
    dw_flags: DWORD,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: HANDLE,
    h_std_output: HANDLE,
    h_std_error: HANDLE,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    lp_attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    h_process: HANDLE,
    h_thread: HANDLE,
    dw_process_id: DWORD,
    dw_thread_id: DWORD,
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: DWORD,
    offset_high: DWORD,
    h_event: HANDLE,
}

#[repr(C)]
struct ProcessEntry32W {
    dw_size: DWORD,
    cnt_usage: DWORD,
    th32_process_id: DWORD,
    th32_default_heap_id: usize,
    th32_module_id: DWORD,
    cnt_threads: DWORD,
    th32_parent_process_id: DWORD,
    pc_pri_class_base: i32,
    dw_flags: DWORD,
    sz_exe_file: [WCHAR; MAX_PATH],
}

type ConptyCreateFn =
    unsafe extern "system" fn(Coord, HANDLE, HANDLE, DWORD, *mut HPCON) -> HRESULT;
type ConptyResizeFn = unsafe extern "system" fn(HPCON, Coord) -> HRESULT;
type ConptyCloseFn = unsafe extern "system" fn(HPCON);
type ConptyReleaseFn = unsafe extern "system" fn(HPCON) -> HRESULT;
type ConptyShowHideFn = unsafe extern "system" fn(HPCON, BOOL) -> HRESULT;

#[derive(Clone, Copy)]
struct ConPtyApi {
    create: ConptyCreateFn,
    resize: ConptyResizeFn,
    close: ConptyCloseFn,
    release: Option<ConptyReleaseFn>,
    show_hide: Option<ConptyShowHideFn>,
    is_fallback: bool,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleFileNameW(hModule: HMODULE, lpFilename: *mut WCHAR, nSize: DWORD) -> DWORD;
    fn GetFileAttributesW(lpFileName: *const WCHAR) -> DWORD;
    fn LoadLibraryW(lpLibFileName: *const WCHAR) -> HMODULE;
    fn FreeLibrary(hLibModule: HMODULE) -> BOOL;
    fn GetModuleHandleW(lpModuleName: *const WCHAR) -> HMODULE;
    fn GetProcAddress(hModule: HMODULE, lpProcName: *const u8) -> *const c_void;

    fn CreatePipe(
        hReadPipe: *mut HANDLE,
        hWritePipe: *mut HANDLE,
        lpPipeAttributes: *const SecurityAttributes,
        nSize: DWORD,
    ) -> BOOL;
    fn CreateNamedPipeW(
        lpName: *const WCHAR,
        dwOpenMode: DWORD,
        dwPipeMode: DWORD,
        nMaxInstances: DWORD,
        nOutBufferSize: DWORD,
        nInBufferSize: DWORD,
        nDefaultTimeOut: DWORD,
        lpSecurityAttributes: *const SecurityAttributes,
    ) -> HANDLE;
    fn CreateFileW(
        lpFileName: *const WCHAR,
        dwDesiredAccess: DWORD,
        dwShareMode: DWORD,
        lpSecurityAttributes: *const SecurityAttributes,
        dwCreationDisposition: DWORD,
        dwFlagsAndAttributes: DWORD,
        hTemplateFile: HANDLE,
    ) -> HANDLE;
    fn CreateEventW(
        lpEventAttributes: *const SecurityAttributes,
        bManualReset: BOOL,
        bInitialState: BOOL,
        lpName: *const WCHAR,
    ) -> HANDLE;
    fn SetEvent(hEvent: HANDLE) -> BOOL;
    fn ResetEvent(hEvent: HANDLE) -> BOOL;

    fn InitializeProcThreadAttributeList(
        lpAttributeList: *mut c_void,
        dwAttributeCount: DWORD,
        dwFlags: DWORD,
        lpSize: *mut usize,
    ) -> BOOL;
    fn UpdateProcThreadAttribute(
        lpAttributeList: *mut c_void,
        dwFlags: DWORD,
        Attribute: usize,
        lpValue: *mut c_void,
        cbSize: usize,
        lpPreviousValue: *mut c_void,
        lpReturnSize: *mut usize,
    ) -> BOOL;
    fn DeleteProcThreadAttributeList(lpAttributeList: *mut c_void);

    fn CreateProcessW(
        lpApplicationName: *const WCHAR,
        lpCommandLine: *mut WCHAR,
        lpProcessAttributes: *const SecurityAttributes,
        lpThreadAttributes: *const SecurityAttributes,
        bInheritHandles: BOOL,
        dwCreationFlags: DWORD,
        lpEnvironment: *const c_void,
        lpCurrentDirectory: *const WCHAR,
        lpStartupInfo: *mut StartupInfoExW,
        lpProcessInformation: *mut ProcessInformation,
    ) -> BOOL;

    fn ReadFile(
        hFile: HANDLE,
        lpBuffer: *mut u8,
        nNumberOfBytesToRead: DWORD,
        lpNumberOfBytesRead: *mut DWORD,
        lpOverlapped: *mut Overlapped,
    ) -> BOOL;
    fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: DWORD,
        lpNumberOfBytesWritten: *mut DWORD,
        lpOverlapped: *mut Overlapped,
    ) -> BOOL;
    fn GetOverlappedResult(
        hFile: HANDLE,
        lpOverlapped: *mut Overlapped,
        lpNumberOfBytesTransferred: *mut DWORD,
        bWait: BOOL,
    ) -> BOOL;
    fn CancelIoEx(hFile: HANDLE, lpOverlapped: *mut Overlapped) -> BOOL;

    fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: DWORD) -> DWORD;
    fn WaitForMultipleObjects(
        nCount: DWORD,
        lpHandles: *const HANDLE,
        bWaitAll: BOOL,
        dwMilliseconds: DWORD,
    ) -> DWORD;
    fn GetExitCodeProcess(hProcess: HANDLE, lpExitCode: *mut DWORD) -> BOOL;
    fn TerminateProcess(hProcess: HANDLE, uExitCode: u32) -> BOOL;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
    fn GetCurrentProcessId() -> DWORD;
    fn GetLastError() -> DWORD;
    fn CreateToolhelp32Snapshot(dwFlags: DWORD, th32ProcessID: DWORD) -> HANDLE;
    fn Process32FirstW(hSnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> BOOL;
    fn Process32NextW(hSnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> BOOL;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(
        hAlgorithm: *mut c_void,
        pbBuffer: *mut u8,
        cbBuffer: DWORD,
        dwFlags: DWORD,
    ) -> NTSTATUS;
}

fn random_hex_128bit() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as DWORD,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "BCryptGenRandom failed with NTSTATUS 0x{:08x}",
            status as u32
        )));
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

struct OwnedSecurityDescriptor {
    sd: windows::Win32::Security::PSECURITY_DESCRIPTOR,
}

impl OwnedSecurityDescriptor {
    fn current_user_only() -> io::Result<Self> {
        use windows::Win32::Foundation::{
            CloseHandle as WinCloseHandle, HANDLE as WinHandle, HLOCAL, LocalFree,
        };
        use windows::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows::Win32::Security::{
            GetTokenInformation, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenUser,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        use windows::core::{PCWSTR, PWSTR};

        unsafe {
            let mut token = WinHandle::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .map_err(|e| io::Error::other(format!("OpenProcessToken failed: {e}")))?;

            struct TokenGuard(WinHandle);
            impl Drop for TokenGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = WinCloseHandle(self.0);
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

            let sid_res = sid_pwstr.to_string();
            let _ = LocalFree(Some(HLOCAL(sid_pwstr.0.cast::<c_void>())));
            let sid_str =
                sid_res.map_err(|e| io::Error::other(format!("SID UTF-16 decode failed: {e}")))?;

            // Protected DACL granting Generic All ONLY to the current user SID.
            let sddl = format!("D:P(A;;GA;;;{sid_str})");
            let sddl_wide = encode_wide_nul(&sddl);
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

    fn security_attributes(&self) -> SecurityAttributes {
        SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as DWORD,
            lp_security_descriptor: self.sd.0,
            b_inherit_handle: 0, // FALSE
        }
    }
}

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.sd.0)));
            }
            self.sd.0 = std::ptr::null_mut();
        }
    }
}

#[derive(Clone, Copy)]
struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

#[derive(Clone, Copy)]
struct SendHpcon(HPCON);
impl SendHpcon {
    fn raw(self) -> HPCON {
        self.0
    }
}
unsafe impl Send for SendHpcon {}
unsafe impl Sync for SendHpcon {}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }

    fn into_raw(self) -> HANDLE {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct AttrListGuard {
    backing: Vec<usize>,
    initialized: bool,
}

impl AttrListGuard {
    fn new_pseudoconsole(hpc: HPCON) -> io::Result<Self> {
        let mut size: usize = 0;
        unsafe {
            let _ = InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }

        let words = size.div_ceil(std::mem::size_of::<usize>());
        let mut guard = Self {
            backing: vec![0usize; words],
            initialized: false,
        };

        let ptr = guard.backing.as_mut_ptr().cast::<c_void>();
        let ok = unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        guard.initialized = true;

        let update_ok = unsafe {
            UpdateProcThreadAttribute(
                guard.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                hpc,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if update_ok == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(guard)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.backing.as_mut_ptr().cast::<c_void>()
    }
}

impl Drop for AttrListGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                DeleteProcThreadAttributeList(self.as_ptr());
            }
        }
    }
}

struct WinShared {
    hpc: Mutex<Option<SendHpcon>>,
    child_exited: AtomicBool,
    teardown_abort: AtomicBool,
    exit_status: Mutex<Option<PtyExitStatus>>,
    exit_cv: Condvar,
}

pub(crate) struct WindowsPty {
    api: ConPtyApi,
    pipe_in_write: SendHandle,
    pipe_out_read: SendHandle,
    read_event: SendHandle,
    exit_event: SendHandle,
    process_handle: SendHandle,
    thread_handle: SendHandle,
    child_pid: u32,
    shell_exe: String,
    shared: Arc<WinShared>,
    write_lock: Mutex<()>,
    kill_lock: Mutex<()>,
    read_thread: Mutex<Option<JoinHandle<()>>>,
    wait_thread: Mutex<Option<JoinHandle<()>>>,
}

impl WindowsPty {
    pub(crate) fn spawn<F>(opts: PtySpawnOpts, on_output: F) -> io::Result<Self>
    where
        F: FnMut(PtyOutputMsg) + Send + 'static,
    {
        let api = get_conpty_api()?;

        // 1. Input pipe (anonymous, sync write from host -> ConPTY read).
        let mut pipe_in_read_raw: HANDLE = std::ptr::null_mut();
        let mut pipe_in_write_raw: HANDLE = std::ptr::null_mut();
        if unsafe { CreatePipe(&mut pipe_in_read_raw, &mut pipe_in_write_raw, std::ptr::null(), 0) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let pipe_in_read = OwnedHandle(pipe_in_read_raw);
        let pipe_in_write = OwnedHandle(pipe_in_write_raw);

        // 2. Output pipe (named, overlapped read on host side; sync write on ConPTY side).
        //    Mix 128-bit CSPRNG entropy into the pipe name, require first pipe instance,
        //    reject remote clients, and attach a current-user-only DACL to prevent squatting.
        let pid = unsafe { GetCurrentProcessId() };
        let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let rand_hex = random_hex_128bit()?;
        let pipe_name = encode_wide_nul(&format!("\\\\.\\pipe\\dorat_pty_{pid}_{seq}_{rand_hex}"));
        let sd = OwnedSecurityDescriptor::current_user_only()?;
        let sa = sd.security_attributes();

        let pipe_out_read_raw = unsafe {
            CreateNamedPipeW(
                pipe_name.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                READ_BUF_SIZE as DWORD,
                READ_BUF_SIZE as DWORD,
                0,
                &sa,
            )
        };
        if pipe_out_read_raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let pipe_out_read = OwnedHandle(pipe_out_read_raw);

        let pipe_out_write_raw = unsafe {
            CreateFileW(
                pipe_name.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if pipe_out_write_raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let pipe_out_write = OwnedHandle(pipe_out_write_raw);

        let read_event_raw =
            unsafe { CreateEventW(std::ptr::null(), 1 /* TRUE */, 0 /* FALSE */, std::ptr::null()) };
        if read_event_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let read_event = OwnedHandle(read_event_raw);

        let exit_event_raw =
            unsafe { CreateEventW(std::ptr::null(), 1 /* TRUE */, 0 /* FALSE */, std::ptr::null()) };
        if exit_event_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let exit_event = OwnedHandle(exit_event_raw);

        // 3. Create PseudoConsole (try flag 0x8 first, fallback to 0).
        let size = make_coord(opts.size);
        let mut hpc: HPCON = std::ptr::null_mut();
        let mut hr = unsafe {
            (api.create)(
                size,
                pipe_in_read.raw(),
                pipe_out_write.raw(),
                PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES,
                &mut hpc,
            )
        };
        if hr < 0 {
            tracing::debug!(
                hr = format_args!("0x{:08x}", hr as u32),
                "ConPTY create with flag 0x8 failed; retrying with flag 0"
            );
            hr = unsafe { (api.create)(size, pipe_in_read.raw(), pipe_out_write.raw(), 0, &mut hpc) };
        }

        // ConPTY duplicated the child-facing pipe ends; close our copies immediately.
        drop(pipe_in_read);
        drop(pipe_out_write);

        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }

        let shared = Arc::new(WinShared {
            hpc: Mutex::new(Some(SendHpcon(hpc))),
            child_exited: AtomicBool::new(false),
            teardown_abort: AtomicBool::new(false),
            exit_status: Mutex::new(None),
            exit_cv: Condvar::new(),
        });

        // Mark pseudo window visible before CreateProcessW when bundled ShowHide is available.
        if let Some(show_hide) = api.show_hide {
            let _ = unsafe { show_hide(hpc, 1 /* TRUE */) };
        }

        // 4. Prepare STARTUPINFOEXW with STARTF_USESTDHANDLES (NULL stdio) + PSEUDOCONSOLE attribute.
        let mut attr_list = match AttrListGuard::new_pseudoconsole(hpc) {
            Ok(g) => g,
            Err(err) => {
                drop(pipe_out_read);
                close_hpc_once(&shared, api);
                return Err(err);
            }
        };

        let mut startup_info: StartupInfoExW = unsafe { std::mem::zeroed() };
        startup_info.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as DWORD;
        startup_info.startup_info.dw_flags = STARTF_USESTDHANDLES;
        startup_info.lp_attribute_list = attr_list.as_ptr();

        // 5. Build command line, Unicode environment block, and starting directory.
        let (cmd_line, resolved_exe) =
            crate::shell_hook::build_windows_command_line_with_exe(&opts);
        let mut cmd_buf = encode_wide_nul(&cmd_line);
        let env_block = build_windows_env_block(&opts, &resolved_exe);
        let cwd_wide = opts.cwd.as_deref().map(path_to_wide_nul);
        let home_wide = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|v| os_str_to_wide_nul(&v));
        let retry_cmd_buf = if cwd_wide.is_some() && home_wide.is_some() {
            Some(cmd_buf.clone())
        } else {
            None
        };

        // 6. Start the output pipe reader thread BEFORE CreateProcessW so initial ConPTY queries
        //    (e.g. OpenConsole DA1) are delivered immediately without stalling startup.
        let pipe_out_send = SendHandle(pipe_out_read.raw());
        let read_event_send = SendHandle(read_event.raw());
        let exit_event_read = SendHandle(exit_event.raw());
        let use_post_exit_drain = !api.is_fallback;
        let shared_read = Arc::clone(&shared);
        let read_thread = match thread::Builder::new()
            .name("dorat-pty-read".to_string())
            .spawn(move || {
                read_loop(
                    pipe_out_send,
                    read_event_send,
                    exit_event_read,
                    use_post_exit_drain,
                    shared_read,
                    on_output,
                );
            }) {
            Ok(t) => t,
            Err(err) => {
                drop(pipe_out_read);
                close_hpc_once(&shared, api);
                return Err(err);
            }
        };

        // 7. Spawn child process via CreateProcessW.
        let mut proc_info: ProcessInformation = unsafe { std::mem::zeroed() };
        let start_dir_ptr = cwd_wide
            .as_ref()
            .or(home_wide.as_ref())
            .map_or(std::ptr::null(), |v| v.as_ptr());

        let mut spawned = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd_buf.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0, // bInheritHandles = FALSE
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                env_block.as_ptr().cast(),
                start_dir_ptr,
                &mut startup_info,
                &mut proc_info,
            ) != 0
        };

        if !spawned
            && let (Some(mut retry_cmd), Some(home)) = (retry_cmd_buf, home_wide.as_ref())
        {
            spawned = unsafe {
                CreateProcessW(
                    std::ptr::null(),
                    retry_cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    env_block.as_ptr().cast(),
                    home.as_ptr(),
                    &mut startup_info,
                    &mut proc_info,
                ) != 0
            };
        }

        // Attribute list is no longer needed once CreateProcessW returns.
        drop(attr_list);

        if !spawned {
            let err = io::Error::last_os_error();
            shared.teardown_abort.store(true, Ordering::Release);
            shared.exit_cv.notify_all();
            unsafe {
                let _ = SetEvent(exit_event.raw());
                let _ = CancelIoEx(pipe_out_read.raw(), std::ptr::null_mut());
            }
            let _ = read_thread.join();
            // Close our output pipe read end before ClosePseudoConsole so Win10 fallback cannot block.
            drop(pipe_out_read);
            close_hpc_once(&shared, api);
            return Err(err);
        }

        let process_handle = OwnedHandle(proc_info.h_process);
        let thread_handle = OwnedHandle(proc_info.h_thread);
        let child_pid = proc_info.dw_process_id;

        // 8. Bundled ConPTY: IMMEDIATELY call ConptyReleasePseudoConsole(hpc) after CreateProcessW
        //    succeeds so the host releases its `\Reference` handle and the output pipe hits EOF
        //    when the last console client exits cleanly.
        if let Some(release_fn) = api.release {
            let guard = shared.hpc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(SendHpcon(h)) = *guard {
                let release_hr = unsafe { release_fn(h) };
                if release_hr < 0 {
                    tracing::warn!(
                        hr = format_args!("0x{:08x}", release_hr as u32),
                        "ConptyReleasePseudoConsole failed"
                    );
                }
            }
        }

        // 9. Start wait thread (WaitForSingleObject + GetExitCodeProcess; on kernel32 fallback,
        //    closes the PseudoConsole while read_thread drains the output pipe to EOF).
        let proc_send = SendHandle(process_handle.raw());
        let exit_event_wait = SendHandle(exit_event.raw());
        let shared_wait = Arc::clone(&shared);
        let wait_thread = match thread::Builder::new()
            .name("dorat-pty-wait".to_string())
            .spawn(move || {
                wait_loop(proc_send, exit_event_wait, shared_wait, api);
            }) {
            Ok(t) => t,
            Err(err) => {
                shared.teardown_abort.store(true, Ordering::Release);
                shared.exit_cv.notify_all();
                unsafe {
                    let _ = SetEvent(exit_event.raw());
                    let _ = TerminateProcess(process_handle.raw(), 1);
                    let _ = CancelIoEx(pipe_out_read.raw(), std::ptr::null_mut());
                }
                let _ = read_thread.join();
                drop(pipe_out_read);
                close_hpc_once(&shared, api);
                return Err(err);
            }
        };

        Ok(Self {
            api,
            pipe_in_write: SendHandle(pipe_in_write.into_raw()),
            pipe_out_read: SendHandle(pipe_out_read.into_raw()),
            read_event: SendHandle(read_event.into_raw()),
            exit_event: SendHandle(exit_event.into_raw()),
            process_handle: SendHandle(process_handle.into_raw()),
            thread_handle: SendHandle(thread_handle.into_raw()),
            child_pid,
            shell_exe: resolved_exe,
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
        if self.shared.teardown_abort.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pty handle is shutting down",
            ));
        }
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut offset = 0usize;
        while offset < data.len() {
            if self.shared.teardown_abort.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pty handle is shutting down",
                ));
            }
            let chunk_len = (data.len() - offset).min(DWORD::MAX as usize) as DWORD;
            let mut written: DWORD = 0;
            let ok = unsafe {
                WriteFile(
                    self.pipe_in_write.0,
                    data[offset..].as_ptr(),
                    chunk_len,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                if self.shared.teardown_abort.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "pty handle is shutting down",
                    ));
                }
                return Err(io::Error::last_os_error());
            }
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "ConPTY input pipe WriteFile wrote 0 bytes",
                ));
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub(crate) fn resize(&self, size: PtySize) -> io::Result<()> {
        let coord = make_coord(size);
        let guard = self.shared.hpc.lock().unwrap_or_else(|e| e.into_inner());
        let Some(SendHpcon(hpc)) = *guard else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pseudoconsole already closed",
            ));
        };
        let hr = unsafe { (self.api.resize)(hpc, coord) };
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        Ok(())
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        let _guard = self.kill_lock.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(hpc) = take_hpc(&self.shared) {
            let close_fn = self.api.close;
            if self.api.is_fallback {
                // On Win10 1809 kernel32 fallback, ClosePseudoConsole may block until output pipe
                // drains and clients disconnect; run it asynchronously so we always reach the
                // 1000ms TerminateProcess escalation timeout.
                let _ = thread::Builder::new()
                    .name("dorat-conpty-close".to_string())
                    .spawn(move || unsafe {
                        close_fn(hpc.raw());
                    });
            } else {
                unsafe {
                    close_fn(hpc.raw());
                }
            }
        }

        let wait_rc = unsafe { WaitForSingleObject(self.process_handle.0, CHILD_EXIT_GRACE_MS) };
        if wait_rc != WAIT_OBJECT_0 {
            tracing::debug!(
                pid = self.child_pid,
                grace_ms = CHILD_EXIT_GRACE_MS,
                "Windows child still attached after ClosePseudoConsole; calling TerminateProcess"
            );
            unsafe {
                let _ = TerminateProcess(self.process_handle.0, 1);
                let _ = WaitForSingleObject(self.process_handle.0, CHILD_TERMINATE_WAIT_MS);
            }
        }

        // Set teardown_abort BEFORE CancelIoEx so aborted reads never emit Exited ahead of
        // in-flight bytes, and unblock any writer thread stuck in WriteFile.
        self.shutdown();
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        self.shared.teardown_abort.store(true, Ordering::Release);
        self.shared.exit_cv.notify_all();
        unsafe {
            let _ = SetEvent(self.exit_event.0);
            let _ = CancelIoEx(self.pipe_in_write.0, std::ptr::null_mut());
            let _ = CancelIoEx(self.pipe_out_read.0, std::ptr::null_mut());
        }
    }

    pub(crate) fn is_conpty_fallback(&self) -> bool {
        self.api.is_fallback
    }

    pub(crate) fn child_pid(&self) -> u32 {
        self.child_pid
    }

    pub(crate) fn shell_exe(&self) -> Option<&str> {
        Some(self.shell_exe.as_str())
    }

    pub(crate) fn foreground_cwd(&self) -> Option<PathBuf> {
        None
    }

    pub(crate) fn foreground_process(
        &self,
        recognizes: &dyn Fn(&str) -> bool,
    ) -> Option<ForegroundProcessInfo> {
        if self.child_pid == 0 || self.shared.child_exited.load(Ordering::Acquire) {
            return None;
        }

        let snapshot_raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot_raw.is_null() || snapshot_raw == INVALID_HANDLE_VALUE {
            return None;
        }
        let snapshot = OwnedHandle(snapshot_raw);

        let mut pe: ProcessEntry32W = unsafe { std::mem::zeroed() };
        pe.dw_size = std::mem::size_of::<ProcessEntry32W>() as DWORD;
        if unsafe { Process32FirstW(snapshot.raw(), &mut pe) } == 0 {
            return None;
        }

        let mut owned_entries: Vec<(u32, u32, String)> = Vec::new();
        loop {
            let nul_pos = pe
                .sz_exe_file
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(pe.sz_exe_file.len());
            let exe_name = String::from_utf16_lossy(&pe.sz_exe_file[..nul_pos]);
            owned_entries.push((pe.th32_process_id, pe.th32_parent_process_id, exe_name));
            if owned_entries.len() >= MAX_SNAPSHOT_PROCESSES {
                break;
            }
            if unsafe { Process32NextW(snapshot.raw(), &mut pe) } == 0 {
                break;
            }
        }

        let borrowed: Vec<(u32, u32, &str)> = owned_entries
            .iter()
            .map(|(pid, ppid, name)| (*pid, *ppid, name.as_str()))
            .collect();
        Some(crate::select_windows_descendant(
            self.child_pid,
            &borrowed,
            recognizes,
        ))
    }
}

impl Drop for WindowsPty {
    fn drop(&mut self) {
        if !self.shared.child_exited.load(Ordering::Acquire) {
            let _ = self.kill();
        }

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

        // Close our pipe ends before closing HPCON / joining wait_thread so Win10 kernel32
        // ClosePseudoConsole can never block waiting for a reader to drain the output pipe.
        unsafe {
            let _ = CloseHandle(self.pipe_in_write.0);
            let _ = CloseHandle(self.pipe_out_read.0);
            let _ = CloseHandle(self.read_event.0);
        }

        close_hpc_once(&self.shared, self.api);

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
            let _ = CloseHandle(self.exit_event.0);
            let _ = CloseHandle(self.process_handle.0);
            let _ = CloseHandle(self.thread_handle.0);
        }
    }
}

fn take_hpc(shared: &WinShared) -> Option<SendHpcon> {
    shared.hpc.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn close_hpc_once(shared: &WinShared, api: ConPtyApi) {
    if let Some(SendHpcon(hpc)) = take_hpc(shared) {
        unsafe {
            (api.close)(hpc);
        }
    }
}

fn wait_loop(
    process_handle: SendHandle,
    exit_event: SendHandle,
    shared: Arc<WinShared>,
    api: ConPtyApi,
) {
    unsafe {
        let _ = WaitForSingleObject(process_handle.0, INFINITE);
    }

    let mut exit_code: DWORD = 0;
    let status = if unsafe { GetExitCodeProcess(process_handle.0, &mut exit_code) } != 0 {
        PtyExitStatus {
            code: exit_code as i32,
            signal: None,
        }
    } else {
        PtyExitStatus {
            code: -1,
            signal: None,
        }
    };

    {
        let mut slot = shared.exit_status.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(status);
        shared.child_exited.store(true, Ordering::Release);
        shared.exit_cv.notify_all();
    }

    unsafe {
        let _ = SetEvent(exit_event.0);
    }

    // In kernel32.dll fallback mode there is no ConptyReleasePseudoConsole, so conhost keeps
    // the output pipe open until ClosePseudoConsole is called. Calling it here on wait_thread
    // while read_thread actively drains the output pipe flushes remaining bytes and causes EOF.
    if api.is_fallback {
        close_hpc_once(&shared, api);
    }
}

fn read_loop<F>(
    pipe: SendHandle,
    read_event: SendHandle,
    exit_event: SendHandle,
    use_post_exit_drain: bool,
    shared: Arc<WinShared>,
    mut on_output: F,
) where
    F: FnMut(PtyOutputMsg) + Send + 'static,
{
    let mut buf = vec![0u8; READ_BUF_SIZE];
    let mut exit_observed = false;
    let mut idle_deadline: Option<Instant> = None;
    let mut hard_deadline: Option<Instant> = None;

    'outer: loop {
        if shared.teardown_abort.load(Ordering::Acquire) {
            return;
        }

        if use_post_exit_drain {
            if !exit_observed && shared.child_exited.load(Ordering::Acquire) {
                let now = Instant::now();
                exit_observed = true;
                idle_deadline = Some(now + DRAIN_IDLE_TIMEOUT);
                hard_deadline = Some(now + DRAIN_MAX_TOTAL);
            }
            if exit_observed {
                let now = Instant::now();
                let idle = idle_deadline.unwrap_or(now);
                let hard = hard_deadline.unwrap_or(now);
                if now >= idle.min(hard) {
                    break;
                }
            }
        }

        unsafe {
            let _ = ResetEvent(read_event.0);
        }
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: read_event.0,
        };
        let mut bytes_read: DWORD = 0;
        let ok = unsafe {
            ReadFile(
                pipe.0,
                buf.as_mut_ptr(),
                buf.len() as DWORD,
                &mut bytes_read,
                &mut overlapped,
            )
        };
        let mut drain_expired = false;
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_OPERATION_ABORTED || err != ERROR_IO_PENDING {
                break;
            }
            if !use_post_exit_drain {
                let wait_ok = unsafe {
                    GetOverlappedResult(pipe.0, &mut overlapped, &mut bytes_read, 1 /* TRUE */)
                };
                if wait_ok == 0 {
                    break;
                }
            } else {
                let wait_ok = loop {
                    if shared.teardown_abort.load(Ordering::Acquire) {
                        unsafe {
                            let _ = CancelIoEx(pipe.0, &mut overlapped);
                            let _ = GetOverlappedResult(
                                pipe.0,
                                &mut overlapped,
                                &mut bytes_read,
                                1,
                            );
                        }
                        return;
                    }
                    if !exit_observed {
                        let handles = [read_event.0, exit_event.0];
                        let rc = unsafe {
                            WaitForMultipleObjects(2, handles.as_ptr(), 0 /* FALSE */, INFINITE)
                        };
                        if rc == WAIT_OBJECT_0 {
                            break unsafe {
                                GetOverlappedResult(pipe.0, &mut overlapped, &mut bytes_read, 1)
                            };
                        } else if rc == WAIT_OBJECT_0 + 1 {
                            if shared.teardown_abort.load(Ordering::Acquire) {
                                unsafe {
                                    let _ = CancelIoEx(pipe.0, &mut overlapped);
                                    let _ = GetOverlappedResult(
                                        pipe.0,
                                        &mut overlapped,
                                        &mut bytes_read,
                                        1,
                                    );
                                }
                                return;
                            }
                            let now = Instant::now();
                            exit_observed = true;
                            idle_deadline = Some(now + DRAIN_IDLE_TIMEOUT);
                            hard_deadline = Some(now + DRAIN_MAX_TOTAL);
                            continue;
                        } else {
                            unsafe {
                                let _ = CancelIoEx(pipe.0, &mut overlapped);
                                let _ = GetOverlappedResult(
                                    pipe.0,
                                    &mut overlapped,
                                    &mut bytes_read,
                                    1,
                                );
                            }
                            break 'outer;
                        }
                    } else {
                        let now = Instant::now();
                        let idle = idle_deadline.unwrap_or(now);
                        let hard = hard_deadline.unwrap_or(now);
                        let deadline = idle.min(hard);
                        if now >= deadline {
                            drain_expired = true;
                            unsafe {
                                let _ = CancelIoEx(pipe.0, &mut overlapped);
                            }
                            break unsafe {
                                GetOverlappedResult(pipe.0, &mut overlapped, &mut bytes_read, 1)
                            };
                        }
                        let remaining_ms = deadline
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, (INFINITE - 1) as u128)
                            as DWORD;
                        let rc = unsafe { WaitForSingleObject(read_event.0, remaining_ms) };
                        if rc == WAIT_OBJECT_0 {
                            break unsafe {
                                GetOverlappedResult(pipe.0, &mut overlapped, &mut bytes_read, 1)
                            };
                        } else if rc == WAIT_TIMEOUT {
                            continue;
                        } else {
                            unsafe {
                                let _ = CancelIoEx(pipe.0, &mut overlapped);
                                let _ = GetOverlappedResult(
                                    pipe.0,
                                    &mut overlapped,
                                    &mut bytes_read,
                                    1,
                                );
                            }
                            break 'outer;
                        }
                    }
                };
                if wait_ok == 0 {
                    break;
                }
            }
        }
        if bytes_read == 0 || shared.teardown_abort.load(Ordering::Acquire) {
            break;
        }
        on_output(PtyOutputMsg::Data(buf[..bytes_read as usize].to_vec()));
        if drain_expired {
            break;
        }
        if exit_observed {
            idle_deadline = Some(Instant::now() + DRAIN_IDLE_TIMEOUT);
        }
    }

    if shared.teardown_abort.load(Ordering::Acquire) {
        return;
    }

    let status = {
        let mut guard = shared.exit_status.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() && !shared.teardown_abort.load(Ordering::Acquire) {
            guard = shared
                .exit_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
        guard.clone()
    };

    if let Some(status) = status
        && !shared.teardown_abort.load(Ordering::Acquire)
    {
        on_output(PtyOutputMsg::Exited(status));
    }
}

fn get_conpty_api() -> io::Result<ConPtyApi> {
    CONPTY_API
        .get_or_init(load_conpty_api)
        .clone()
        .map_err(|msg| io::Error::new(io::ErrorKind::Unsupported, msg))
}

fn load_conpty_api() -> Result<ConPtyApi, String> {
    if let Some(bundled) = try_load_bundled_conpty() {
        return Ok(bundled);
    }

    tracing::warn!(
        "bundled _internal\\conpty.dll + _internal\\OpenConsole.exe unavailable; falling back to system kernel32.dll ConPTY"
    );
    load_kernel32_conpty()
}

fn try_load_bundled_conpty() -> Option<ConPtyApi> {
    let exe_dir = get_exe_dir_wide()?;

    let mut dll_path = exe_dir.clone();
    dll_path.extend("_internal\\conpty.dll".encode_utf16());
    dll_path.push(0);

    let mut oc_path = exe_dir;
    oc_path.extend("_internal\\OpenConsole.exe".encode_utf16());
    oc_path.push(0);

    if !regular_file_exists_wide(&dll_path) || !regular_file_exists_wide(&oc_path) {
        return None;
    }

    let module = unsafe { LoadLibraryW(dll_path.as_ptr()) };
    if module.is_null() {
        tracing::warn!(
            os_err = unsafe { GetLastError() },
            "LoadLibraryW failed for bundled _internal\\conpty.dll"
        );
        return None;
    }

    let create: Option<ConptyCreateFn> =
        unsafe { load_proc(module, b"ConptyCreatePseudoConsole\0") };
    let resize: Option<ConptyResizeFn> =
        unsafe { load_proc(module, b"ConptyResizePseudoConsole\0") };
    let close: Option<ConptyCloseFn> =
        unsafe { load_proc(module, b"ConptyClosePseudoConsole\0") };
    let release: Option<ConptyReleaseFn> =
        unsafe { load_proc(module, b"ConptyReleasePseudoConsole\0") };
    let show_hide: Option<ConptyShowHideFn> =
        unsafe { load_proc(module, b"ConptyShowHidePseudoConsole\0") };

    let (Some(create), Some(resize), Some(close), Some(release)) =
        (create, resize, close, release)
    else {
        tracing::warn!("bundled _internal\\conpty.dll missing required ConPTY exports");
        unsafe {
            let _ = FreeLibrary(module);
        }
        return None;
    };

    Some(ConPtyApi {
        create,
        resize,
        close,
        release: Some(release),
        show_hide,
        is_fallback: false,
    })
}

fn load_kernel32_conpty() -> Result<ConPtyApi, String> {
    let name = encode_wide_nul("kernel32.dll");
    let mut module = unsafe { GetModuleHandleW(name.as_ptr()) };
    if module.is_null() {
        module = unsafe { LoadLibraryW(name.as_ptr()) };
    }
    if module.is_null() {
        return Err("failed to resolve kernel32.dll module handle".to_string());
    }

    let create: Option<ConptyCreateFn> = unsafe { load_proc(module, b"CreatePseudoConsole\0") };
    let resize: Option<ConptyResizeFn> = unsafe { load_proc(module, b"ResizePseudoConsole\0") };
    let close: Option<ConptyCloseFn> = unsafe { load_proc(module, b"ClosePseudoConsole\0") };

    let (Some(create), Some(resize), Some(close)) = (create, resize, close) else {
        return Err(
            "system kernel32.dll does not export ConPTY APIs (requires Windows 10 1809+)"
                .to_string(),
        );
    };

    Ok(ConPtyApi {
        create,
        resize,
        close,
        release: None,
        show_hide: None,
        is_fallback: true,
    })
}

unsafe fn load_proc<T: Copy>(module: HMODULE, name_z: &'static [u8]) -> Option<T> {
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*const c_void>());
    let ptr = unsafe { GetProcAddress(module, name_z.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        // Safety: T is a Win32 `unsafe extern "system" fn(...)` matching the exported symbol.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

fn get_exe_dir_wide() -> Option<Vec<WCHAR>> {
    let mut capacity = 512usize;
    while capacity <= 32_768 {
        let mut buf = vec![0u16; capacity];
        let n = unsafe {
            GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as DWORD)
        } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            let mut dir_end = n;
            while dir_end > 0 {
                let ch = buf[dir_end - 1];
                if ch == b'\\' as u16 || ch == b'/' as u16 {
                    break;
                }
                dir_end -= 1;
            }
            buf.truncate(dir_end);
            return Some(buf);
        }
        capacity *= 2;
    }
    None
}

fn regular_file_exists_wide(path_z: &[WCHAR]) -> bool {
    let attr = unsafe { GetFileAttributesW(path_z.as_ptr()) };
    attr != INVALID_FILE_ATTRIBUTES && (attr & FILE_ATTRIBUTE_DIRECTORY) == 0
}

fn make_coord(size: PtySize) -> Coord {
    Coord {
        x: size.cols.clamp(1, i16::MAX as u16) as i16,
        y: size.rows.clamp(1, i16::MAX as u16) as i16,
    }
}

fn encode_wide_nul(s: &str) -> Vec<WCHAR> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn os_str_to_wide_nul(s: &OsStr) -> Vec<WCHAR> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn path_to_wide_nul(path: &Path) -> Vec<WCHAR> {
    os_str_to_wide_nul(path.as_os_str())
}

#[cfg(test)]
fn build_command_line(opts: &PtySpawnOpts) -> Vec<WCHAR> {
    encode_wide_nul(&crate::shell_hook::build_windows_command_line(opts))
}

fn build_windows_env_block(opts: &PtySpawnOpts, resolved_exe: &str) -> Vec<WCHAR> {
    // Keyed by uppercase UTF-16 name to enforce Windows case-insensitive uniqueness and sorting.
    let mut map: BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)> = BTreeMap::new();

    for (k, v) in std::env::vars_os() {
        let k_wide: Vec<u16> = k.encode_wide().collect();
        let v_wide: Vec<u16> = v.encode_wide().collect();
        let sort_key = uppercase_wide(&k_wide);
        map.insert(sort_key, (k_wide, v_wide));
    }

    for (k, v) in [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "dorat"),
    ] {
        insert_env_utf8(&mut map, k, v);
    }

    for (k, v) in &opts.env {
        insert_env_utf8(&mut map, k, v);
    }

    if let Some(tab_id) = opts.tab_id.as_deref().filter(|s| !s.is_empty()) {
        insert_env_utf8(&mut map, "DORAT_TAB_ID", tab_id);
    }

    if let Some(history_file) = opts.history_file.as_deref()
        && opts.history_max_entries > 0
        && !history_file.as_os_str().is_empty()
    {
        let max_str = opts.history_max_entries.to_string();
        match crate::shell_hook::detect_shell_kind(resolved_exe) {
            crate::shell_hook::ShellKind::Bash => {
                insert_env_os(&mut map, "HISTFILE", history_file.as_os_str());
                insert_env_utf8(&mut map, "HISTSIZE", &max_str);
                insert_env_utf8(&mut map, "HISTFILESIZE", &max_str);
                let pc_key = uppercase_wide(&"PROMPT_COMMAND".encode_utf16().collect::<Vec<u16>>());
                let existing = map
                    .get(&pc_key)
                    .map(|(_, v)| String::from_utf16_lossy(v));
                let merged = crate::shell_hook::merge_bash_prompt_command(existing.as_deref());
                insert_env_utf8(&mut map, "PROMPT_COMMAND", &merged);
            }
            crate::shell_hook::ShellKind::Zsh => {
                insert_env_os(&mut map, "HISTFILE", history_file.as_os_str());
                insert_env_utf8(&mut map, "SAVEHIST", &max_str);
                insert_env_utf8(&mut map, "HISTSIZE", &max_str);
            }
            crate::shell_hook::ShellKind::PowerShell | crate::shell_hook::ShellKind::Other => {}
        }
    }

    let mut block = Vec::new();
    for (_, (k, v)) in map {
        if k.is_empty() || k.contains(&0) || v.contains(&0) {
            continue;
        }
        block.extend_from_slice(&k);
        block.push(b'=' as u16);
        block.extend_from_slice(&v);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn insert_env_utf8(map: &mut BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)>, key: &str, val: &str) {
    let k_wide: Vec<u16> = key.encode_utf16().collect();
    let v_wide: Vec<u16> = val.encode_utf16().collect();
    let sort_key = uppercase_wide(&k_wide);
    map.insert(sort_key, (k_wide, v_wide));
}

fn insert_env_os(map: &mut BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)>, key: &str, val: &OsStr) {
    let k_wide: Vec<u16> = key.encode_utf16().collect();
    let v_wide: Vec<u16> = val.encode_wide().collect();
    let sort_key = uppercase_wide(&k_wide);
    map.insert(sort_key, (k_wide, v_wide));
}

fn uppercase_wide(input: &[u16]) -> Vec<u16> {
    String::from_utf16_lossy(input)
        .to_uppercase()
        .encode_utf16()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_wide_nul(buf: &[WCHAR]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn decode_env_block(block: &[WCHAR]) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut start = 0usize;
        while start < block.len() {
            let Some(rel_end) = block[start..].iter().position(|&c| c == 0) else {
                break;
            };
            if rel_end == 0 {
                break;
            }
            let entry = String::from_utf16_lossy(&block[start..start + rel_end]);
            if let Some((k, v)) = entry.split_once('=') {
                out.insert(k.to_ascii_uppercase(), v.to_string());
            }
            start += rel_end + 1;
        }
        out
    }

    #[test]
    fn build_command_line_quotes_unquoted_existing_file_with_spaces() {
        let dir = std::env::temp_dir().join(format!(
            "dorat pty test {}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("my shell.exe");
        std::fs::write(&exe, b"").expect("create temp file");
        let exe_str = exe.to_string_lossy().into_owned();

        // 1. Unquoted existing file path with spaces + empty args -> must be quoted.
        let opts = PtySpawnOpts {
            shell: Some(exe_str.clone()),
            ..PtySpawnOpts::default()
        };
        let cmd = decode_wide_nul(&build_command_line(&opts));
        assert_eq!(cmd, format!("\"{exe_str}\""));

        // 2. Already quoted path -> preserved as-is without double quoting.
        let opts_quoted = PtySpawnOpts {
            shell: Some(format!("\"{exe_str}\"")),
            ..PtySpawnOpts::default()
        };
        assert_eq!(
            decode_wide_nul(&build_command_line(&opts_quoted)),
            format!("\"{exe_str}\"")
        );

        // 3. Multi-token PowerShell command line -> splits exe + args before appending hook.
        let opts_pwsh = PtySpawnOpts {
            shell: Some("pwsh.exe -NoLogo".to_string()),
            ..PtySpawnOpts::default()
        };
        let cmd_pwsh = decode_wide_nul(&build_command_line(&opts_pwsh));
        assert!(
            cmd_pwsh.starts_with("pwsh.exe -NoLogo -NoExit -Command "),
            "unexpected pwsh command line: {cmd_pwsh}"
        );
        assert!(cmd_pwsh.contains("function global:prompt"));
        assert!(!cmd_pwsh.contains("Set-PSReadLineOption"));

        // 4. PowerShell with history_file + quoted path with spaces.
        let opts_pwsh_hist = PtySpawnOpts {
            shell: Some("\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -NoLogo".to_string()),
            history_file: Some(PathBuf::from(r"C:\Users\O'Brien\.dorat\history\tab-1\shell_history")),
            history_max_entries: 2000,
            ..PtySpawnOpts::default()
        };
        let cmd_pwsh_hist = decode_wide_nul(&build_command_line(&opts_pwsh_hist));
        assert!(
            cmd_pwsh_hist.starts_with(
                "\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -NoLogo -NoExit -Command "
            ),
            "unexpected quoted pwsh command line: {cmd_pwsh_hist}"
        );
        assert!(cmd_pwsh_hist.contains("Set-PSReadLineOption"));
        assert!(cmd_pwsh_hist.contains("O''Brien"));
        assert!(cmd_pwsh_hist.contains("-MaximumHistoryCount 2000"));

        // 5. Non-PowerShell multi-token command line (cmd.exe) stays untouched by PS hook.
        let opts_cmd = PtySpawnOpts {
            shell: Some("cmd.exe /K echo hi".to_string()),
            ..PtySpawnOpts::default()
        };
        assert_eq!(
            decode_wide_nul(&build_command_line(&opts_cmd)),
            "cmd.exe /K echo hi"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_windows_env_block_exports_dorat_tab_id() {
        let opts = PtySpawnOpts {
            tab_id: Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
            ..PtySpawnOpts::default()
        };
        let env = decode_env_block(&build_windows_env_block(&opts, "pwsh.exe"));
        assert_eq!(
            env.get("DORAT_TAB_ID").map(String::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }
}
