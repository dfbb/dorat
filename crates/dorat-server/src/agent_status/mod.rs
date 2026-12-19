pub mod dorat_rules;
pub mod manifest;
pub mod notification_content;
pub mod notifications;
pub mod osc7501;
pub mod prompt_summary;
pub mod runtime;
pub mod task_manifests;
pub mod task_tracker;

use std::time::{Duration, Instant};

use dorat_core::config::TaskDetectionConfig;
use dorat_core::workspace::{PaneRuntimeStatus, TabAgentStatus};
use dorat_pty::ForegroundProcessInfo;
use dorat_vt::{
    ProgramStatusReport, ProgramStatusState, ProgressReportState, SemanticPromptEvent,
    SemanticPromptKind, SemanticPromptPromptKind,
};

use self::manifest::{ManifestState, PreprocessedScreen, Region, contains_ascii_ci_bytes};
use self::notifications::{AttentionCategory, SemanticAttentionEvent};
use self::osc7501::ProgramStatusStore;
use self::runtime::PaneRuntimeTracker;
use self::task_tracker::{TASK_CONFIRM_DELAY, TaskAttentionTracker};

/// Minimum interval between foreground-process / title identity refreshes (~1 Hz).
pub const IDENTITY_POLL_INTERVAL: Duration = Duration::from_millis(1000);
/// Minimum interval between active-screen manifest evaluations (trailing edge guarantees last frame).
pub const SCREEN_SCAN_INTERVAL: Duration = Duration::from_millis(120);
/// Stability window required before `Working -> Done` commits on consecutive `visible_idle` samples.
pub const VISIBLE_IDLE_DEBOUNCE: Duration = Duration::from_millis(450);
/// Number of consecutive ~1 Hz identity misses before releasing a title-identified agent.
const TITLE_RELEASE_MISS_TICKS: u8 = 3;
/// Number of consecutive ~1 Hz scans without live UI before releasing a stale OSC 7501 `Idle`.
const OSC_IDLE_RELEASE_SCANS: u8 = 3;

/// Terminal coding agents with built-in screen-detection manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentApp {
    Codex,
    ClaudeCode,
    Antigravity,
    OpenCode,
    PiAgent,
    Dsh,
    Cursor,
    Copilot,
    Omp,
}

impl AgentApp {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::Antigravity => "agy",
            Self::OpenCode => "opencode",
            Self::PiAgent => "piagent",
            Self::Dsh => "dsh",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Omp => "omp",
        }
    }

    /// Canonical human-readable display name shown in notifications and close-tab guards.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::ClaudeCode => "Claude Code",
            Self::Antigravity => "Antigravity",
            Self::OpenCode => "OpenCode",
            Self::PiAgent => "Pi Agent",
            Self::Dsh => "DeepSeek Harness",
            Self::Cursor => "Cursor",
            Self::Copilot => "GitHub Copilot",
            Self::Omp => "Oh My Pi",
        }
    }

    /// Normalizes a process name or path (basename, ASCII lowercase, stripping
    /// `.exe`/`.cmd`/`.bat`) and resolves it against the built-in agent alias table.
    pub fn from_process_name(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let base = trimmed
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(trimmed)
            .trim();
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
            "codex" => Some(Self::Codex),
            "claude" | "claude-code" | "claude_code" => Some(Self::ClaudeCode),
            "agy" | "antigravity" | "antigravity-cli" => Some(Self::Antigravity),
            "opencode" | "opencode-cli" => Some(Self::OpenCode),
            "pi" | "piagent" | "pi-agent" | "pi-coding-agent" => Some(Self::PiAgent),
            "dsh" | "dsh-tui" | "deepseek-harness" | "deepseek-harness-tui" => Some(Self::Dsh),
            "cursor" | "cursor-agent" | "cursor_agent" | "cursor-cli" => Some(Self::Cursor),
            "copilot" | "copilot-cli" | "github-copilot" | "github_copilot"
            | "github-copilot-cli" | "ghcs" => Some(Self::Copilot),
            "omp" | "oh-my-pi" | "oh_my_pi" => Some(Self::Omp),
            _ if stem.starts_with("codex-") => Some(Self::Codex),
            _ if stem.starts_with("claude-") => Some(Self::ClaudeCode),
            _ if stem.starts_with("opencode-") => Some(Self::OpenCode),
            _ if stem.starts_with("cursor-agent-") => Some(Self::Cursor),
            _ if stem.starts_with("copilot-") => Some(Self::Copilot),
            _ if stem.starts_with("omp-") => Some(Self::Omp),
            _ => None,
        }
    }

    /// Predicate suitable for `PtyHandle::foreground_process`.
    pub fn recognizes_process_name(raw: &str) -> bool {
        Self::from_process_name(raw).is_some()
    }
}

/// Type alias for the lazy foreground-process probe callback used by evaluation contexts.
pub type ForegroundProcessProbe<'a> =
    &'a dyn Fn(&dyn Fn(&str) -> bool) -> Option<ForegroundProcessInfo>;

/// Abstraction over evaluation contexts allowing both legacy 4-field [`EvalContext`]
/// and full lazy-probe [`PerceptionContext`] (with `is_alt_screen` and `screen_cols` closures).
pub trait EvalContextLike {
    fn now(&self) -> Instant;
    fn is_focused(&self) -> bool;
    fn probe_foreground(&self, recognizes: &dyn Fn(&str) -> bool) -> Option<ForegroundProcessInfo>;
    fn read_screen(&self) -> Option<String>;
    fn is_alt_screen(&self) -> bool {
        false
    }
    fn screen_cols(&self) -> usize {
        0
    }
}

/// Evaluation inputs supplied by `TabSession` or unit tests (backward-compatible 4-field form).
pub struct EvalContext<'a> {
    pub now: Instant,
    /// `true` when at least one focused client is currently viewing this tab.
    pub is_focused: bool,
    /// Lazy foreground process probe (`None` if unavailable or PTY exited).
    pub probe_foreground: ForegroundProcessProbe<'a>,
    /// Lazy plain-text snapshot of the live active screen (`GHOSTTY_POINT_TAG_ACTIVE`).
    pub read_screen: &'a dyn Fn() -> Option<String>,
}

impl EvalContextLike for EvalContext<'_> {
    fn now(&self) -> Instant {
        self.now
    }

    fn is_focused(&self) -> bool {
        self.is_focused
    }

    fn probe_foreground(&self, recognizes: &dyn Fn(&str) -> bool) -> Option<ForegroundProcessInfo> {
        (self.probe_foreground)(recognizes)
    }

    fn read_screen(&self) -> Option<String> {
        (self.read_screen)()
    }
}

/// Full Track 2 evaluation context adding lazy `is_alt_screen` and `screen_cols` closures
/// (Blueprint P2-1) so high-frequency PTY chunks avoid extra `TabInner` lock acquisitions
/// unless a screen scan actually executes.
pub struct PerceptionContext<'a> {
    pub now: Instant,
    pub is_focused: bool,
    pub probe_foreground: ForegroundProcessProbe<'a>,
    pub read_screen: &'a dyn Fn() -> Option<String>,
    /// Lazy check for whether the terminal's alternate screen buffer is active.
    pub is_alt_screen: &'a dyn Fn() -> bool,
    /// Lazy read of the terminal's current column count (0 disables wrap joining).
    pub screen_cols: &'a dyn Fn() -> usize,
}

impl EvalContextLike for PerceptionContext<'_> {
    fn now(&self) -> Instant {
        self.now
    }

    fn is_focused(&self) -> bool {
        self.is_focused
    }

    fn probe_foreground(&self, recognizes: &dyn Fn(&str) -> bool) -> Option<ForegroundProcessInfo> {
        (self.probe_foreground)(recognizes)
    }

    fn read_screen(&self) -> Option<String> {
        (self.read_screen)()
    }

    fn is_alt_screen(&self) -> bool {
        (self.is_alt_screen)()
    }

    fn screen_cols(&self) -> usize {
        (self.screen_cols)()
    }
}

/// Next wake-up deadline requested by [`TabAgentStatusTracker`] for the demand-only
/// per-tab watchdog task. [`TrackerTimerHint::None`] means zero background timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerTimerHint {
    None,
    After(Duration),
}

/// Strips a single buttonless SGR mouse-move sequence (`\x1b[<Cb;Cx;CyM` where
/// `(Cb & !0b0001_1100) == 35`, i.e., motion bit 32 + no-button 3 with optional Shift/Alt/Ctrl).
/// Strictly preserves clicks (`0..=2`), drags (`32..=34`), releases (`m`), and wheel (`>=64`).
fn strip_sgr_buttonless_mouse_move(data: &[u8]) -> Option<&[u8]> {
    let body = data.strip_prefix(b"\x1b[<")?;
    let mut i = 0usize;
    let mut nums = [0u32; 3];
    for (part_idx, slot) in nums.iter_mut().enumerate() {
        let start = i;
        let mut val: u32 = 0;
        while i < body.len() && body[i].is_ascii_digit() {
            val = val.checked_mul(10)?.checked_add(u32::from(body[i] - b'0'))?;
            i += 1;
        }
        if i == start {
            return None;
        }
        *slot = val;
        if part_idx < 2 {
            if body.get(i) != Some(&b';') {
                return None;
            }
            i += 1;
        }
    }
    if body.get(i) != Some(&b'M') {
        return None;
    }
    let cb = nums[0];
    if (cb & !0b0001_1100) == 35 {
        Some(&body[i + 1..])
    } else {
        None
    }
}

/// Strips a single buttonless X10 6-byte mouse-move sequence (`\x1b[M<cb><cx><cy>`).
fn strip_x10_buttonless_mouse_move(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 6 || !data.starts_with(b"\x1b[M") {
        return None;
    }
    let cb = data[3];
    if cb >= 32 && ((cb - 32) & !0b0001_1100) == 35 {
        Some(&data[6..])
    } else {
        None
    }
}

/// Returns `true` only when `data` contains real user input rather than an empty frame,
/// DEC `?1004` focus report escape sequences (`\x1b[I` / `\x1b[O`), or DEC `?1003`
/// buttonless hover mouse-move sequences (SGR/X10).
pub fn is_real_user_pty_input(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let mut rest = data;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(b"\x1b[I") {
            rest = after;
        } else if let Some(after) = rest.strip_prefix(b"\x1b[O") {
            rest = after;
        } else if let Some(after) = strip_sgr_buttonless_mouse_move(rest) {
            rest = after;
        } else if let Some(after) = strip_x10_buttonless_mouse_move(rest) {
            rest = after;
        } else {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum IdentitySource {
    #[default]
    None,
    /// Directly observed via local OS foreground process inspection (`probe_foreground`).
    Process,
    /// Seeded from an OSC 7501 `app=` report (may be running over SSH/tmux/subshell).
    Osc,
    /// Inferred via Priority-2 OSC 0/2 window-title fallback (e.g. over SSH/tmux).
    Title,
}

/// Option A presentation & unread latch layer sitting above `ProgramStatusStore` and `ScreenDetector`.
#[derive(Debug, Default, Clone)]
struct PresentationState {
    /// Latched `Done` or `Error` state surviving trailing `OSC 7501 state=idle` and
    /// staying visible until dismissed per Option A (background focus or foreground user input/new turn).
    latched: Option<TabAgentStatus>,
    /// Set when the user dismissed a terminal `OSC 7501` root record (`Done`/`Error`)
    /// while the program was still running (`osc_active` retained, projected as `Idle`).
    osc_dismissed: bool,
}

impl PresentationState {
    fn on_active_signal(&mut self) {
        self.latched = None;
        self.osc_dismissed = false;
    }

    fn on_terminal_signal(&mut self, status: TabAgentStatus) {
        debug_assert!(matches!(
            status,
            TabAgentStatus::Done | TabAgentStatus::Error
        ));
        self.latched = Some(status);
        self.osc_dismissed = false;
    }

    fn clear_all(&mut self) {
        self.latched = None;
        self.osc_dismissed = false;
    }
}

/// Authoritative per-tab agent & task perception state machine combining:
/// 1. Authoritative `OSC 7501` [`ProgramStatusStore`] (with anti-resurrection + 3-scan stale `idle` release);
/// 2. Foreground-process + title-ownership + multiplexer-peeled manifests + `dorat_rules` fallback;
/// 3. Strictly mutually exclusive long-running [`TaskAttentionTracker`];
/// 4. Option A [`PresentationState`] unread latch and semantic attention event IDs.
#[derive(Debug)]
pub struct TabAgentStatusTracker {
    osc_store: ProgramStatusStore,
    presentation: PresentationState,
    runtime: PaneRuntimeTracker,
    task_tracker: TaskAttentionTracker,

    task_config: TaskDetectionConfig,
    include_prompt_summary: bool,

    // Focus tracking for background -> foreground edge detection.
    was_focused: bool,

    // Terminal metadata fed directly from raw TerminalEvents (never TabMeta CWD fallbacks).
    raw_osc_title: String,
    osc_progress: String,

    // Title ownership snapshot taken when an agent is first identified via foreground process.
    pre_agent_title: String,
    agent_updated_title: bool,
    // Stale OSC 0/2 title left behind by an exited agent (e.g. remote shells that do not
    // overwrite OSC 0 on prompt), suppressed from re-triggering title fallback until a fresh
    // `on_title_changed` or live agent screen UI appears.
    suppressed_stale_title: Option<String>,

    // Identity & screen-fallback detector state.
    agent: Option<AgentApp>,
    last_agent_display_name: Option<String>,
    identity: IdentitySource,
    title_miss_ticks: u8,
    osc_idle_absent_scans: u8,
    saw_multiplexer_chrome: bool,
    screen_state: TabAgentStatus,
    has_worked_in_turn: bool,
    had_agent_in_turn: bool,
    program_exited_to_shell: bool,
    root_pty_exited_abnormal: bool,
    last_bottom_error: bool,

    // Semantic event & notification metadata.
    next_event_id: u64,
    agent_event: Option<SemanticAttentionEvent>,
    agent_prompt_summary: Option<String>,
    agent_working_since: Option<Instant>,
    agent_last_duration: Option<Duration>,
    agent_last_exit_code: Option<i32>,

    // Throttle & debounce bookkeeping.
    last_identity_check: Option<Instant>,
    pending_identity_check: bool,
    last_screen_scan: Option<Instant>,
    pending_screen_rescan: bool,
    last_task_scan: Option<Instant>,
    pending_task_rescan: bool,
    confirmed_root_shell: bool,
    visible_idle_since: Option<Instant>,
}

impl Default for TabAgentStatusTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TabAgentStatusTracker {
    pub fn new() -> Self {
        Self {
            osc_store: ProgramStatusStore::new(),
            presentation: PresentationState::default(),
            runtime: PaneRuntimeTracker::default(),
            task_tracker: TaskAttentionTracker::new(),
            task_config: TaskDetectionConfig::default(),
            include_prompt_summary: true,
            was_focused: false,
            raw_osc_title: String::new(),
            osc_progress: String::new(),
            pre_agent_title: String::new(),
            agent_updated_title: false,
            suppressed_stale_title: None,
            agent: None,
            last_agent_display_name: None,
            identity: IdentitySource::None,
            title_miss_ticks: 0,
            osc_idle_absent_scans: 0,
            saw_multiplexer_chrome: false,
            screen_state: TabAgentStatus::None,
            has_worked_in_turn: false,
            had_agent_in_turn: false,
            program_exited_to_shell: false,
            root_pty_exited_abnormal: false,
            last_bottom_error: false,
            next_event_id: 0,
            agent_event: None,
            agent_prompt_summary: None,
            agent_working_since: None,
            agent_last_duration: None,
            agent_last_exit_code: None,
            last_identity_check: None,
            pending_identity_check: false,
            last_screen_scan: None,
            pending_screen_rescan: false,
            last_task_scan: None,
            pending_task_rescan: false,
            confirmed_root_shell: false,
            visible_idle_since: None,
        }
    }

    pub fn osc_store(&self) -> &ProgramStatusStore {
        &self.osc_store
    }

    pub fn is_osc_active(&self) -> bool {
        !self.osc_store.is_empty()
    }

    pub fn detected_agent(&self) -> Option<AgentApp> {
        self.agent
    }

    pub fn runtime(&self) -> &PaneRuntimeTracker {
        &self.runtime
    }

    pub fn task_tracker(&self) -> &TaskAttentionTracker {
        &self.task_tracker
    }

    pub fn raw_osc_title(&self) -> &str {
        &self.raw_osc_title
    }

    pub fn set_high_output_threshold(&mut self, threshold_bytes_per_sec: u64) {
        self.runtime
            .set_high_output_threshold(threshold_bytes_per_sec);
    }

    pub fn set_task_config(&mut self, cfg: TaskDetectionConfig) {
        let disabled = !cfg.enabled;
        self.task_config = cfg;
        if disabled {
            self.task_tracker.reset();
            self.pending_task_rescan = false;
        }
    }

    pub fn set_include_prompt_summary(&mut self, include: bool) {
        self.include_prompt_summary = include;
        if !include {
            self.agent_prompt_summary = None;
        }
    }

    /// Returns the canonical human-readable display name of the currently active Coding Agent
    /// (e.g. `"Claude Code"`, `"Codex"`, `"Oh My Pi"`, or an OSC 7501 app name), or `None`
    /// when `status() == TabAgentStatus::None`.
    pub fn active_agent_display_name(&self) -> Option<&str> {
        if self.status() == TabAgentStatus::None {
            return None;
        }
        if let Some(app) = self.agent {
            return Some(app.display_name());
        }
        if let Some(raw_app) = self.osc_store.primary_app() {
            if let Some(app) = AgentApp::from_process_name(raw_app) {
                return Some(app.display_name());
            }
            let trimmed = raw_app.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        self.last_agent_display_name.as_deref()
    }

    /// Returns the display name of the active or unseen-finished task, if any.
    pub fn active_task_display_name(&self) -> Option<&str> {
        if self.status() != TabAgentStatus::None {
            return None;
        }
        self.task_tracker.display_name()
    }

    /// Returns the active Coding Agent display name when an agent is active, otherwise the
    /// active/unseen Task display name.
    pub fn active_display_name(&self) -> Option<&str> {
        self.active_agent_display_name()
            .or_else(|| self.active_task_display_name())
    }

    pub fn agent_semantic_event(&self) -> Option<SemanticAttentionEvent> {
        self.agent_event
    }

    pub fn task_semantic_event(&self) -> Option<SemanticAttentionEvent> {
        if self.status() != TabAgentStatus::None {
            return None;
        }
        self.task_tracker.semantic_event()
    }

    pub fn prompt_summary(&self) -> Option<&str> {
        if !self.include_prompt_summary {
            return None;
        }
        if self.status() == TabAgentStatus::Blocked {
            return self.agent_prompt_summary.as_deref();
        }
        if self.status() == TabAgentStatus::None {
            return self.task_tracker.prompt_summary();
        }
        None
    }

    pub fn last_duration(&self) -> Option<Duration> {
        if self.status() != TabAgentStatus::None {
            self.agent_last_duration
        } else {
            self.task_tracker.last_duration()
        }
    }

    pub fn last_exit_code(&self) -> Option<i32> {
        if self.status() != TabAgentStatus::None {
            self.agent_last_exit_code
        } else {
            self.task_tracker.exit_code()
        }
    }

    /// Computes the fused [`PaneRuntimeStatus`] snapshot combining OS/OSC 133/rate runtime
    /// state, canonical `active_agent_name`, and non-agent `TaskAttentionTracker` snapshot.
    pub fn runtime_status(&mut self, now: Instant) -> PaneRuntimeStatus {
        let mut rt = self.runtime.snapshot(now);
        let agent_status = self.status();
        rt.active_agent_name = self.active_agent_display_name().map(str::to_string);
        if agent_status == TabAgentStatus::None {
            let task = self.task_tracker.snapshot();
            rt.task_state = task.state;
            rt.task_name = task.name;
            rt.task_progress = task.progress;
        }
        rt
    }

    /// Returns the `osc_title` passed to manifest rules after title-ownership filtering.
    /// Returns `""` while an agent identified via process has not yet emitted a changed
    /// title (and the title lacks an unmistakable agent signature), preventing stale shell
    /// titles from triggering `codex.toml`'s `osc_title_idle`.
    pub fn effective_osc_title(&self) -> &str {
        if self.agent_updated_title || title_has_agent_signature(&self.raw_osc_title) {
            &self.raw_osc_title
        } else {
            ""
        }
    }

    /// Computes the current externally visible [`TabAgentStatus`].
    pub fn status(&self) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return TabAgentStatus::Error;
        }
        if let Some(latched) = self.presentation.latched {
            return latched;
        }
        if let Some(primary_state) = self.osc_store.primary_state() {
            return match primary_state {
                ProgramStatusState::Working => TabAgentStatus::Working,
                ProgramStatusState::Blocked => TabAgentStatus::Blocked,
                ProgramStatusState::Idle => TabAgentStatus::Idle,
                // Primary record is Done/Error and no longer latched -> already dismissed
                // while program still running; retain osc_active and project Idle.
                ProgramStatusState::Done | ProgramStatusState::Error => TabAgentStatus::Idle,
                ProgramStatusState::Clear => TabAgentStatus::None,
            };
        }
        if self.agent.is_some() {
            return self.screen_state;
        }
        TabAgentStatus::None
    }

    /// Returns the earliest next wake-up duration needed by this tab's demand-only watchdog,
    /// or [`TrackerTimerHint::None`] when no background timer is required.
    pub fn timer_hint(&self, now: Instant) -> TrackerTimerHint {
        if self.root_pty_exited_abnormal {
            return TrackerTimerHint::None;
        }

        let mut earliest: Option<Duration> = None;
        let mut consider = |delay: Duration| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(delay),
                None => delay,
            });
        };

        let osc_active = self.is_osc_active();
        if !osc_active && self.agent.is_some() {
            if self.pending_screen_rescan {
                let delay = match self.last_screen_scan {
                    Some(last) => {
                        SCREEN_SCAN_INTERVAL.saturating_sub(now.saturating_duration_since(last))
                    }
                    None => Duration::ZERO,
                };
                consider(delay);
            }
            if let Some(first_idle) = self.visible_idle_since {
                let delay = VISIBLE_IDLE_DEBOUNCE
                    .saturating_sub(now.saturating_duration_since(first_idle));
                consider(delay);
            }
        } else if !osc_active && self.agent.is_none() && self.task_config.enabled {
            if self.pending_task_rescan {
                let delay = match self.last_task_scan {
                    Some(last) => {
                        SCREEN_SCAN_INTERVAL.saturating_sub(now.saturating_duration_since(last))
                    }
                    None => Duration::ZERO,
                };
                consider(delay);
            }
            if let Some(confirm_delay) = self.task_tracker.timer_hint() {
                let delay = match self.last_task_scan {
                    Some(last) => {
                        confirm_delay.saturating_sub(now.saturating_duration_since(last))
                    }
                    None => confirm_delay,
                };
                consider(delay);
            }
        }

        let need_identity_timer = self.agent.is_some()
            || (osc_active && !self.program_exited_to_shell)
            || self.pending_identity_check
            || self.runtime.shell_state() == dorat_core::workspace::ShellState::Running;
        if need_identity_timer {
            let delay = match self.last_identity_check {
                Some(last) => {
                    IDENTITY_POLL_INTERVAL.saturating_sub(now.saturating_duration_since(last))
                }
                None => IDENTITY_POLL_INTERVAL,
            };
            consider(delay);
        }

        if let Some(rate_delay) = self.runtime.timer_hint() {
            consider(rate_delay);
        }

        match earliest {
            Some(d) => TrackerTimerHint::After(d),
            None => TrackerTimerHint::None,
        }
    }

    /// Handles an incoming `libghostty-vt` `TerminalEvent::ProgramStatus` (OSC 7501).
    pub fn on_program_status(
        &mut self,
        report: ProgramStatusReport,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let is_root = report.id.is_empty();
        let incoming_id = report.id.clone();
        let state = report.state;
        let report_app = AgentApp::from_process_name(&report.app);
        let report_message = report.message.clone();
        let prev_primary = self.osc_store.primary_identity();
        self.osc_store.apply(report);
        let next_primary = self.osc_store.primary_identity();
        let primary_changed = next_primary != prev_primary;

        if state == ProgramStatusState::Clear {
            if self.osc_store.is_empty() {
                self.osc_idle_absent_scans = 0;
                if is_root {
                    self.presentation.clear_all();
                    self.program_exited_to_shell = false;
                    self.has_worked_in_turn = false;
                    self.visible_idle_since = None;
                    self.last_bottom_error = false;
                    self.osc_progress.clear();
                    self.screen_state = TabAgentStatus::None;
                    self.agent_prompt_summary = None;

                    let agent_was_osc_reported = self
                        .agent
                        .is_some_and(|a| self.osc_store.has_reported_agent(a));
                    if self.identity != IdentitySource::Process || agent_was_osc_reported {
                        self.clear_screen_agent_state();
                        if !self.raw_osc_title.is_empty() {
                            self.suppressed_stale_title = Some(self.raw_osc_title.clone());
                        }
                    }
                } else {
                    self.presentation.osc_dismissed = false;
                }
                self.pending_identity_check = true;
                self.pending_screen_rescan = true;
                self.refresh_identity(ctx, false);
                self.maybe_classify_screen(ctx);
                self.sync_agent_event(ctx.now(), false);
                return self.status();
            }

            let mut fresh_terminal = false;
            if let Some(primary) = self.osc_store.primary_state() {
                match primary {
                    ProgramStatusState::Working | ProgramStatusState::Blocked => {
                        self.presentation.on_active_signal();
                    }
                    ProgramStatusState::Done => {
                        if primary_changed && !self.osc_store.primary_is_dismissed() {
                            self.presentation.on_terminal_signal(TabAgentStatus::Done);
                            fresh_terminal = true;
                        }
                    }
                    ProgramStatusState::Error => {
                        if primary_changed && !self.osc_store.primary_is_dismissed() {
                            self.presentation.on_terminal_signal(TabAgentStatus::Error);
                            fresh_terminal = true;
                        }
                    }
                    ProgramStatusState::Idle | ProgramStatusState::Clear => {}
                }
            }
            self.sync_agent_event(ctx.now(), fresh_terminal);
            return self.status();
        }

        // Strict mutual exclusion: any active Coding Agent resets non-agent task tracking.
        self.task_tracker.reset();
        self.pending_task_rescan = false;
        self.osc_idle_absent_scans = 0;

        // Seed known agent identity from OSC 7501 `app=` as `IdentitySource::Osc` (never
        // `IdentitySource::Process`, which is reserved for direct local OS process detection)
        // so root `state=clear` and idle screen-liveness checks release cleanly over SSH/tmux.
        self.suppressed_stale_title = None;
        if let Some(app) = report_app
            .or_else(|| {
                self.osc_store
                    .primary_app()
                    .and_then(AgentApp::from_process_name)
            })
        {
            self.last_agent_display_name = Some(app.display_name().to_string());
            if self.agent.is_none() {
                self.agent = Some(app);
                self.identity = IdentitySource::Osc;
                self.title_miss_ticks = 0;
            }
        } else if let Some(raw_app) = self.osc_store.primary_app() {
            let trimmed = raw_app.trim();
            if !trimmed.is_empty() {
                self.last_agent_display_name = Some(trimmed.to_string());
            }
        }

        // Authoritative report received from a live program.
        self.program_exited_to_shell = false;
        self.had_agent_in_turn = true;
        self.visible_idle_since = None;
        self.pending_screen_rescan = false;
        self.pending_identity_check = false;
        self.last_identity_check = Some(ctx.now());

        let effective = self.osc_store.primary_state().unwrap_or(state);
        let mut fresh_terminal = false;
        match effective {
            ProgramStatusState::Working => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.has_worked_in_turn = true;
                self.agent_prompt_summary = None;
                self.agent_last_exit_code = None;
                self.presentation.on_active_signal();
            }
            ProgramStatusState::Blocked => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.presentation.on_active_signal();
                let incoming_is_primary = next_primary
                    .as_ref()
                    .is_some_and(|(id, _, _)| id == &incoming_id);
                if self.include_prompt_summary && (primary_changed || incoming_is_primary) {
                    let msg_summary = if incoming_is_primary {
                        prompt_summary::extract_task_prompt_summary(&report_message)
                    } else {
                        self.osc_store
                            .primary_record()
                            .and_then(|r| prompt_summary::extract_task_prompt_summary(&r.message))
                    };
                    self.agent_prompt_summary = msg_summary.or_else(|| {
                        let screen = ctx.read_screen()?;
                        let preprocessed = PreprocessedScreen::from_raw(&screen, ctx.is_alt_screen());
                        let lines = preprocessed.collect_lines();
                        let refs: Vec<&str> = lines.items.iter().map(|l| l.text).collect();
                        prompt_summary::extract_prompt_summary(&refs, ctx.screen_cols())
                    });
                }
            }
            ProgramStatusState::Done => {
                if primary_changed && !self.osc_store.primary_is_dismissed() {
                    self.agent_prompt_summary = None;
                    self.presentation.on_terminal_signal(TabAgentStatus::Done);
                    fresh_terminal = true;
                }
            }
            ProgramStatusState::Error => {
                if primary_changed && !self.osc_store.primary_is_dismissed() {
                    self.agent_prompt_summary = None;
                    self.presentation.on_terminal_signal(TabAgentStatus::Error);
                    fresh_terminal = true;
                }
            }
            ProgramStatusState::Idle => {
                self.agent_prompt_summary = None;
                // Preserve any latched unread Done/Error (`working -> done -> idle`).
                if self.presentation.latched.is_none() {
                    self.presentation.osc_dismissed = false;
                }
            }
            ProgramStatusState::Clear => {}
        }

        self.sync_agent_event(ctx.now(), fresh_terminal);
        self.status()
    }

    /// Handles passive `OSC 133` (`TerminalEvent::SemanticPrompt`) events.
    pub fn on_semantic_prompt(
        &mut self,
        ev: SemanticPromptEvent,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        self.runtime.on_semantic_prompt(ev);

        match ev.kind {
            SemanticPromptKind::PromptStart => {
                if ev.prompt_kind == SemanticPromptPromptKind::Primary {
                    self.handle_returned_to_shell();
                    self.had_agent_in_turn = false;
                    self.pending_identity_check = true;
                }
            }
            SemanticPromptKind::OutputStart => {
                self.confirmed_root_shell = false;
                if ctx.is_focused() && self.presentation.latched.is_some() {
                    self.dismiss_latched();
                }
                if !self.is_osc_active() {
                    self.pending_identity_check = true;
                }
            }
            SemanticPromptKind::CommandEnd => {
                let agent_was_active =
                    self.is_osc_active() || self.agent.is_some() || self.had_agent_in_turn;
                self.had_agent_in_turn = false;
                if agent_was_active {
                    if let Some(code) = ev.exit_code {
                        self.agent_last_exit_code = Some(code);
                        if code != 0 {
                            self.handle_returned_to_shell();
                            self.presentation.on_terminal_signal(TabAgentStatus::Error);
                            self.sync_agent_event(ctx.now(), true);
                            return self.status();
                        }
                        self.handle_returned_to_shell();
                    }
                } else if self.task_tracker.is_active() {
                    self.task_tracker.finalize_osc133(
                        ev.exit_code,
                        ctx.is_focused(),
                        ctx.now(),
                        &mut self.next_event_id,
                    );
                }
            }
            SemanticPromptKind::InputStart => {}
        }

        self.sync_agent_event(ctx.now(), false);
        self.status()
    }

    /// Handles `OSC 9;4` (`TerminalEvent::ProgressReport`) updates for manifests such as `claude.toml`.
    pub fn on_progress_report(
        &mut self,
        state: ProgressReportState,
        progress: Option<u8>,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let formatted = format_osc_progress(state, progress);
        let changed = self.osc_progress != formatted;
        self.osc_progress = formatted;
        if (changed || state == ProgressReportState::Remove)
            && !self.is_osc_active()
            && self.agent.is_some()
        {
            self.pending_screen_rescan = true;
            self.maybe_classify_screen(ctx);
        }
        self.sync_agent_event(ctx.now(), false);
        self.status()
    }

    /// Records the raw `TerminalEvent::TitleChanged` value (BEFORE any `TabMeta.title` CWD fallback).
    pub fn on_title_changed(
        &mut self,
        raw_title: &str,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        self.raw_osc_title.clear();
        self.raw_osc_title.push_str(raw_title);
        self.suppressed_stale_title = None;

        if self.root_pty_exited_abnormal {
            return self.status();
        }

        if self.agent.is_some()
            && !self.agent_updated_title
            && (self.raw_osc_title != self.pre_agent_title
                || title_has_agent_signature(&self.raw_osc_title))
        {
            self.agent_updated_title = true;
        }

        if self.is_osc_active() {
            return self.status();
        }

        if self.agent.is_none() && detect_agent_from_title(&self.raw_osc_title).is_some() {
            self.refresh_identity(ctx, false);
        }

        if self.agent.is_some() {
            self.pending_screen_rescan = true;
            self.maybe_classify_screen(ctx);
        }

        self.sync_agent_event(ctx.now(), false);
        self.status()
    }

    /// Called on every non-empty PTY output chunk (independent of whether `TerminalEvent`s fired).
    pub fn note_pty_output(&mut self, ctx: &impl EvalContextLike) -> TabAgentStatus {
        self.note_pty_output_bytes(0, ctx)
    }

    /// Called on every non-empty PTY output chunk with its raw byte length.
    pub fn note_pty_output_bytes(
        &mut self,
        byte_len: usize,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let now = ctx.now();
        self.runtime.record_pty_output(now, byte_len);

        let identity_due = self.identity_refresh_due(now);

        if self.is_osc_active() {
            if !self.program_exited_to_shell && identity_due {
                self.refresh_identity(ctx, true);
            }
            self.sync_agent_event(now, false);
            return self.status();
        }

        if identity_due {
            self.refresh_identity(ctx, true);
        } else if self.agent.is_none() && self.last_identity_check != Some(now) {
            self.pending_identity_check = true;
        }

        if self.agent.is_some() {
            self.pending_screen_rescan = true;
            self.maybe_classify_screen(ctx);
        } else if !self.is_osc_active() && self.task_config.enabled && !self.confirmed_root_shell {
            self.pending_task_rescan = true;
            self.maybe_scan_tasks(ctx, false);
        }

        self.sync_agent_event(now, false);
        self.status()
    }

    /// Invoked by the demand-only per-tab watchdog when [`TrackerTimerHint::After`] elapses.
    pub fn on_timer_tick(&mut self, ctx: &impl EvalContextLike) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let now = ctx.now();
        let osc_active = self.is_osc_active();
        let wants_identity = self.agent.is_some()
            || (osc_active && !self.program_exited_to_shell)
            || self.pending_identity_check
            || self.runtime.shell_state() == dorat_core::workspace::ShellState::Running;
        if wants_identity && self.identity_refresh_due(now) {
            self.refresh_identity(ctx, true);
        }

        if !self.is_osc_active() && self.agent.is_some() {
            let debounce_due = self
                .visible_idle_since
                .is_some_and(|t| now.saturating_duration_since(t) >= VISIBLE_IDLE_DEBOUNCE);
            if self.pending_screen_rescan || debounce_due {
                self.maybe_classify_screen(ctx);
            }
        } else if !self.is_osc_active()
            && self.agent.is_none()
            && self.task_config.enabled
            && !self.confirmed_root_shell
        {
            let confirm_due = self.task_tracker.timer_hint().is_some_and(|delay| {
                self.last_task_scan
                    .is_none_or(|last| now.saturating_duration_since(last) >= delay)
            });
            if self.pending_task_rescan || confirm_due {
                self.maybe_scan_tasks(ctx, confirm_due);
            }
        }

        self.sync_agent_event(now, false);
        self.status()
    }

    /// Handles tab focus / attach transitions (Option A background unread dismissal).
    pub fn on_focus_changed(
        &mut self,
        now_focused: bool,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        let became_focused = !self.was_focused && now_focused;
        self.was_focused = now_focused;

        if self.root_pty_exited_abnormal {
            return self.status();
        }

        if became_focused {
            self.task_tracker.mark_seen();

            if self.is_osc_active()
                || self.agent.is_some()
                || self.presentation.latched.is_some()
                || self.identity_refresh_due(ctx.now())
            {
                self.refresh_identity(ctx, false);
            }

            if self.presentation.latched.is_some() {
                self.dismiss_latched();
            }

            if !self.is_osc_active() && self.agent.is_some() && self.pending_screen_rescan {
                self.maybe_classify_screen(ctx);
            }
        }

        self.sync_agent_event(ctx.now(), false);
        self.status()
    }

    /// Handles `WireFrame::PtyInput` (Option A foreground dismissal on real user input).
    pub fn on_pty_input(&mut self, data: &[u8], ctx: &impl EvalContextLike) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }
        if !is_real_user_pty_input(data) {
            return self.status();
        }

        if ctx.is_focused() {
            self.task_tracker.mark_seen();
            if self.presentation.latched.is_some() {
                if self.is_osc_active() || self.agent.is_some() {
                    self.refresh_identity(ctx, false);
                }
                self.dismiss_latched();
            }
        }

        self.sync_agent_event(ctx.now(), false);
        self.status()
    }

    /// Handles root PTY process exit (`is_clean_zero == false` corresponds to `ExitedAbnormal`).
    pub fn on_root_pty_exit(
        &mut self,
        is_clean_zero: bool,
        ctx: &impl EvalContextLike,
    ) -> TabAgentStatus {
        self.osc_store.clear_all();
        self.clear_screen_agent_state();
        self.task_tracker.reset();
        self.pending_identity_check = false;
        self.pending_task_rescan = false;
        self.had_agent_in_turn = false;
        self.has_worked_in_turn = false;
        self.program_exited_to_shell = true;
        self.presentation.clear_all();
        self.osc_idle_absent_scans = 0;

        self.runtime.on_root_pty_exit();
        self.root_pty_exited_abnormal = !is_clean_zero;
        self.sync_agent_event(ctx.now(), !is_clean_zero);
        self.status()
    }

    /// Resets all tracker state on `RestartTab` (including clearing pane-lifetime OSC 7501
    /// `reported_agent_ids`, while preserving user config and monotonic event IDs).
    pub fn on_restart_tab(&mut self) -> TabAgentStatus {
        let was_focused = self.was_focused;
        let threshold = self.runtime.high_output_threshold();
        let task_config = self.task_config.clone();
        let include_prompt_summary = self.include_prompt_summary;
        let next_event_id = self.next_event_id;
        *self = Self::new();
        self.was_focused = was_focused;
        self.runtime.set_high_output_threshold(threshold);
        self.task_config = task_config;
        self.include_prompt_summary = include_prompt_summary;
        self.next_event_id = next_event_id;
        self.osc_store.clear_reported_agents();
        self.status()
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn alloc_event_id(&mut self) -> u64 {
        self.next_event_id = self.next_event_id.wrapping_add(1);
        if self.next_event_id == 0 {
            self.next_event_id = 1;
        }
        self.next_event_id
    }

    fn sync_agent_event(&mut self, now: Instant, force_new_terminal: bool) {
        let cur = self.status();
        if cur == TabAgentStatus::None {
            self.agent_event = None;
            self.agent_prompt_summary = None;
            self.agent_working_since = None;
            return;
        }
        if cur == TabAgentStatus::Working && self.agent_working_since.is_none() {
            self.agent_working_since = Some(now);
            self.agent_last_duration = None;
        }
        if matches!(cur, TabAgentStatus::Done | TabAgentStatus::Error)
            && let Some(start) = self.agent_working_since.take()
        {
            self.agent_last_duration = Some(now.saturating_duration_since(start));
        }
        if cur != TabAgentStatus::Blocked {
            self.agent_prompt_summary = None;
        }
        let changed = self.agent_event.map(|e| e.status) != Some(cur);
        if changed || (force_new_terminal && matches!(cur, TabAgentStatus::Done | TabAgentStatus::Error)) {
            let id = self.alloc_event_id();
            self.agent_event = Some(SemanticAttentionEvent {
                id,
                category: AttentionCategory::Agent,
                status: cur,
            });
        }
    }

    fn identity_refresh_due(&self, now: Instant) -> bool {
        match self.last_identity_check {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= IDENTITY_POLL_INTERVAL,
        }
    }

    fn dismiss_latched(&mut self) {
        self.presentation.latched = None;
        self.has_worked_in_turn = false;
        if self.is_osc_active() {
            if self.program_exited_to_shell {
                self.osc_store.clear_all();
                self.presentation.osc_dismissed = false;
            } else {
                self.osc_store.dismiss_terminal_records();
                self.presentation.osc_dismissed = self.osc_store.primary_is_dismissed();
            }
        }
    }

    fn handle_returned_to_shell(&mut self) {
        self.program_exited_to_shell = true;
        self.osc_idle_absent_scans = 0;
        self.pending_task_rescan = false;
        self.task_tracker.clear_active_on_shell_prompt();
        self.osc_store.drop_transient();
        if self.presentation.latched.is_none() {
            self.osc_store.clear_all();
            self.presentation.osc_dismissed = false;
        }
        if self.agent.is_some() {
            self.clear_screen_agent_state();
            self.has_worked_in_turn = false;
        }
        if !self.raw_osc_title.is_empty() {
            self.suppressed_stale_title = Some(self.raw_osc_title.clone());
        }
    }

    /// Releases a stale OSC 7501 `Idle` (or dismissed `Done`/`Error` projecting `Idle`) after
    /// 3 consecutive ~1 Hz scans without live agent UI over SSH/tmux, while strictly preserving
    /// any latched unread `Done`/`Error`.
    fn release_stale_osc_idle(&mut self) {
        self.osc_idle_absent_scans = 0;
        self.program_exited_to_shell = true;
        self.osc_store.drop_transient();
        if self.presentation.latched.is_none() {
            self.osc_store.clear_all();
            self.presentation.osc_dismissed = false;
        }
        if self.osc_store.is_empty() {
            self.clear_screen_agent_state();
            self.has_worked_in_turn = false;
            if !self.raw_osc_title.is_empty() {
                self.suppressed_stale_title = Some(self.raw_osc_title.clone());
            }
        }
    }

    fn clear_screen_agent_state(&mut self) {
        self.agent = None;
        self.identity = IdentitySource::None;
        self.pre_agent_title.clear();
        self.agent_updated_title = false;
        self.title_miss_ticks = 0;
        self.screen_state = TabAgentStatus::None;
        self.visible_idle_since = None;
        self.pending_screen_rescan = false;
        self.last_bottom_error = false;
        self.osc_progress.clear();
        self.agent_prompt_summary = None;
    }

    fn refresh_identity(&mut self, ctx: &impl EvalContextLike, allow_title_miss_increment: bool) {
        self.last_identity_check = Some(ctx.now());
        self.pending_identity_check = false;

        let fg = ctx.probe_foreground(&AgentApp::recognizes_process_name);
        self.runtime.update_foreground(fg.as_ref());
        let was_confirmed_root_shell = self.confirmed_root_shell;
        self.confirmed_root_shell = fg.as_ref().is_some_and(|info| info.is_shell);
        if was_confirmed_root_shell
            && !self.confirmed_root_shell
            && self.agent.is_none()
            && !self.is_osc_active()
            && self.task_config.enabled
        {
            self.pending_task_rescan = true;
        }

        if let Some(ref info) = fg {
            if info.is_shell {
                self.handle_returned_to_shell();
                return;
            }

            let proc_app = AgentApp::from_process_name(&info.name).or_else(|| {
                info.script_hint
                    .as_deref()
                    .and_then(AgentApp::from_process_name)
            });

            if let Some(app) = proc_app {
                // OSC 7501 anti-resurrection: an agent that has already reported via OSC 7501
                // during this pane's lifetime must NOT be adopted by screen/process fallback
                // after it clears/exits; relaunching it will re-activate via its fresh OSC 7501.
                if !self.is_osc_active() && self.osc_store.has_reported_agent(app) {
                    if self.agent == Some(app) {
                        self.clear_screen_agent_state();
                    }
                    return;
                }

                self.task_tracker.reset();
                self.pending_task_rescan = false;
                self.program_exited_to_shell = false;
                self.had_agent_in_turn = true;
                self.suppressed_stale_title = None;
                self.title_miss_ticks = 0;
                self.osc_idle_absent_scans = 0;
                self.last_agent_display_name = Some(app.display_name().to_string());
                if self.agent != Some(app) || self.identity != IdentitySource::Process {
                    let switching_app = self.agent != Some(app);
                    if switching_app {
                        self.pre_agent_title = self.raw_osc_title.clone();
                        self.agent_updated_title = title_has_agent_signature(&self.raw_osc_title);
                        self.screen_state = TabAgentStatus::None;
                        self.visible_idle_since = None;
                        self.last_bottom_error = false;
                        self.osc_progress.clear();
                    }
                    self.agent = Some(app);
                    self.identity = IdentitySource::Process;
                    self.title_miss_ticks = 0;
                    self.pending_screen_rescan = true;
                }
                return;
            }
        }

        // Foreground process is either unavailable (`None`) or a non-shell wrapper/transport
        // (`ssh`, `limactl`, `tmux`, local subshell, or a child process).
        if self.is_osc_active() {
            let primary_is_idle = self.osc_store.primary_state() == Some(ProgramStatusState::Idle);
            let dismissed_projecting_idle = self.status() == TabAgentStatus::Idle;
            if self.identity != IdentitySource::Process
                && (primary_is_idle || dismissed_projecting_idle)
                && allow_title_miss_increment
            {
                let alt_active = ctx.is_alt_screen();
                if let Some(screen) = ctx.read_screen() {
                    let preprocessed = PreprocessedScreen::from_raw(&screen, alt_active);
                    if alt_active {
                        if preprocessed.had_multiplexer_chrome {
                            self.saw_multiplexer_chrome = true;
                        }
                    } else {
                        self.saw_multiplexer_chrome = false;
                    }
                    let alt_owned = alt_active && !self.saw_multiplexer_chrome;
                    let live_ui = alt_owned
                        || self.agent.is_some_and(|app| {
                            dorat_rules::screen_shows_live_agent_ui_preprocessed(app, &preprocessed)
                        });
                    if live_ui {
                        self.osc_idle_absent_scans = 0;
                    } else {
                        self.osc_idle_absent_scans = self.osc_idle_absent_scans.saturating_add(1);
                        if self.osc_idle_absent_scans >= OSC_IDLE_RELEASE_SCANS {
                            self.release_stale_osc_idle();
                        }
                    }
                } else {
                    self.osc_idle_absent_scans = 0;
                }
            }
            return;
        }

        if let Some(cur_app) = self.agent {
            if self.status() == TabAgentStatus::Idle {
                if allow_title_miss_increment {
                    let live_ui = ctx.read_screen().is_none_or(|screen| {
                        let preprocessed = PreprocessedScreen::from_raw(&screen, ctx.is_alt_screen());
                        dorat_rules::screen_shows_live_agent_ui_preprocessed(cur_app, &preprocessed)
                    });
                    if live_ui {
                        self.title_miss_ticks = 0;
                    } else {
                        self.title_miss_ticks = self.title_miss_ticks.saturating_add(1);
                        if self.title_miss_ticks >= TITLE_RELEASE_MISS_TICKS {
                            self.handle_returned_to_shell();
                        }
                    }
                }
                return;
            }

            if self.identity == IdentitySource::Title {
                if title_keeps_agent(cur_app, &self.raw_osc_title) {
                    self.title_miss_ticks = 0;
                } else if allow_title_miss_increment {
                    self.title_miss_ticks = self.title_miss_ticks.saturating_add(1);
                    if self.title_miss_ticks >= TITLE_RELEASE_MISS_TICKS {
                        self.handle_returned_to_shell();
                    }
                }
            }
            return;
        }

        // Priority-2 title fallback (only reachable when foreground is NOT confirmed to be shell).
        if let Some(app) = detect_agent_from_title(&self.raw_osc_title) {
            // OSC 7501 anti-resurrection: never resurrect an OSC 7501 reporter from title/screen.
            if self.osc_store.has_reported_agent(app) {
                return;
            }

            let title_suppressed = self
                .suppressed_stale_title
                .as_deref()
                .is_some_and(|stale| stale == self.raw_osc_title);
            if title_suppressed {
                let live_ui = ctx.read_screen().is_some_and(|screen| {
                    let preprocessed = PreprocessedScreen::from_raw(&screen, ctx.is_alt_screen());
                    dorat_rules::screen_shows_live_agent_ui_preprocessed(app, &preprocessed)
                });
                if !live_ui {
                    return;
                }
                self.suppressed_stale_title = None;
            }
            self.task_tracker.reset();
            self.pending_task_rescan = false;
            self.program_exited_to_shell = false;
            self.had_agent_in_turn = true;
            self.agent = Some(app);
            self.last_agent_display_name = Some(app.display_name().to_string());
            self.identity = IdentitySource::Title;
            self.pre_agent_title.clear();
            self.agent_updated_title = true;
            self.title_miss_ticks = 0;
            self.screen_state = TabAgentStatus::None;
            self.visible_idle_since = None;
            self.last_bottom_error = false;
            self.pending_screen_rescan = true;
        }
    }

    fn maybe_classify_screen(&mut self, ctx: &impl EvalContextLike) {
        let Some(app) = self.agent else {
            return;
        };
        if self.is_osc_active() {
            return;
        }

        let now = ctx.now();
        let debounce_due = self
            .visible_idle_since
            .is_some_and(|t| now.saturating_duration_since(t) >= VISIBLE_IDLE_DEBOUNCE);
        let throttle_ok = self
            .last_screen_scan
            .is_none_or(|t| now.saturating_duration_since(t) >= SCREEN_SCAN_INTERVAL);

        if !throttle_ok && !debounce_due {
            return;
        }

        self.pending_screen_rescan = false;
        self.last_screen_scan = Some(now);

        let Some(screen) = ctx.read_screen() else {
            return;
        };
        let alt_active = ctx.is_alt_screen();
        let preprocessed = PreprocessedScreen::from_raw(&screen, alt_active);
        if alt_active {
            if preprocessed.had_multiplexer_chrome {
                self.saw_multiplexer_chrome = true;
            }
        } else {
            self.saw_multiplexer_chrome = false;
        }

        let osc_title = self.effective_osc_title().to_string();
        let Ok((screen_only, full)) =
            manifest::detect_preprocessed(app, &preprocessed, &osc_title, &self.osc_progress)
        else {
            return;
        };

        // Dual-path arbitration: a live-anchored visible blocker on screen defeats a still-spinning
        // `osc_title_working`, while stale `whole_recent` approval prose in scrollback cannot.
        let live_blocker = screen_only.visible_blocker
            && screen_only
                .matched_region
                .is_some_and(Region::is_live_anchored);
        let raw = if live_blocker || self.screen_state == TabAgentStatus::Blocked {
            screen_only
        } else {
            full
        };

        if raw.skip_state_update {
            if matches!(
                self.screen_state,
                TabAgentStatus::Working | TabAgentStatus::Blocked
            ) {
                self.visible_idle_since = None;
            }
            return;
        }

        match raw.state {
            ManifestState::Working => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.visible_idle_since = None;
                self.last_bottom_error = false;
                self.has_worked_in_turn = true;
                self.agent_prompt_summary = None;
                self.screen_state = TabAgentStatus::Working;
                self.presentation.on_active_signal();
            }
            ManifestState::Blocked => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.visible_idle_since = None;
                self.last_bottom_error = false;
                self.screen_state = TabAgentStatus::Blocked;
                self.presentation.on_active_signal();
                if self.include_prompt_summary {
                    let lines = preprocessed.collect_lines();
                    let refs: Vec<&str> = lines.items.iter().map(|l| l.text).collect();
                    self.agent_prompt_summary =
                        prompt_summary::extract_prompt_summary(&refs, ctx.screen_cols());
                }
            }
            ManifestState::Idle | ManifestState::Unknown => {
                self.agent_prompt_summary = None;
                if dorat_rules::detect_active_bottom_error_preprocessed(app, &preprocessed) {
                    self.visible_idle_since = None;
                    if !self.last_bottom_error {
                        self.last_bottom_error = true;
                        self.screen_state = TabAgentStatus::Idle;
                        self.presentation.on_terminal_signal(TabAgentStatus::Error);
                        self.sync_agent_event(now, true);
                    }
                    return;
                }
                self.last_bottom_error = false;

                let visible_idle = raw.visible_idle
                    || dorat_rules::supplement_visible_idle_preprocessed(
                        app,
                        &preprocessed,
                        &self.osc_progress,
                        &raw,
                    );

                match self.screen_state {
                    TabAgentStatus::Working => {
                        if !visible_idle {
                            self.visible_idle_since = None;
                            return;
                        }
                        match self.visible_idle_since {
                            None => {
                                self.visible_idle_since = Some(now);
                            }
                            Some(first_seen) => {
                                if now.saturating_duration_since(first_seen) >= VISIBLE_IDLE_DEBOUNCE
                                {
                                    self.visible_idle_since = None;
                                    self.screen_state = TabAgentStatus::Idle;
                                    if self.has_worked_in_turn {
                                        self.presentation.on_terminal_signal(TabAgentStatus::Done);
                                        self.sync_agent_event(now, true);
                                    }
                                }
                            }
                        }
                    }
                    TabAgentStatus::Blocked => {
                        if !self.has_worked_in_turn {
                            self.visible_idle_since = None;
                            self.screen_state = TabAgentStatus::Idle;
                        } else if !visible_idle {
                            self.visible_idle_since = None;
                            self.screen_state = TabAgentStatus::Working;
                        } else {
                            match self.visible_idle_since {
                                None => {
                                    self.visible_idle_since = Some(now);
                                }
                                Some(first_seen) => {
                                    if now.saturating_duration_since(first_seen)
                                        >= VISIBLE_IDLE_DEBOUNCE
                                    {
                                        self.visible_idle_since = None;
                                        self.screen_state = TabAgentStatus::Idle;
                                        self.presentation.on_terminal_signal(TabAgentStatus::Done);
                                        self.sync_agent_event(now, true);
                                    }
                                }
                            }
                        }
                    }
                    TabAgentStatus::None
                    | TabAgentStatus::Idle
                    | TabAgentStatus::Done
                    | TabAgentStatus::Error => {
                        self.visible_idle_since = None;
                        self.screen_state = TabAgentStatus::Idle;
                    }
                }
            }
        }
    }

    fn maybe_scan_tasks(&mut self, ctx: &impl EvalContextLike, force_confirm: bool) {
        if self.agent.is_some() || self.is_osc_active() || !self.task_config.enabled {
            self.pending_task_rescan = false;
            return;
        }
        let now = ctx.now();
        let throttle_ok = self
            .last_task_scan
            .is_none_or(|t| now.saturating_duration_since(t) >= SCREEN_SCAN_INTERVAL);
        if !throttle_ok && !force_confirm {
            return;
        }

        self.pending_task_rescan = false;
        self.last_task_scan = Some(now);

        let Some(screen) = ctx.read_screen() else {
            return;
        };
        let preprocessed = PreprocessedScreen::from_raw(&screen, ctx.is_alt_screen());
        self.task_tracker.observe_screen(
            &preprocessed,
            &self.task_config,
            ctx.is_focused(),
            now,
            &mut self.next_event_id,
        );
    }
}

fn format_osc_progress(state: ProgressReportState, progress: Option<u8>) -> String {
    match state {
        ProgressReportState::Remove => "4;0".to_string(),
        ProgressReportState::Set => match progress {
            Some(p) => format!("4;1;{p}"),
            None => "4;1".to_string(),
        },
        ProgressReportState::Error => match progress {
            Some(p) => format!("4;2;{p}"),
            None => "4;2".to_string(),
        },
        ProgressReportState::Indeterminate => "4;3".to_string(),
        ProgressReportState::Pause => match progress {
            Some(p) => format!("4;4;{p}"),
            None => "4;4".to_string(),
        },
    }
}

fn title_starts_with_claude_glyph(title: &str) -> bool {
    title.starts_with("✳ ") || title.starts_with("✻ ")
}

fn title_starts_with_spinner_space(title: &str) -> bool {
    let mut chars = title.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let is_spinner = matches!(first, '\u{2800}'..='\u{28FF}' | '\u{25D0}'..='\u{25D3}');
    is_spinner && chars.next() == Some(' ')
}

fn title_has_codex_spinner(title: &str) -> bool {
    const CODEX_SPINNERS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    for (idx, ch) in title.char_indices() {
        if CODEX_SPINNERS.contains(&ch) {
            let prev_ok = idx == 0 || title[..idx].ends_with(' ');
            let after = &title[idx + ch.len_utf8()..];
            let next_ok = after.is_empty() || after.starts_with(' ');
            if prev_ok && next_ok {
                return true;
            }
        }
    }
    false
}

fn title_has_any_braille_spinner(title: &str) -> bool {
    title.chars().any(|c| matches!(c, '\u{2800}'..='\u{28FF}'))
}

/// Disambiguates Oh My Pi (`π!`, `π>`, `π:`, `π⠋`, with optional whitespace after `π`)
/// from Pi Agent (`π - ...`).
fn title_is_omp(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('π') else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(first) = rest.chars().next() else {
        return false;
    };
    matches!(first, '!' | '>' | ':' | '\u{2800}'..='\u{28FF}')
}

/// Returns `true` when `title` carries an unmistakable agent-owned signature
/// (`✳ ` / `✻ ` / Braille or half-circle spinner / `Action Required` / Oh My Pi `π!`/`π>`/`π:`/`π⠋`).
fn title_has_agent_signature(title: &str) -> bool {
    title_starts_with_claude_glyph(title)
        || title_starts_with_spinner_space(title)
        || title_has_codex_spinner(title)
        || contains_ascii_ci_bytes(title, "action required")
        || title_is_omp(title.trim())
}

/// Priority-2 window-title identification (for SSH / remote containers / Windows `node.exe`).
/// Must NEVER be called when local foreground process is confirmed to be `is_shell == true`.
fn detect_agent_from_title(title: &str) -> Option<AgentApp> {
    if title.is_empty() {
        return None;
    }
    if title_starts_with_claude_glyph(title) {
        return Some(AgentApp::ClaudeCode);
    }
    if contains_ascii_ci_bytes(title, "codex")
        || (title_has_any_braille_spinner(title)
            && contains_ascii_ci_bytes(title, "action required"))
    {
        return Some(AgentApp::Codex);
    }
    let trimmed = title.trim();
    if trimmed.eq_ignore_ascii_case("agy") || contains_ascii_ci_bytes(trimmed, "antigravity") {
        return Some(AgentApp::Antigravity);
    }
    if contains_ascii_ci_bytes(trimmed, "opencode") {
        return Some(AgentApp::OpenCode);
    }
    // Check Oh My Pi (`π!`, `π>`, `π:`, `π⠋`, `oh-my-pi`) BEFORE Pi Agent (`π - ...`).
    if title_is_omp(trimmed)
        || trimmed.eq_ignore_ascii_case("omp")
        || contains_ascii_ci_bytes(trimmed, "oh-my-pi")
    {
        return Some(AgentApp::Omp);
    }
    if trimmed.eq_ignore_ascii_case("pi")
        || trimmed.starts_with("π ")
        || trimmed.starts_with("π -")
        || trimmed.starts_with("pi - ")
        || trimmed.starts_with("pi: ")
        || contains_ascii_ci_bytes(trimmed, "pi-coding-agent")
        || contains_ascii_ci_bytes(trimmed, "piagent")
    {
        return Some(AgentApp::PiAgent);
    }
    if trimmed.eq_ignore_ascii_case("dsh")
        || contains_ascii_ci_bytes(trimmed, "dsh-tui")
        || contains_ascii_ci_bytes(trimmed, "deepseek-harness")
        || title.contains('🐋')
    {
        return Some(AgentApp::Dsh);
    }
    if trimmed.eq_ignore_ascii_case("cursor")
        || contains_ascii_ci_bytes(trimmed, "cursor-agent")
        || contains_ascii_ci_bytes(trimmed, "cursor agent")
        || contains_ascii_ci_bytes(trimmed, "cursor cli")
    {
        return Some(AgentApp::Cursor);
    }
    if contains_ascii_ci_bytes(trimmed, "copilot") || trimmed.eq_ignore_ascii_case("ghcs") {
        return Some(AgentApp::Copilot);
    }
    None
}

fn title_keeps_agent(app: AgentApp, title: &str) -> bool {
    match app {
        AgentApp::ClaudeCode => {
            title_starts_with_claude_glyph(title) || title_starts_with_spinner_space(title)
        }
        AgentApp::Codex => {
            detect_agent_from_title(title) == Some(AgentApp::Codex)
                || title_has_codex_spinner(title)
                || contains_ascii_ci_bytes(title, "action required")
        }
        AgentApp::Antigravity
        | AgentApp::OpenCode
        | AgentApp::PiAgent
        | AgentApp::Dsh
        | AgentApp::Cursor
        | AgentApp::Copilot
        | AgentApp::Omp => detect_agent_from_title(title) == Some(app),
    }
}

/// Re-export [`TASK_CONFIRM_DELAY`] for convenience when wiring watchdogs or tests.
pub const TASK_CONFIRM_WATCHDOG_DELAY: Duration = TASK_CONFIRM_DELAY;
