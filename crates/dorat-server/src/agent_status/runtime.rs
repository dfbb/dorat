use std::collections::VecDeque;
use std::time::{Duration, Instant};

use dorat_core::config::DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC;
use dorat_core::workspace::{PaneRuntimeStatus, ShellState, TaskState};
use dorat_pty::ForegroundProcessInfo;
use dorat_vt::{SemanticPromptEvent, SemanticPromptKind};

/// Sliding window duration for measuring raw PTY output rate (1 second).
pub const OUTPUT_RATE_WINDOW: Duration = Duration::from_secs(1);

/// Refresh cadence (250 ms, within the 200–500 ms target) while output rate samples are active.
pub const OUTPUT_RATE_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// Coalesce consecutive PTY chunks arriving within this bucket to keep `output_samples` bounded.
const SAMPLE_BUCKET_GRANULARITY: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteShellSession {
    pgid: Option<u32>,
    name: String,
}

fn is_remote_shell_process(name: &str) -> bool {
    let trimmed = name.trim();
    let stem = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "ssh" | "slogin" | "autossh" | "mosh" | "mosh-client" | "limactl" | "lima"
    )
}

/// Per-pane runtime detector tracking OSC 133 shell state, auxiliary foreground process
/// group/name, and 1-second raw PTY output rate + high-output flag.
#[derive(Debug)]
pub struct PaneRuntimeTracker {
    shell_state: ShellState,
    last_exit_code: Option<i32>,
    foreground_process: Option<String>,
    foreground_pgid: Option<u32>,
    foreground_is_child: bool,
    remote_shell_session: Option<RemoteShellSession>,
    output_samples: VecDeque<(Instant, usize)>,
    high_output_threshold_bytes_per_sec: u64,
}

impl Default for PaneRuntimeTracker {
    fn default() -> Self {
        Self::new(DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC)
    }
}

impl PaneRuntimeTracker {
    pub fn new(high_output_threshold_bytes_per_sec: u64) -> Self {
        Self {
            shell_state: ShellState::Unknown,
            last_exit_code: None,
            foreground_process: None,
            foreground_pgid: None,
            foreground_is_child: false,
            remote_shell_session: None,
            output_samples: VecDeque::new(),
            high_output_threshold_bytes_per_sec: high_output_threshold_bytes_per_sec.max(1),
        }
    }

    pub fn set_high_output_threshold(&mut self, threshold_bytes_per_sec: u64) {
        self.high_output_threshold_bytes_per_sec = threshold_bytes_per_sec.max(1);
    }

    pub fn high_output_threshold(&self) -> u64 {
        self.high_output_threshold_bytes_per_sec
    }

    pub fn shell_state(&self) -> ShellState {
        self.shell_state
    }

    /// Updates the OSC 133 shell state machine (`A`/`B` -> `Prompt`, `C` -> `Running`, `D` -> command end + optional exit code).
    pub fn on_semantic_prompt(&mut self, ev: SemanticPromptEvent) {
        match ev.kind {
            SemanticPromptKind::PromptStart | SemanticPromptKind::InputStart => {
                self.shell_state = ShellState::Prompt;
            }
            SemanticPromptKind::OutputStart => {
                self.shell_state = ShellState::Running;
            }
            SemanticPromptKind::CommandEnd => {
                self.last_exit_code = ev.exit_code;
                if self.shell_state == ShellState::Running {
                    self.shell_state = ShellState::Unknown;
                }
            }
        }
    }

    /// Records raw PTY output bytes into the 1-second sliding window.
    pub fn record_pty_output(&mut self, now: Instant, byte_len: usize) {
        self.prune_output_samples(now);
        if byte_len == 0 {
            return;
        }
        if let Some((last_ts, last_bytes)) = self.output_samples.back_mut()
            && now.saturating_duration_since(*last_ts) < SAMPLE_BUCKET_GRANULARITY
        {
            *last_bytes = last_bytes.saturating_add(byte_len);
        } else {
            self.output_samples.push_back((now, byte_len));
        }
    }

    /// Updates auxiliary foreground process name and process group ID.
    /// Does not override OSC 133 `shell_state`, except when entering a remote shell
    /// transport (`ssh`, `limactl`, etc.) whose local `OSC 133;C` only marks launching
    /// the transport rather than a running remote command.
    pub fn update_foreground(&mut self, fg: Option<&ForegroundProcessInfo>) {
        let Some(info) = fg else {
            self.foreground_process = None;
            self.foreground_pgid = None;
            self.foreground_is_child = false;
            self.remote_shell_session = None;
            return;
        };
        self.foreground_pgid = info.pgid;
        self.foreground_is_child = !info.is_shell;
        let trimmed = info.name.trim();
        self.foreground_process = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };

        if !info.is_shell && is_remote_shell_process(trimmed) {
            let session_key = RemoteShellSession {
                pgid: info.pgid,
                name: trimmed.to_ascii_lowercase(),
            };
            if self.remote_shell_session.as_ref() != Some(&session_key) {
                self.remote_shell_session = Some(session_key);
                if self.shell_state != ShellState::Prompt {
                    self.shell_state = ShellState::Prompt;
                }
            }
        } else {
            self.remote_shell_session = None;
        }
    }

    /// Clears transient process/rate state when the root PTY exits.
    pub fn on_root_pty_exit(&mut self) {
        self.shell_state = ShellState::Unknown;
        self.foreground_process = None;
        self.foreground_pgid = None;
        self.foreground_is_child = false;
        self.remote_shell_session = None;
        self.output_samples.clear();
    }

    /// Resets all runtime state on `RestartTab`.
    pub fn reset(&mut self) {
        self.shell_state = ShellState::Unknown;
        self.last_exit_code = None;
        self.foreground_process = None;
        self.foreground_pgid = None;
        self.foreground_is_child = false;
        self.remote_shell_session = None;
        self.output_samples.clear();
    }

    /// Computes the current [`PaneRuntimeStatus`] snapshot at `now`, pruning expired 1s samples.
    pub fn snapshot(&mut self, now: Instant) -> PaneRuntimeStatus {
        self.prune_output_samples(now);
        let output_bytes_per_sec: u64 = self
            .output_samples
            .iter()
            .map(|(_, bytes)| *bytes as u64)
            .fold(0u64, u64::saturating_add);
        let high_output = output_bytes_per_sec >= self.high_output_threshold_bytes_per_sec;
        PaneRuntimeStatus {
            shell_state: self.shell_state,
            foreground_process: self.foreground_process.clone(),
            foreground_pgid: self.foreground_pgid,
            foreground_is_child: self.foreground_is_child,
            output_bytes_per_sec,
            high_output,
            last_exit_code: self.last_exit_code,
            active_agent_name: None,
            task_state: TaskState::None,
            task_name: None,
            task_progress: None,
        }
    }

    /// Returns a 250 ms refresh delay while the 1-second output window holds active samples
    /// so `output_bytes_per_sec` and `high_output` decay cleanly when output stops.
    pub fn timer_hint(&self) -> Option<Duration> {
        if self.output_samples.is_empty() {
            None
        } else {
            Some(OUTPUT_RATE_REFRESH_INTERVAL)
        }
    }

    fn prune_output_samples(&mut self, now: Instant) {
        while let Some(&(ts, _)) = self.output_samples.front() {
            if now.saturating_duration_since(ts) >= OUTPUT_RATE_WINDOW {
                self.output_samples.pop_front();
            } else {
                break;
            }
        }
    }
}
