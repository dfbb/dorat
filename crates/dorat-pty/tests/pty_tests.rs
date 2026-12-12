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
    assert!(
        collector
            .output_text()
            .contains("WIN_PTY_OK_xterm-256color_truecolor_dorat"),
        "unexpected Windows PTY output: {:?}",
        collector.output_text()
    );
}
