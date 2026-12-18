pub mod dorat_rules;
pub mod manifest;
pub mod osc7501;
pub mod runtime;

use std::time::{Duration, Instant};

use dorat_core::workspace::{PaneRuntimeStatus, TabAgentStatus};
use dorat_pty::ForegroundProcessInfo;
use dorat_vt::{
    ProgramStatusReport, ProgramStatusState, ProgressReportState, SemanticPromptEvent,
    SemanticPromptKind, SemanticPromptPromptKind,
};

use self::manifest::{ManifestInput, ManifestState, contains_ascii_ci_bytes};
use self::osc7501::ProgramStatusStore;
use self::runtime::PaneRuntimeTracker;

/// Minimum interval between foreground-process / title identity refreshes (~1 Hz).
pub const IDENTITY_POLL_INTERVAL: Duration = Duration::from_millis(1000);
/// Minimum interval between active-screen manifest evaluations (trailing edge guarantees last frame).
pub const SCREEN_SCAN_INTERVAL: Duration = Duration::from_millis(120);
/// Stability window required before `Working -> Done` commits on consecutive `visible_idle` samples.
pub const VISIBLE_IDLE_DEBOUNCE: Duration = Duration::from_millis(450);
/// Number of consecutive ~1 Hz identity misses before releasing a title-identified agent.
const TITLE_RELEASE_MISS_TICKS: u8 = 3;

/// Terminal coding agents with built-in screen-detection manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentApp {
    Codex,
    ClaudeCode,
    Antigravity,
    OpenCode,
    PiAgent,
    Dsh,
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
            _ if stem.starts_with("codex-") => Some(Self::Codex),
            _ if stem.starts_with("claude-") => Some(Self::ClaudeCode),
            _ if stem.starts_with("opencode-") => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// Predicate suitable for `PtyHandle::foreground_process`.
    pub fn recognizes_process_name(raw: &str) -> bool {
        Self::from_process_name(raw).is_some()
    }
}

/// Type alias for the lazy foreground-process probe callback used by [`EvalContext`].
pub type ForegroundProcessProbe<'a> =
    &'a dyn Fn(&dyn Fn(&str) -> bool) -> Option<ForegroundProcessInfo>;

/// Evaluation inputs supplied by `TabSession` or unit tests.
pub struct EvalContext<'a> {
    pub now: Instant,
    /// `true` when at least one focused client is currently viewing this tab.
    pub is_focused: bool,
    /// Lazy foreground process probe (`None` if unavailable or PTY exited).
    pub probe_foreground: ForegroundProcessProbe<'a>,
    /// Lazy plain-text snapshot of the live active screen (`GHOSTTY_POINT_TAG_ACTIVE`).
    pub read_screen: &'a dyn Fn() -> Option<String>,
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

/// Authoritative per-tab agent status state machine combining:
/// 1. Authoritative `OSC 7501` [`ProgramStatusStore`];
/// 2. Foreground-process + title-ownership + `herdr` v3 manifest + `dorat_rules` fallback;
/// 3. Option A [`PresentationState`] unread latch and dismissal semantics.
#[derive(Debug, Default)]
pub struct TabAgentStatusTracker {
    osc_store: ProgramStatusStore,
    presentation: PresentationState,
    runtime: PaneRuntimeTracker,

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
    identity: IdentitySource,
    title_miss_ticks: u8,
    screen_state: TabAgentStatus,
    has_worked_in_turn: bool,
    had_agent_in_turn: bool,
    program_exited_to_shell: bool,
    root_pty_exited_abnormal: bool,
    last_bottom_error: bool,

    // Throttle & debounce bookkeeping.
    last_identity_check: Option<Instant>,
    pending_identity_check: bool,
    last_screen_scan: Option<Instant>,
    pending_screen_rescan: bool,
    visible_idle_since: Option<Instant>,
}

impl TabAgentStatusTracker {
    pub fn new() -> Self {
        Self::default()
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

    pub fn set_high_output_threshold(&mut self, threshold_bytes_per_sec: u64) {
        self.runtime.set_high_output_threshold(threshold_bytes_per_sec);
    }

    pub fn runtime_status(&mut self, now: Instant) -> PaneRuntimeStatus {
        self.runtime.snapshot(now)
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
    /// Matches WispTerm's `program_status.zig` + `screen_detect.zig`:
    /// - All records (root `id == ""` and scoped `:id=...` such as Codex turn/dialog records)
    ///   participate in priority selection (`Error > Blocked > Working > Done > Idle`).
    /// - Clearing the last active record immediately re-enables screen-manifest fallback
    ///   (`pending_screen_rescan = true`) if an agent is still running in the foreground.
    pub fn on_program_status(
        &mut self,
        report: ProgramStatusReport,
        ctx: &EvalContext<'_>,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let is_root = report.id.is_empty();
        let state = report.state;
        let report_app = AgentApp::from_process_name(&report.app);
        self.osc_store.apply(report);

        if state == ProgramStatusState::Clear {
            if self.osc_store.is_empty() {
                if is_root {
                    // Empty-id Clear (including RIS) clears all OSC records and stale latches,
                    // then falls back to screen detection ONLY if a real local agent process
                    // is still running in the foreground (matching WispTerm `screen_detect.zig`).
                    // For remote/wrapper sessions (`identity != Process`), also clear the
                    // OSC-seeded/title-inferred agent and suppress any stale OSC 0 title left
                    // behind by the exiting agent.
                    self.presentation.clear_all();
                    self.program_exited_to_shell = false;
                    self.has_worked_in_turn = false;
                    self.visible_idle_since = None;
                    self.last_bottom_error = false;
                    self.osc_progress.clear();
                    self.screen_state = TabAgentStatus::None;
                    if self.identity != IdentitySource::Process {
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
                return self.status();
            }
            // Remaining OSC records still active; refresh presentation from new primary.
            if let Some(primary) = self.osc_store.primary_state() {
                match primary {
                    ProgramStatusState::Working | ProgramStatusState::Blocked => {
                        self.presentation.on_active_signal();
                    }
                    ProgramStatusState::Done => {
                        self.presentation.on_terminal_signal(TabAgentStatus::Done);
                    }
                    ProgramStatusState::Error => {
                        self.presentation.on_terminal_signal(TabAgentStatus::Error);
                    }
                    ProgramStatusState::Idle | ProgramStatusState::Clear => {}
                }
            }
            return self.status();
        }

        // Seed known agent identity from OSC 7501 `app=` as `IdentitySource::Osc` (never
        // `IdentitySource::Process`, which is reserved for direct local OS process detection)
        // so root `state=clear` and idle screen-liveness checks release cleanly over SSH/tmux.
        self.suppressed_stale_title = None;
        if let Some(app) = report_app
            .or_else(|| self.osc_store.primary_app().and_then(AgentApp::from_process_name))
            && self.agent.is_none()
        {
            self.agent = Some(app);
            self.identity = IdentitySource::Osc;
            self.title_miss_ticks = 0;
        }

        // Authoritative report received from a live program.
        self.program_exited_to_shell = false;
        self.had_agent_in_turn = true;
        self.visible_idle_since = None;
        self.pending_screen_rescan = false;
        self.pending_identity_check = false;
        // Anchor identity throttle to `now` so a same-chunk `note_pty_output` does not
        // immediately probe the shell and discard a freshly emitted OSC 7501 status.
        self.last_identity_check = Some(ctx.now);

        let effective = self.osc_store.primary_state().unwrap_or(state);
        match effective {
            ProgramStatusState::Working => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.has_worked_in_turn = true;
                self.presentation.on_active_signal();
            }
            ProgramStatusState::Blocked => {
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.presentation.on_active_signal();
            }
            ProgramStatusState::Done => {
                self.presentation.on_terminal_signal(TabAgentStatus::Done);
            }
            ProgramStatusState::Error => {
                self.presentation.on_terminal_signal(TabAgentStatus::Error);
            }
            ProgramStatusState::Idle => {
                // Preserve any latched unread Done/Error (Review Focus #2: `working -> done -> idle`).
                if self.presentation.latched.is_none() {
                    self.presentation.osc_dismissed = false;
                }
            }
            ProgramStatusState::Clear => {}
        }

        self.status()
    }

    /// Handles passive `OSC 133` (`TerminalEvent::SemanticPrompt`) events.
    pub fn on_semantic_prompt(
        &mut self,
        ev: SemanticPromptEvent,
        ctx: &EvalContext<'_>,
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
                // New command starting in foreground dismisses any displayed Done/Error.
                if ctx.is_focused && self.presentation.latched.is_some() {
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
                if let Some(code) = ev.exit_code {
                    if code != 0 {
                        if agent_was_active {
                            self.handle_returned_to_shell();
                            self.presentation.on_terminal_signal(TabAgentStatus::Error);
                        }
                    } else if agent_was_active {
                        // Clean exit 0: drop transient running states without raising an error.
                        self.handle_returned_to_shell();
                    }
                }
            }
            SemanticPromptKind::InputStart => {}
        }

        self.status()
    }

    /// Handles `OSC 9;4` (`TerminalEvent::ProgressReport`) updates for manifests such as `claude.toml`.
    pub fn on_progress_report(
        &mut self,
        state: ProgressReportState,
        progress: Option<u8>,
        ctx: &EvalContext<'_>,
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
        self.status()
    }

    /// Records the raw `TerminalEvent::TitleChanged` value (BEFORE any `TabMeta.title` CWD fallback).
    pub fn on_title_changed(&mut self, raw_title: &str, ctx: &EvalContext<'_>) -> TabAgentStatus {
        self.raw_osc_title.clear();
        self.raw_osc_title.push_str(raw_title);
        // Any freshly emitted OSC 0/2 sequence lifts stale-title suppression (including when
        // a newly launched agent over SSH sets the exact same title string as a prior run).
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

        if self.agent.is_none() {
            // Only probe foreground process immediately if the title itself looks like an agent
            // (respecting Carbon Audit #4c: `is_shell == true` will suppress title fallback).
            if detect_agent_from_title(&self.raw_osc_title).is_some() {
                self.refresh_identity(ctx, false);
            }
        }

        if self.agent.is_some() {
            self.pending_screen_rescan = true;
            self.maybe_classify_screen(ctx);
        }

        self.status()
    }

    /// Called on every non-empty PTY output chunk (independent of whether `TerminalEvent`s fired).
    pub fn note_pty_output(&mut self, ctx: &EvalContext<'_>) -> TabAgentStatus {
        self.note_pty_output_bytes(0, ctx)
    }

    /// Called on every non-empty PTY output chunk with its raw byte length.
    pub fn note_pty_output_bytes(
        &mut self,
        byte_len: usize,
        ctx: &EvalContext<'_>,
    ) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        self.runtime.record_pty_output(ctx.now, byte_len);

        let identity_due = self.identity_refresh_due(ctx.now);

        if self.is_osc_active() {
            if !self.program_exited_to_shell && identity_due {
                self.refresh_identity(ctx, true);
            }
            return self.status();
        }

        if identity_due {
            self.refresh_identity(ctx, true);
        } else if self.agent.is_none() && self.last_identity_check != Some(ctx.now) {
            // Schedule a single one-shot identity check when the throttle window expires so an
            // agent launched right after shell output is detected even if it falls silent.
            self.pending_identity_check = true;
        }

        if self.agent.is_some() {
            self.pending_screen_rescan = true;
            self.maybe_classify_screen(ctx);
        }

        self.status()
    }

    /// Invoked by the demand-only per-tab watchdog when [`TrackerTimerHint::After`] elapses.
    pub fn on_timer_tick(&mut self, ctx: &EvalContext<'_>) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }

        let osc_active = self.is_osc_active();
        let wants_identity = self.agent.is_some()
            || (osc_active && !self.program_exited_to_shell)
            || self.pending_identity_check
            || self.runtime.shell_state() == dorat_core::workspace::ShellState::Running;
        if wants_identity && self.identity_refresh_due(ctx.now) {
            self.refresh_identity(ctx, true);
        }

        if !self.is_osc_active() && self.agent.is_some() {
            let debounce_due = self
                .visible_idle_since
                .is_some_and(|t| ctx.now.saturating_duration_since(t) >= VISIBLE_IDLE_DEBOUNCE);
            if self.pending_screen_rescan || debounce_due {
                self.maybe_classify_screen(ctx);
            }
        }

        self.status()
    }

    /// Handles tab focus / attach transitions (Option A background unread dismissal).
    pub fn on_focus_changed(
        &mut self,
        now_focused: bool,
        ctx: &EvalContext<'_>,
    ) -> TabAgentStatus {
        let became_focused = !self.was_focused && now_focused;
        self.was_focused = now_focused;

        if self.root_pty_exited_abnormal {
            return self.status();
        }

        if became_focused {
            // Probe foreground process before dismissing so a program that already returned
            // to shell cleanly releases `osc_active` and drops directly to `None`.
            if self.is_osc_active()
                || self.agent.is_some()
                || self.presentation.latched.is_some()
                || self.identity_refresh_due(ctx.now)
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

        self.status()
    }

    /// Handles `WireFrame::PtyInput` (Option A foreground dismissal on real user input).
    pub fn on_pty_input(&mut self, data: &[u8], ctx: &EvalContext<'_>) -> TabAgentStatus {
        if self.root_pty_exited_abnormal {
            return self.status();
        }
        if !is_real_user_pty_input(data) {
            return self.status();
        }

        if ctx.is_focused && self.presentation.latched.is_some() {
            if self.is_osc_active() || self.agent.is_some() {
                self.refresh_identity(ctx, false);
            }
            self.dismiss_latched();
        }

        self.status()
    }

    /// Handles root PTY process exit (`is_clean_zero == false` corresponds to `ExitedAbnormal`).
    pub fn on_root_pty_exit(
        &mut self,
        is_clean_zero: bool,
        _ctx: &EvalContext<'_>,
    ) -> TabAgentStatus {
        self.osc_store.clear_all();
        self.clear_screen_agent_state();
        self.pending_identity_check = false;
        self.had_agent_in_turn = false;
        self.has_worked_in_turn = false;
        self.program_exited_to_shell = true;
        self.presentation.clear_all();

        self.runtime.on_root_pty_exit();
        self.root_pty_exited_abnormal = !is_clean_zero;
        self.status()
    }

    /// Resets all tracker state on `RestartTab`.
    pub fn on_restart_tab(&mut self) -> TabAgentStatus {
        let was_focused = self.was_focused;
        let threshold = self.runtime.high_output_threshold();
        *self = Self::default();
        self.was_focused = was_focused;
        self.runtime.set_high_output_threshold(threshold);
        self.status()
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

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
                // Program already returned to shell -> drop remaining records & release osc_active.
                self.osc_store.clear_all();
                self.presentation.osc_dismissed = false;
            } else if matches!(
                self.osc_store.primary_state(),
                Some(ProgramStatusState::Done | ProgramStatusState::Error)
            ) {
                // Program still running with Done/Error -> keep osc_active, project Idle.
                self.presentation.osc_dismissed = true;
            }
        }
    }

    fn handle_returned_to_shell(&mut self) {
        self.program_exited_to_shell = true;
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
    }

    fn refresh_identity(&mut self, ctx: &EvalContext<'_>, allow_title_miss_increment: bool) {
        self.last_identity_check = Some(ctx.now);
        self.pending_identity_check = false;

        let fg = (ctx.probe_foreground)(&AgentApp::recognizes_process_name);
        self.runtime.update_foreground(fg.as_ref());

        if let Some(ref info) = fg {
            if info.is_shell {
                self.handle_returned_to_shell();
                // Carbon Audit #4c: NEVER run Priority-2 title fallback when local PTY
                // foreground process is confirmed to be the root shell (`cd ~/codex`).
                return;
            }

            let proc_app = AgentApp::from_process_name(&info.name).or_else(|| {
                info.script_hint
                    .as_deref()
                    .and_then(AgentApp::from_process_name)
            });

            if let Some(app) = proc_app {
                self.program_exited_to_shell = false;
                self.had_agent_in_turn = true;
                self.suppressed_stale_title = None;
                self.title_miss_ticks = 0;
                if self.agent != Some(app) || self.identity != IdentitySource::Process {
                    let switching_app = self.agent != Some(app);
                    if switching_app {
                        // Review Focus #1: snapshot existing pre-agent shell title so stale
                        // shell titles are masked as "" until the agent itself updates title.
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

        // Foreground process is either unavailable (`None`, e.g. unsupported OS) or a non-shell
        // wrapper/transport (`ssh`, `limactl`, `tmux`, local subshell `bash`/`zsh`, or a child).
        if let Some(cur_app) = self.agent {
            if self.status() == TabAgentStatus::Idle {
                // Local OS did not confirm `cur_app` is still in the foreground, and the tab is
                // currently projecting `Idle` (bubbling). Verify live screen TUI presence on
                // ~1 Hz identity ticks so exiting an agent over SSH/tmux/subshell without an
                // OSC 0 reset, OSC 133 prompt, or OSC 7501 Clear cleanly stops bubbling.
                if allow_title_miss_increment {
                    let live_ui = (ctx.read_screen)()
                        .is_none_or(|screen| dorat_rules::screen_shows_live_agent_ui(cur_app, &screen));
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

            if self.is_osc_active() {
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
            // While `Working` / `Blocked` / unread `Done` / `Error`, keep `IdentitySource::Process`
            // intact if a non-shell child (such as `git` or `cargo`) briefly holds the TTY.
            return;
        }

        if self.is_osc_active() {
            return;
        }

        // Priority-2 title fallback (only reachable when foreground is NOT confirmed to be shell).
        if let Some(app) = detect_agent_from_title(&self.raw_osc_title) {
            let title_suppressed = self
                .suppressed_stale_title
                .as_deref()
                .is_some_and(|stale| stale == self.raw_osc_title);
            if title_suppressed {
                // Only lift stale-title suppression without a fresh OSC 0 if live TUI for `app`
                // actually reappeared on the active screen (e.g. quiet relaunch over SSH).
                let live_ui = (ctx.read_screen)()
                    .is_some_and(|screen| dorat_rules::screen_shows_live_agent_ui(app, &screen));
                if !live_ui {
                    return;
                }
                self.suppressed_stale_title = None;
            }
            self.program_exited_to_shell = false;
            self.had_agent_in_turn = true;
            self.agent = Some(app);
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

    fn maybe_classify_screen(&mut self, ctx: &EvalContext<'_>) {
        let Some(app) = self.agent else {
            return;
        };
        if self.is_osc_active() {
            return;
        }

        let debounce_due = self
            .visible_idle_since
            .is_some_and(|t| ctx.now.saturating_duration_since(t) >= VISIBLE_IDLE_DEBOUNCE);
        let throttle_ok = self
            .last_screen_scan
            .is_none_or(|t| ctx.now.saturating_duration_since(t) >= SCREEN_SCAN_INTERVAL);

        if !throttle_ok && !debounce_due {
            // Keep `pending_screen_rescan = true` so the trailing-edge watchdog finishes it.
            return;
        }

        self.pending_screen_rescan = false;
        self.last_screen_scan = Some(ctx.now);

        let Some(screen) = (ctx.read_screen)() else {
            return;
        };

        let osc_title = self.effective_osc_title().to_string();
        let input = ManifestInput {
            screen: &screen,
            osc_title: &osc_title,
            osc_progress: &self.osc_progress,
        };
        let Ok(raw) = manifest::detect(app, input) else {
            return;
        };

        if raw.skip_state_update {
            // Transcript viewer / model picker overlay: preserve previous state untouched.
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
                self.screen_state = TabAgentStatus::Working;
                self.presentation.on_active_signal();
            }
            ManifestState::Blocked => {
                // Zero debounce for Blocked so authorization prompts appear immediately.
                if self.osc_progress.starts_with("4;0") {
                    self.osc_progress.clear();
                }
                self.visible_idle_since = None;
                self.last_bottom_error = false;
                self.screen_state = TabAgentStatus::Blocked;
                self.presentation.on_active_signal();
            }
            ManifestState::Idle | ManifestState::Unknown => {
                // Check high-precision active-bottom fatal error end-states (zero debounce,
                // edge-triggered so dismissing an error doesn't immediately re-latch on static text).
                if dorat_rules::detect_active_bottom_error(app, &screen) {
                    self.visible_idle_since = None;
                    if !self.last_bottom_error {
                        self.last_bottom_error = true;
                        self.screen_state = TabAgentStatus::Idle;
                        self.presentation.on_terminal_signal(TabAgentStatus::Error);
                    }
                    return;
                }
                self.last_bottom_error = false;

                let visible_idle = raw.visible_idle
                    || dorat_rules::supplement_visible_idle(app, &screen, &self.osc_progress, &raw);

                match self.screen_state {
                    TabAgentStatus::Working => {
                        if !visible_idle {
                            // Anti-false-positive #2: silence during work (fallback idle with
                            // `visible_idle == false`) stays Working indefinitely — no timeout!
                            self.visible_idle_since = None;
                            return;
                        }
                        match self.visible_idle_since {
                            None => {
                                // First visible_idle observation: start 450ms stability window.
                                self.visible_idle_since = Some(ctx.now);
                            }
                            Some(first_seen) => {
                                if ctx.now.saturating_duration_since(first_seen)
                                    >= VISIBLE_IDLE_DEBOUNCE
                                {
                                    // 2nd+ consecutive visible_idle after >= 450ms: commit transition.
                                    self.visible_idle_since = None;
                                    self.screen_state = TabAgentStatus::Idle;
                                    if self.has_worked_in_turn {
                                        self.presentation.on_terminal_signal(TabAgentStatus::Done);
                                    }
                                }
                            }
                        }
                    }
                    TabAgentStatus::Blocked => {
                        if !self.has_worked_in_turn {
                            // Startup trust/update prompt dismissed before any work started.
                            self.visible_idle_since = None;
                            self.screen_state = TabAgentStatus::Idle;
                        } else if !visible_idle {
                            // Approved mid-turn command running silently (`!visible_idle`):
                            // resume Working instead of flashing sleep `zzz`.
                            self.visible_idle_since = None;
                            self.screen_state = TabAgentStatus::Working;
                        } else {
                            // Approved mid-turn prompt settled straight to visible idle within
                            // one scan window: apply the same 450ms debounce before committing Done.
                            match self.visible_idle_since {
                                None => {
                                    self.visible_idle_since = Some(ctx.now);
                                }
                                Some(first_seen) => {
                                    if ctx.now.saturating_duration_since(first_seen)
                                        >= VISIBLE_IDLE_DEBOUNCE
                                    {
                                        self.visible_idle_since = None;
                                        self.screen_state = TabAgentStatus::Idle;
                                        self.presentation.on_terminal_signal(TabAgentStatus::Done);
                                    }
                                }
                            }
                        }
                    }
                    TabAgentStatus::None
                    | TabAgentStatus::Idle
                    | TabAgentStatus::Done
                    | TabAgentStatus::Error => {
                        // Anti-false-positive #1: fresh idle agent before any Working stays Idle.
                        self.visible_idle_since = None;
                        self.screen_state = TabAgentStatus::Idle;
                    }
                }
            }
        }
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

/// Returns `true` when `title` carries an unmistakable agent-owned signature
/// (`✳ ` / `✻ ` / Braille or half-circle spinner / `Action Required`).
fn title_has_agent_signature(title: &str) -> bool {
    title_starts_with_claude_glyph(title)
        || title_starts_with_spinner_space(title)
        || title_has_codex_spinner(title)
        || contains_ascii_ci_bytes(title, "action required")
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
        AgentApp::Antigravity | AgentApp::OpenCode | AgentApp::PiAgent | AgentApp::Dsh => {
            detect_agent_from_title(title) == Some(app)
        }
    }
}
