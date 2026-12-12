use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use dorat_pty::{PtyExitStatus, PtyHandle, PtyOutputMsg, PtySize, PtySpawnOpts, spawn_pty};

#[derive(Default)]
struct CollectorState {
    output: Vec<u8>,
    exited: Option<PtyExitStatus>,
    exit_count: usize,
    data_after_exit: bool,
}

#[derive(Clone, Default)]
struct Collector {
    inner: Arc<(Mutex<CollectorState>, Condvar)>,
}

impl Collector {
    fn callback(&self) -> impl FnMut(PtyOutputMsg) + Send + 'static {
        let inner = Arc::clone(&self.inner);
        move |msg| {
            let (lock, cv) = &*inner;
            let mut state = lock.lock().unwrap();
            match msg {
                PtyOutputMsg::Data(bytes) => {
                    if state.exited.is_some() {
                        state.data_after_exit = true;
                    }
                    state.output.extend_from_slice(&bytes);
                }
                PtyOutputMsg::Exited(status) => {
                    state.exit_count += 1;
                    state.exited = Some(status);
                }
            }
            cv.notify_all();
        }
    }

    #[cfg(unix)]
    fn wait_for_output(&self, needle: &str, timeout: Duration) -> bool {
        let (lock, cv) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap();
        loop {
            if String::from_utf8_lossy(&state.output).contains(needle) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = cv
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap();
            state = g;
        }
    }

    fn wait_for_exit(&self, timeout: Duration) -> Option<PtyExitStatus> {
        let (lock, cv) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap();
        loop {
            if let Some(status) = state.exited.clone() {
                return Some(status);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (g, _) = cv
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap();
            state = g;
        }
    }

    fn output_text(&self) -> String {
        let (lock, _) = &*self.inner;
        let state = lock.lock().unwrap();
        String::from_utf8_lossy(&state.output).into_owned()
    }

    fn exit_count(&self) -> usize {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap().exit_count
    }

    fn data_after_exit(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap().data_after_exit
    }
}

#[test]
fn test_pty_handle_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PtyHandle>();
}

#[cfg(unix)]
#[test]
fn test_pty_echo_resize_and_clean_exit_zero() {
    use std::path::PathBuf;

    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        args: Vec::new(),
        cwd: Some(PathBuf::from("/")),
        env: vec![("DORAT_CUSTOM_ENV".to_string(), "override_ok".to_string())],
        size: PtySize {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
        },
        ..PtySpawnOpts::default()
    };

    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    assert!(pty.child_pid() > 0);
    assert!(!pty.is_conpty_fallback());

    // Check default env injection, custom env override, and cwd=/
    pty.write_all(
        b"printf 'ENV:%s|%s|%s|%s|PWD:%s\\n' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$DORAT_CUSTOM_ENV\" \"$PWD\"\n",
    )
    .expect("write env probe failed");
    assert!(
        collector.wait_for_output(
            "ENV:xterm-256color|truecolor|dorat|override_ok|PWD:/",
            Duration::from_secs(5),
        ),
        "expected env & cwd output, got: {:?}",
        collector.output_text()
    );

    // Resize PTY and confirm via `stty size` (outputs "<rows> <cols>")
    pty.resize(PtySize {
        cols: 112,
        rows: 34,
        cell_w_px: 9,
        cell_h_px: 18,
    })
    .expect("resize failed");

    pty.write_all(b"printf 'SIZE:'; stty size\n")
        .expect("write stty failed");
    assert!(
        collector.wait_for_output("SIZE:34 112", Duration::from_secs(5)),
        "expected resized stty size 34 112, got: {:?}",
        collector.output_text()
    );

    // Emit final marker and exit 0 cleanly
    pty.write_all(b"printf 'CLEAN_EXIT_''TAIL_0\\n'; exit 0\n")
        .expect("write exit failed");

    let status = collector
        .wait_for_exit(Duration::from_secs(5))
        .expect("timed out waiting for clean exit");
    assert_eq!(
        status,
        PtyExitStatus {
            code: 0,
            signal: None,
        }
    );
    assert!(status.is_clean_zero());
    assert_eq!(collector.exit_count(), 1);
    assert!(!collector.data_after_exit());
    assert!(
        collector.output_text().contains("CLEAN_EXIT_TAIL_0"),
        "trailing output not drained before exit, got: {:?}",
        collector.output_text()
    );
}

#[cfg(unix)]
#[test]
fn test_signal_exit_drains_pty_and_reports_abnormal_status() {
    // 1. SIGKILL self immediately after writing trailing text -> drains output & reports 137 / SIGKILL.
    {
        let collector = Collector::default();
        let opts = PtySpawnOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "printf 'TRAILING_BEFORE_SIGKILL_99\\n'; kill -9 $$".to_string(),
            ],
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            ..PtySpawnOpts::default()
        };

        let _pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
        let status = collector
            .wait_for_exit(Duration::from_secs(5))
            .expect("timed out waiting for SIGKILL exit");
        assert_eq!(
            status,
            PtyExitStatus {
                code: 137,
                signal: Some("SIGKILL".to_string()),
            }
        );
        assert!(!status.is_clean_zero());
        assert_eq!(collector.exit_count(), 1);
        assert!(!collector.data_after_exit());
        assert!(
            collector
                .output_text()
                .contains("TRAILING_BEFORE_SIGKILL_99"),
            "trailing output before SIGKILL was lost: {:?}",
            collector.output_text()
        );
    }

    // 2. Background grandchild holds PTY slave fd open (no EOF on master!) while direct child dies
    // with SIGKILL -> must drain and deliver Exited within the ~200ms drain window (NOT hang 30s!).
    {
        let collector = Collector::default();
        let opts = PtySpawnOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "sleep 30 & printf 'GRANDCHILD_SLAVE_HELD_OK\\n'; kill -9 $$".to_string(),
            ],
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            ..PtySpawnOpts::default()
        };

        let start = Instant::now();
        let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
        let status = collector
            .wait_for_exit(Duration::from_secs(3))
            .expect("hung waiting for exit while background grandchild held slave fd open");
        let elapsed = start.elapsed();

        assert_eq!(
            status,
            PtyExitStatus {
                code: 137,
                signal: Some("SIGKILL".to_string()),
            }
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "expected exit within ~200ms drain grace, took {:?}",
            elapsed
        );
        assert!(
            collector.output_text().contains("GRANDCHILD_SLAVE_HELD_OK"),
            "trailing output before grandchild-held SIGKILL was lost: {:?}",
            collector.output_text()
        );
        assert_eq!(collector.exit_count(), 1);
        assert!(!collector.data_after_exit());

        // Clean up the background `sleep 30` grandchild in the child's process group.
        let pgid = -(pty.child_pid() as libc::pid_t);
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }

    // 3. Non-zero normal exit code (e.g. 42) -> drains output and reports code=42, signal=None.
    {
        let collector = Collector::default();
        let opts = PtySpawnOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "printf 'NONZERO_EXIT_42\\n'; exit 42".to_string(),
            ],
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            ..PtySpawnOpts::default()
        };

        let _pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
        let status = collector
            .wait_for_exit(Duration::from_secs(5))
            .expect("timed out waiting for exit 42");
        assert_eq!(
            status,
            PtyExitStatus {
                code: 42,
                signal: None,
            }
        );
        assert!(!status.is_clean_zero());
        assert!(
            collector.output_text().contains("NONZERO_EXIT_42"),
            "trailing output lost: {:?}",
            collector.output_text()
        );
    }
}

#[cfg(unix)]
#[test]
fn test_kill_escalates_sighup_to_sigkill_when_hup_ignored() {
    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        args: vec![
            "-c".to_string(),
            "trap '' HUP; printf 'HUP_IGNORED_READY\\n'; sleep 30".to_string(),
        ],
        cwd: None,
        env: Vec::new(),
        size: PtySize::default(),
        ..PtySpawnOpts::default()
    };

    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    assert!(
        collector.wait_for_output("HUP_IGNORED_READY", Duration::from_secs(5)),
        "child did not signal ready: {:?}",
        collector.output_text()
    );

    let start = Instant::now();
    pty.kill().expect("kill failed");
    let status = collector
        .wait_for_exit(Duration::from_secs(3))
        .expect("timed out waiting for SIGKILL escalation");
    let elapsed = start.elapsed();

    assert_eq!(
        status,
        PtyExitStatus {
            code: 137,
            signal: Some("SIGKILL".to_string()),
        }
    );
    assert!(
        elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(2),
        "expected ~300ms SIGHUP grace before SIGKILL, took {:?}",
        elapsed
    );
}

#[cfg(unix)]
#[test]
fn test_default_login_shell_uses_leading_dash_argv0_and_iutf8() {
    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: None,
        args: vec![
            "-c".to_string(),
            "printf 'ARGV0:%s\\n' \"$0\"; stty -a".to_string(),
        ],
        cwd: None,
        env: Vec::new(),
        size: PtySize::default(),
        ..PtySpawnOpts::default()
    };

    let _pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    let status = collector
        .wait_for_exit(Duration::from_secs(5))
        .expect("timed out waiting for default shell exit");
    assert_eq!(status.code, 0);
    assert_eq!(status.signal, None);

    let out = collector.output_text();
    assert!(
        out.contains("ARGV0:-"),
        "expected login shell argv[0] starting with '-', got: {:?}",
        out
    );
    // Verify IUTF8 is enabled (shown as `iutf8` without leading `-` in `stty -a`)
    assert!(
        out.contains("iutf8") && !out.contains("-iutf8"),
        "expected IUTF8 enabled in termios, got: {:?}",
        out
    );
}

#[cfg(unix)]
#[test]
fn test_large_input_and_output_transfer_without_loss() {
    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        size: PtySize::default(),
        ..PtySpawnOpts::default()
    };

    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");

    // Put slave into raw -echo mode so canonical line buffer limit does not truncate a 256 KiB write.
    pty.write_all(
        b"stty raw -echo; printf 'RAW_''READY\\n'; head -c 262144 | wc -c | tr -d ' \\r\\n'; printf 'BYTES_''DONE\\n'; exit 0\n",
    )
    .expect("write setup failed");

    assert!(
        collector.wait_for_output("RAW_READY", Duration::from_secs(5)),
        "raw mode not ready: {:?}",
        collector.output_text()
    );

    let payload = vec![b'A'; 262_144];
    pty.write_all(&payload).expect("large write_all failed");

    let status = collector
        .wait_for_exit(Duration::from_secs(10))
        .expect("timed out waiting for large transfer exit");
    assert!(status.is_clean_zero());
    let out = collector.output_text();
    assert!(
        out.contains("262144BYTES_DONE"),
        "expected exact 262144 byte count, got: {:?}",
        out
    );
}

#[cfg(unix)]
#[test]
fn test_missing_shell_returns_error_and_missing_cwd_falls_back_to_home() {
    use std::io::ErrorKind;
    use std::path::PathBuf;

    // 1. Nonexistent shell returns io::ErrorKind::NotFound cleanly (no zombie / hang).
    let err = spawn_pty(
        PtySpawnOpts {
            shell: Some("/nonexistent/dorat-no-such-shell-binary".to_string()),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            ..PtySpawnOpts::default()
        },
        |_| {},
    )
    .err()
    .expect("expected error for missing shell");
    assert_eq!(err.kind(), ErrorKind::NotFound);

    // 2. Nonexistent cwd falls back to $HOME (set to `/` for deterministic comparison).
    let collector = Collector::default();
    let _pty = spawn_pty(
        PtySpawnOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "printf 'FALLBACK_PWD:%s\\n' \"$PWD\"".to_string()],
            cwd: Some(PathBuf::from("/dorat-definitely-does-not-exist-cwd")),
            env: vec![("HOME".to_string(), "/".to_string())],
            size: PtySize::default(),
            ..PtySpawnOpts::default()
        },
        collector.callback(),
    )
    .expect("spawn_pty should fall back to HOME when cwd missing");

    let status = collector
        .wait_for_exit(Duration::from_secs(5))
        .expect("timed out waiting for fallback cwd exit");
    assert!(status.is_clean_zero());
    assert!(
        collector.output_text().contains("FALLBACK_PWD:/"),
        "expected HOME fallback /, got: {:?}",
        collector.output_text()
    );
}

#[cfg(unix)]
#[test]
fn test_shutdown_unblocks_blocked_write_all_holding_arc() {
    use std::io::ErrorKind;

    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        args: vec![
            "-c".to_string(),
            "stty raw -echo; printf 'WRITE_BLOCK_READY\\n'; sleep 30".to_string(),
        ],
        cwd: None,
        env: Vec::new(),
        size: PtySize::default(),
        ..PtySpawnOpts::default()
    };

    let pty = Arc::new(spawn_pty(opts, collector.callback()).expect("spawn_pty failed"));
    assert!(
        collector.wait_for_output("WRITE_BLOCK_READY", Duration::from_secs(5)),
        "child did not reach ready state: {:?}",
        collector.output_text()
    );

    let pty_writer = Arc::clone(&pty);
    let writer = std::thread::spawn(move || {
        // 2 MiB exceeds kernel PTY input buffer while child sleeps without reading stdin,
        // forcing write_all() to block in poll([master_fd, shutdown_pipe_rd]).
        let payload = vec![b'X'; 2 * 1024 * 1024];
        pty_writer.write_all(&payload)
    });

    std::thread::sleep(Duration::from_millis(80));
    let start = Instant::now();
    pty.shutdown();
    // Idempotent second call must also succeed safely.
    pty.shutdown();

    let res = writer.join().expect("writer thread panicked");
    let elapsed = start.elapsed();
    let err = res.expect_err("expected write_all to abort on shutdown");
    assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown took too long to unblock write_all: {:?}",
        elapsed
    );

    // Subsequent writes after shutdown immediately fail with BrokenPipe.
    let after = pty.write_all(b"hi").expect_err("write after shutdown must fail");
    assert_eq!(after.kind(), ErrorKind::BrokenPipe);
}

#[cfg(windows)]
#[test]
fn test_pty_echo_resize_and_clean_exit_zero() {
    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("cmd.exe".to_string()),
        args: vec![
            "/C".to_string(),
            "echo WIN_PTY_OK_%TERM%_%COLORTERM%_%TERM_PROGRAM%".to_string(),
        ],
        cwd: None,
        env: Vec::new(),
        size: PtySize::default(),
        ..PtySpawnOpts::default()
    };

    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    assert!(pty.child_pid() > 0);
    let _ = pty.resize(PtySize {
        cols: 100,
        rows: 30,
        cell_w_px: 8,
        cell_h_px: 16,
    });

    let status = collector
        .wait_for_exit(Duration::from_secs(10))
        .expect("timed out waiting for Windows cmd.exe exit");
    assert_eq!(status.code, 0);
    assert_eq!(status.signal, None);
    assert_eq!(collector.exit_count(), 1);
    assert!(!collector.data_after_exit());
    assert_eq!(pty.foreground_cwd(), None);
    assert!(
        collector
            .output_text()
            .contains("WIN_PTY_OK_xterm-256color_truecolor_dorat"),
        "unexpected Windows PTY output: {:?}",
        collector.output_text()
    );
}

#[test]
fn test_split_windows_command_line_and_quoting() {
    use std::path::PathBuf;

    use dorat_pty::shell_hook::{build_windows_command_line_with, split_windows_command_line};

    // 1. Simple shell with flag
    assert_eq!(
        split_windows_command_line("pwsh.exe -NoLogo"),
        ("pwsh.exe".to_string(), vec!["-NoLogo".to_string()])
    );

    // 2. Quoted path with spaces + flag
    assert_eq!(
        split_windows_command_line(r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#),
        (
            r"C:\Program Files\PowerShell\7\pwsh.exe".to_string(),
            vec!["-NoLogo".to_string()],
        )
    );

    // 3. Quoted path with spaces, no args
    assert_eq!(
        split_windows_command_line(r#""C:\Program Files\PowerShell\7\pwsh.exe""#),
        (r"C:\Program Files\PowerShell\7\pwsh.exe".to_string(), Vec::new())
    );

    // 4. Unquoted Windows path with spaces (non-existent on Unix host)
    assert_eq!(
        split_windows_command_line(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        (r"C:\Program Files\PowerShell\7\pwsh.exe".to_string(), Vec::new())
    );
    assert_eq!(
        split_windows_command_line(r"C:\Program Files\PowerShell\7\pwsh.exe -NoLogo"),
        (
            r"C:\Program Files\PowerShell\7\pwsh.exe".to_string(),
            vec!["-NoLogo".to_string()],
        )
    );

    // 5. Quoted args containing spaces and escaped quotes
    assert_eq!(
        split_windows_command_line(
            r#""C:\My Dir\pwsh.exe" -WorkingDirectory "D:\My Projects\app" -Command "Write-Host \"ok\"""#
        ),
        (
            r"C:\My Dir\pwsh.exe".to_string(),
            vec![
                "-WorkingDirectory".to_string(),
                r"D:\My Projects\app".to_string(),
                "-Command".to_string(),
                r#"Write-Host "ok""#.to_string(),
            ],
        )
    );

    // 6. Rebuilding quoted exe + arg never over-quotes
    let opts = PtySpawnOpts {
        shell: Some(r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#.to_string()),
        ..PtySpawnOpts::default()
    };
    let (cmd, exe) = build_windows_command_line_with(&opts, || "cmd.exe".to_string());
    assert_eq!(exe, r"C:\Program Files\PowerShell\7\pwsh.exe");
    assert!(
        cmd.starts_with(r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo -NoExit -Command "#),
        "unexpected rebuilt command line: {cmd}"
    );
    assert!(
        !cmd.starts_with(r#""""#),
        "must not double-quote already-quoted path: {cmd}"
    );

    // 7. Existing temp file with spaces on disk -> single exe, cleanly quoted once
    let dir = std::env::temp_dir().join(format!("dorat pty split {}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let exe_file: PathBuf = dir.join("custom shell.exe");
    std::fs::write(&exe_file, b"").expect("create temp exe");
    let exe_str = exe_file.to_string_lossy().into_owned();
    assert_eq!(split_windows_command_line(&exe_str), (exe_str.clone(), Vec::new()));
    let (cmd_existing, _) = build_windows_command_line_with(
        &PtySpawnOpts {
            shell: Some(exe_str.clone()),
            ..PtySpawnOpts::default()
        },
        || "cmd.exe".to_string(),
    );
    assert_eq!(cmd_existing, format!("\"{exe_str}\""));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_resolve_windows_default_shell_priority() {
    use std::path::PathBuf;

    use dorat_pty::shell_hook::resolve_windows_default_shell_with;

    let dir_a = PathBuf::from("/fake/bin_a");
    let dir_b = PathBuf::from("/fake/bin_b");
    let dirs = vec![PathBuf::new(), dir_a.clone(), dir_b.clone()];

    // 1. pwsh.exe in later dir beats powershell.exe in earlier dir
    let resolved = resolve_windows_default_shell_with(
        &dirs,
        Some(r"C:\Windows\System32\cmd.exe"),
        |p| p == dir_a.join("powershell.exe") || p == dir_b.join("pwsh.exe"),
    );
    assert_eq!(PathBuf::from(resolved), dir_b.join("pwsh.exe"));

    // 2. powershell.exe when pwsh.exe is absent
    let resolved = resolve_windows_default_shell_with(
        &dirs,
        Some(r"C:\Windows\System32\cmd.exe"),
        |p| p == dir_a.join("powershell.exe"),
    );
    assert_eq!(PathBuf::from(resolved), dir_a.join("powershell.exe"));

    // 3. %COMSPEC% when neither PowerShell exists
    let resolved =
        resolve_windows_default_shell_with(&dirs, Some(r"C:\Windows\System32\cmd.exe"), |_| false);
    assert_eq!(resolved, r"C:\Windows\System32\cmd.exe");

    // 4. cmd.exe fallback when COMSPEC is missing or blank
    assert_eq!(
        resolve_windows_default_shell_with(&dirs, None, |_| false),
        "cmd.exe"
    );
    assert_eq!(
        resolve_windows_default_shell_with(&dirs, Some("   "), |_| false),
        "cmd.exe"
    );
}

#[test]
fn test_powershell_command_builder_and_osc7_uri_roundtrip() {
    use std::path::PathBuf;

    use dorat_pty::shell_hook::{
        build_powershell_init_script, build_windows_command_line_with,
        encode_windows_path_to_osc7_uri,
    };

    // 1. With history_file containing single quote + history_max_entries > 0
    let hist_path = PathBuf::from(r"C:\Users\O'Brien\.dorat\history\tab-1\shell_history");
    let opts = PtySpawnOpts {
        shell: Some("pwsh.exe -NoLogo".to_string()),
        history_file: Some(hist_path.clone()),
        history_max_entries: 2000,
        ..PtySpawnOpts::default()
    };
    let (cmd, exe) = build_windows_command_line_with(&opts, || "cmd.exe".to_string());
    assert_eq!(exe, "pwsh.exe");
    assert!(
        cmd.starts_with("pwsh.exe -NoLogo -NoExit -Command "),
        "unexpected pwsh cmd: {cmd}"
    );

    let script = build_powershell_init_script(Some(&hist_path), 2000);
    assert!(script.contains("Get-Command Set-PSReadLineOption -ErrorAction Ignore"));
    assert!(
        script.contains(
            r"Set-PSReadLineOption -HistorySavePath 'C:\Users\O''Brien\.dorat\history\tab-1\shell_history' -MaximumHistoryCount 2000"
        ),
        "expected single-quote escaped history path in script: {script}"
    );
    assert!(script.contains("function global:prompt"));
    assert!(
        script.contains(r"StartsWith('\\?\')"),
        "PowerShell init script must match exact Win32 extended-length prefix '\\?\\': {script}"
    );
    assert!(
        !script.contains(r"StartsWith('\\\\?\\')"),
        "PowerShell init script must not over-escape '\\?\\' prefix: {script}"
    );
    assert!(
        cmd.contains(r"StartsWith('\\?\')"),
        "quoted Windows command line must preserve exact '\\?\\' prefix: {cmd}"
    );
    assert!(script.contains("[System.Uri]::EscapeDataString"));
    assert!(script.contains("file:///"));
    assert!(script.contains("[char]27"));
    assert!(script.contains("[char]7"));
    // Must stay compatible with Windows PowerShell 5.1 & avoid Win32 quote escaping hazards.
    assert!(
        !script.contains('"'),
        "PowerShell init script should avoid double quotes: {script}"
    );
    assert!(
        !script.contains("`e"),
        "PowerShell init script must not use PS7-only `e escape: {script}"
    );
    assert!(
        !script.contains("$PROFILE"),
        "PowerShell init script must never touch $PROFILE: {script}"
    );

    // 2. Without history_file (or with history_max_entries == 0): still installs OSC 7 prompt hook
    let script_no_hist = build_powershell_init_script(None, 2000);
    assert!(!script_no_hist.contains("Set-PSReadLineOption"));
    assert!(script_no_hist.contains("function global:prompt"));
    let script_zero = build_powershell_init_script(Some(&hist_path), 0);
    assert!(!script_zero.contains("Set-PSReadLineOption"));
    assert!(script_zero.contains("function global:prompt"));

    // 3. Existing -NoExit is not duplicated
    let (cmd_noexit, _) = build_windows_command_line_with(
        &PtySpawnOpts {
            shell: Some("powershell.exe -NoLogo -NoExit".to_string()),
            ..PtySpawnOpts::default()
        },
        || "cmd.exe".to_string(),
    );
    assert_eq!(cmd_noexit.matches("-NoExit").count(), 1);
    assert!(cmd_noexit.starts_with("powershell.exe -NoLogo -NoExit -Command "));

    // 4. Explicit -Command / -c / -File / -f / -EncodedCommand / -e skips hook injection
    for shell_spec in [
        r#"pwsh.exe -Command "Get-Date""#,
        "pwsh.exe -c Get-Date",
        "pwsh.exe -c:Get-Date",
        "powershell.exe /Command Get-Date",
        r"pwsh.exe -File C:\scripts\run.ps1",
        r"pwsh.exe -f run.ps1",
        "pwsh.exe -EncodedCommand SQBuAHYAbwBrAGUA",
        "pwsh.exe -e SQBuAHYAbwBrAGUA",
        "pwsh.exe -ec SQBuAHYAbwBrAGUA",
        "pwsh.exe -Version",
        "pwsh.exe -Help",
        "pwsh.exe -?",
    ] {
        let (built, _) = build_windows_command_line_with(
            &PtySpawnOpts {
                shell: Some(shell_spec.to_string()),
                history_file: Some(hist_path.clone()),
                history_max_entries: 2000,
                ..PtySpawnOpts::default()
            },
            || "cmd.exe".to_string(),
        );
        assert!(
            !built.contains("Set-PSReadLineOption") && !built.contains("function global:prompt"),
            "hook should be skipped for `{shell_spec}`, got: {built}"
        );
    }

    let (built_args_file, _) = build_windows_command_line_with(
        &PtySpawnOpts {
            shell: Some("pwsh.exe".to_string()),
            args: vec!["-File".to_string(), "script.ps1".to_string()],
            history_file: Some(hist_path.clone()),
            history_max_entries: 2000,
            ..PtySpawnOpts::default()
        },
        || "cmd.exe".to_string(),
    );
    assert_eq!(built_args_file, "pwsh.exe -File script.ps1");

    // 5. cmd.exe does not receive PowerShell hook
    let (built_cmd, _) = build_windows_command_line_with(
        &PtySpawnOpts {
            shell: Some("cmd.exe".to_string()),
            args: vec!["/C".to_string(), "echo ok".to_string()],
            history_file: Some(hist_path),
            history_max_entries: 2000,
            ..PtySpawnOpts::default()
        },
        || "cmd.exe".to_string(),
    );
    assert_eq!(built_cmd, r#"cmd.exe /C "echo ok""#);

    // 6. URI-escaped OSC 7 round-trip verification (matching dorat-core parse_osc7_uri_to_local_path)
    fn decode_file_osc7_to_windows_path(uri: &str) -> Option<String> {
        let rest = uri.strip_prefix("file:///")?;
        let bytes = rest.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                decoded.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
            decoded.push(bytes[i]);
            i += 1;
        }
        let s = String::from_utf8(decoded).ok()?;
        let mut win = s.replace('/', "\\");
        if win.len() == 2 {
            win.push('\\');
        }
        Some(win)
    }

    for (raw_path, expected_uri, expected_decoded) in [
        (r"C:\", "file:///C:/", r"C:\"),
        (
            r"C:\Users\me\My Documents",
            "file:///C:/Users/me/My%20Documents",
            r"C:\Users\me\My Documents",
        ),
        (
            r"C:\Users\me\literal%20dir\space dir",
            "file:///C:/Users/me/literal%2520dir/space%20dir",
            r"C:\Users\me\literal%20dir\space dir",
        ),
        (
            r"C:\Users\me\hash#1\q?2\a+b\中文",
            "file:///C:/Users/me/hash%231/q%3F2/a%2Bb/%E4%B8%AD%E6%96%87",
            r"C:\Users\me\hash#1\q?2\a+b\中文",
        ),
        (
            r"\\?\C:\Users\me\dir%20name",
            "file:///C:/Users/me/dir%2520name",
            r"C:\Users\me\dir%20name",
        ),
    ] {
        let encoded = encode_windows_path_to_osc7_uri(raw_path)
            .unwrap_or_else(|| panic!("expected URI for {raw_path}"));
        assert_eq!(encoded, expected_uri, "URI mismatch for {raw_path}");
        let round_tripped = decode_file_osc7_to_windows_path(&encoded)
            .unwrap_or_else(|| panic!("failed to decode {encoded}"));
        assert_eq!(
            round_tripped, expected_decoded,
            "round-trip mismatch for {raw_path}"
        );
    }

    assert_eq!(
        encode_windows_path_to_osc7_uri(r"\\server\share\dir"),
        None
    );
}

#[test]
fn test_bash_and_zsh_shell_history_env_integration() {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    use dorat_pty::shell_hook::{
        BASH_HISTORY_FLUSH_CMD, apply_posix_shell_integration, apply_shell_history_integration,
        merge_bash_prompt_command,
    };

    // 1. BASH_HISTORY_FLUSH_CMD guards HISTFILE & parent dir existence and merge is idempotent
    assert!(
        BASH_HISTORY_FLUSH_CMD.contains(r#"[ -n "${HISTFILE:-}" ] && [ -d "${HISTFILE%/*}" ]"#),
        "BASH_HISTORY_FLUSH_CMD must guard against deleted history dir: {BASH_HISTORY_FLUSH_CMD}"
    );
    assert_eq!(merge_bash_prompt_command(None), BASH_HISTORY_FLUSH_CMD);
    assert_eq!(
        merge_bash_prompt_command(Some(BASH_HISTORY_FLUSH_CMD)),
        BASH_HISTORY_FLUSH_CMD
    );
    assert_eq!(merge_bash_prompt_command(Some("")), BASH_HISTORY_FLUSH_CMD);
    assert_eq!(
        merge_bash_prompt_command(Some("   ")),
        BASH_HISTORY_FLUSH_CMD
    );
    assert_eq!(
        merge_bash_prompt_command(Some(";;;")),
        BASH_HISTORY_FLUSH_CMD
    );
    assert_eq!(
        merge_bash_prompt_command(Some("update_title")),
        format!("update_title; {BASH_HISTORY_FLUSH_CMD}")
    );
    assert_eq!(
        merge_bash_prompt_command(Some("update_title; ")),
        format!("update_title; {BASH_HISTORY_FLUSH_CMD}")
    );
    assert_eq!(
        merge_bash_prompt_command(Some("update_title # keep")),
        format!("update_title # keep\n{BASH_HISTORY_FLUSH_CMD}")
    );
    assert_eq!(merge_bash_prompt_command(Some("history -a")), "history -a");
    assert_eq!(
        merge_bash_prompt_command(Some("foo; history -a; bar")),
        "foo; history -a; bar"
    );
    assert_eq!(
        merge_bash_prompt_command(Some("foo && history -a")),
        "foo && history -a"
    );
    assert_eq!(
        merge_bash_prompt_command(Some("my_history -a")),
        format!("my_history -a; {BASH_HISTORY_FLUSH_CMD}")
    );
    assert_eq!(
        merge_bash_prompt_command(Some("history -c")),
        format!("history -c; {BASH_HISTORY_FLUSH_CMD}")
    );

    // 2. Bash env integration preserves existing PROMPT_COMMAND
    let mut bash_env: BTreeMap<OsString, OsString> = BTreeMap::new();
    bash_env.insert(OsString::from("PROMPT_COMMAND"), OsString::from("my_hook"));
    let bash_opts = PtySpawnOpts {
        tab_id: Some("tab-bash-1".to_string()),
        history_file: Some(PathBuf::from("/tmp/dorat/tab-bash-1/shell_history")),
        history_max_entries: 2000,
        ..PtySpawnOpts::default()
    };
    apply_posix_shell_integration("/bin/bash", &bash_opts, &mut bash_env);
    assert_eq!(
        bash_env.get(OsStr::new("HISTFILE")),
        Some(&OsString::from("/tmp/dorat/tab-bash-1/shell_history"))
    );
    assert_eq!(
        bash_env.get(OsStr::new("HISTSIZE")),
        Some(&OsString::from("2000"))
    );
    assert_eq!(
        bash_env.get(OsStr::new("HISTFILESIZE")),
        Some(&OsString::from("2000"))
    );
    assert_eq!(
        bash_env.get(OsStr::new("DORAT_TAB_ID")),
        Some(&OsString::from("tab-bash-1"))
    );
    assert_eq!(
        bash_env.get(OsStr::new("PROMPT_COMMAND")),
        Some(&OsString::from(format!(
            "my_hook; {BASH_HISTORY_FLUSH_CMD}"
        )))
    );
    assert!(!bash_env.contains_key(OsStr::new("SAVEHIST")));

    // Re-applying is idempotent (no duplicate `history -a`)
    apply_posix_shell_integration("/bin/bash", &bash_opts, &mut bash_env);
    assert_eq!(
        bash_env.get(OsStr::new("PROMPT_COMMAND")),
        Some(&OsString::from(format!(
            "my_hook; {BASH_HISTORY_FLUSH_CMD}"
        )))
    );

    // 3. Zsh env integration sets HISTFILE / SAVEHIST / HISTSIZE / DORAT_TAB_ID
    let mut zsh_env: BTreeMap<OsString, OsString> = BTreeMap::new();
    let zsh_opts = PtySpawnOpts {
        tab_id: Some("tab-zsh-2".to_string()),
        history_file: Some(PathBuf::from("/tmp/dorat/tab-zsh-2/shell_history")),
        history_max_entries: 2500,
        ..PtySpawnOpts::default()
    };
    apply_posix_shell_integration("/opt/homebrew/bin/zsh", &zsh_opts, &mut zsh_env);
    assert_eq!(
        zsh_env.get(OsStr::new("HISTFILE")),
        Some(&OsString::from("/tmp/dorat/tab-zsh-2/shell_history"))
    );
    assert_eq!(
        zsh_env.get(OsStr::new("SAVEHIST")),
        Some(&OsString::from("2500"))
    );
    assert_eq!(
        zsh_env.get(OsStr::new("HISTSIZE")),
        Some(&OsString::from("2500"))
    );
    assert_eq!(
        zsh_env.get(OsStr::new("DORAT_TAB_ID")),
        Some(&OsString::from("tab-zsh-2"))
    );
    assert!(!zsh_env.contains_key(OsStr::new("PROMPT_COMMAND")));
    assert!(!zsh_env.contains_key(OsStr::new("HISTFILESIZE")));

    // 4. Disabled history (`history_max_entries == 0`) exports DORAT_TAB_ID only
    let mut disabled_env: BTreeMap<OsString, OsString> = BTreeMap::new();
    let disabled_opts = PtySpawnOpts {
        tab_id: Some("tab-nohist".to_string()),
        history_file: Some(PathBuf::from("/tmp/should-not-inject")),
        history_max_entries: 0,
        ..PtySpawnOpts::default()
    };
    apply_posix_shell_integration("/bin/bash", &disabled_opts, &mut disabled_env);
    assert_eq!(
        disabled_env.get(OsStr::new("DORAT_TAB_ID")),
        Some(&OsString::from("tab-nohist"))
    );
    assert!(!disabled_env.contains_key(OsStr::new("HISTFILE")));
    assert!(!disabled_env.contains_key(OsStr::new("PROMPT_COMMAND")));

    // 5. Unified entry point handles PowerShell args + DORAT_TAB_ID
    let mut ps_args = vec!["-NoLogo".to_string()];
    let mut ps_env: BTreeMap<OsString, OsString> = BTreeMap::new();
    let ps_opts = PtySpawnOpts {
        tab_id: Some("tab-ps-3".to_string()),
        history_file: Some(PathBuf::from(r"C:\tmp\tab-ps-3\shell_history")),
        history_max_entries: 2000,
        ..PtySpawnOpts::default()
    };
    apply_shell_history_integration("pwsh.exe", &ps_opts, &mut ps_args, &mut ps_env);
    assert_eq!(
        ps_env.get(OsStr::new("DORAT_TAB_ID")),
        Some(&OsString::from("tab-ps-3"))
    );
    assert_eq!(ps_args.len(), 4);
    assert_eq!(ps_args[0], "-NoLogo");
    assert_eq!(ps_args[1], "-NoExit");
    assert_eq!(ps_args[2], "-Command");
    assert!(ps_args[3].contains("Set-PSReadLineOption"));
    assert!(ps_args[3].contains("function global:prompt"));
}

#[cfg(unix)]
#[test]
fn test_posix_live_bash_env_and_tab_id_injection() {
    use std::path::{Path, PathBuf};

    // 1. Live /bin/sh exports DORAT_TAB_ID
    {
        let collector = Collector::default();
        let opts = PtySpawnOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "printf 'TAB:%s\\n' \"$DORAT_TAB_ID\"".to_string(),
            ],
            tab_id: Some("tab-live-sh-42".to_string()),
            ..PtySpawnOpts::default()
        };
        let _pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
        let status = collector
            .wait_for_exit(Duration::from_secs(5))
            .expect("timed out waiting for /bin/sh exit");
        assert!(status.is_clean_zero());
        assert!(
            collector.output_text().contains("TAB:tab-live-sh-42"),
            "expected DORAT_TAB_ID in /bin/sh, got: {:?}",
            collector.output_text()
        );
    }

    // 2. Live /bin/bash receives HISTFILE, HISTSIZE, HISTFILESIZE, DORAT_TAB_ID, and preserved PROMPT_COMMAND
    if Path::new("/bin/bash").is_file() {
        let collector = Collector::default();
        let opts = PtySpawnOpts {
            shell: Some("/bin/bash".to_string()),
            args: vec![
                "--noprofile".to_string(),
                "--norc".to_string(),
                "-c".to_string(),
                "printf 'BASH:%s|%s|%s|%s|%s\\n' \"$HISTFILE\" \"$HISTSIZE\" \"$HISTFILESIZE\" \"$DORAT_TAB_ID\" \"$PROMPT_COMMAND\""
                    .to_string(),
            ],
            env: vec![("PROMPT_COMMAND".to_string(), "existing_hook".to_string())],
            tab_id: Some("tab-live-bash-99".to_string()),
            history_file: Some(PathBuf::from("/tmp/dorat-live-bash-hist")),
            history_max_entries: 2000,
            ..PtySpawnOpts::default()
        };
        let _pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
        let status = collector
            .wait_for_exit(Duration::from_secs(5))
            .expect("timed out waiting for /bin/bash exit");
        assert!(status.is_clean_zero());
        let expected_bash_out = format!(
            "BASH:/tmp/dorat-live-bash-hist|2000|2000|tab-live-bash-99|existing_hook; {}",
            dorat_pty::shell_hook::BASH_HISTORY_FLUSH_CMD
        );
        assert!(
            collector.output_text().contains(&expected_bash_out),
            "unexpected bash env output: {:?}",
            collector.output_text()
        );

        // 3. Running PROMPT_COMMAND after ClearHistoryCache removes the parent dir produces no error
        let missing_hist = format!(
            "/tmp/dorat-deleted-hist-dir-{}/shell_history",
            std::process::id()
        );
        let guard_collector = Collector::default();
        let guard_opts = PtySpawnOpts {
            shell: Some("/bin/bash".to_string()),
            args: vec![
                "--noprofile".to_string(),
                "--norc".to_string(),
                "-c".to_string(),
                "eval \"$PROMPT_COMMAND\"; printf 'GUARD_OK\\n'".to_string(),
            ],
            tab_id: Some("tab-live-bash-guard".to_string()),
            history_file: Some(PathBuf::from(&missing_hist)),
            history_max_entries: 2000,
            ..PtySpawnOpts::default()
        };
        let _pty = spawn_pty(guard_opts, guard_collector.callback()).expect("spawn guard bash");
        let guard_status = guard_collector
            .wait_for_exit(Duration::from_secs(5))
            .expect("timed out waiting for guard bash exit");
        assert!(guard_status.is_clean_zero());
        let guard_out = guard_collector.output_text();
        assert!(
            guard_out.contains("GUARD_OK")
                && !guard_out.contains("cannot create")
                && !guard_out.contains("No such file"),
            "missing HISTFILE parent dir must be silently skipped by PROMPT_COMMAND; got: {guard_out:?}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn test_macos_foreground_cwd_after_cd_tmp() {
    use std::path::PathBuf;

    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        cwd: Some(PathBuf::from("/")),
        ..PtySpawnOpts::default()
    };

    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    pty.write_all(b"cd /tmp && printf 'CD_TMP_''DONE\\n'\n")
        .expect("write cd failed");
    assert!(
        collector.wait_for_output("CD_TMP_DONE", Duration::from_secs(5)),
        "shell did not finish cd /tmp, got: {:?}",
        collector.output_text()
    );

    let cwd = pty
        .foreground_cwd()
        .expect("expected Some(PathBuf) from macOS foreground_cwd()");
    let expected = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/private/tmp"));
    let actual = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    assert_eq!(
        actual, expected,
        "expected foreground_cwd() to resolve to /private/tmp, got {:?}",
        cwd
    );

    pty.write_all(b"exit 0\n").expect("write exit failed");
    let status = collector
        .wait_for_exit(Duration::from_secs(5))
        .expect("timed out waiting for shell exit");
    assert!(status.is_clean_zero());
    assert_eq!(pty.foreground_cwd(), None);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn test_non_macos_foreground_cwd_returns_none() {
    let collector = Collector::default();
    let opts = PtySpawnOpts {
        shell: Some("/bin/sh".to_string()),
        ..PtySpawnOpts::default()
    };
    let pty = spawn_pty(opts, collector.callback()).expect("spawn_pty failed");
    assert_eq!(pty.foreground_cwd(), None);
    pty.write_all(b"exit 0\n").expect("write exit failed");
    let status = collector
        .wait_for_exit(Duration::from_secs(5))
        .expect("timed out waiting for shell exit");
    assert!(status.is_clean_zero());
}
