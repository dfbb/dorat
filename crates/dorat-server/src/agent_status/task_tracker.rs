use std::time::{Duration, Instant};

use dorat_core::config::{TaskDetectionConfig, TaskFamily};
use dorat_core::workspace::{TabAgentStatus, TaskState};

use super::manifest::{PreprocessedScreen, is_blank};
use super::notifications::{AttentionCategory, SemanticAttentionEvent};
use super::prompt_summary::extract_task_prompt_summary;
use super::task_manifests::{
    TaskClassification, TaskEntry, TaskRuleState, bundled_task_manifest,
};

/// Trailing watchdog rescan delay for confirming silent interactive prompts (2-scan persistence)
/// and decaying no-match streaks.
pub const TASK_CONFIRM_DELAY: Duration = Duration::from_millis(300);

/// Consecutive no-match scans required to silently clear an active task identity.
const NO_MATCH_CLEAR_STREAK: u8 = 3;

/// Externally visible task status projected onto `PaneRuntimeStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub state: TaskState,
    pub name: Option<String>,
    pub progress: Option<String>,
}

/// Per-pane state machine for non-agent long-running tasks and interactive CLI prompts.
///
/// Key invariants:
/// - Strictly mutually exclusive with Coding Agents (caller resets this tracker when any
///   agent is adopted and skips scanning while an agent is active).
/// - Prompts require two consecutive scans showing the exact same bottom non-empty line,
///   with `timer_hint()` requesting a 300ms trailing-edge watchdog for silent waiting prompts.
/// - Interactive prompts overlaid on an active build/test/infra/transfer task preserve the
///   held task's display name (e.g. `"Cargo"`).
/// - `alt_screen_is_agent_owned()` suppresses new task adoption (avoiding false hits in `vim`
///   or `less`) while still allowing detection inside `tmux`/`zellij` (`had_multiplexer_chrome`).
/// - OSC 133 `CommandEnd` exit codes finalize an active task authoritatively and immediately.
#[derive(Debug, Default)]
pub struct TaskAttentionTracker {
    task_id: Option<String>,
    display_name: Option<String>,
    family: Option<TaskFamily>,

    finished_task_id: Option<String>,
    finished_display_name: Option<String>,
    finished_family: Option<TaskFamily>,

    stable_state: TaskState,
    no_match_streak: u8,
    last_prompt_line: Option<String>,
    pending_prompt_confirmation: bool,
    prompt_summary: Option<String>,

    working_since: Option<Instant>,
    finished_at: Option<Instant>,
    exit_code: Option<i32>,
    last_duration: Option<Duration>,
    done_unseen: bool,
    failed_unseen: bool,
    progress_text: Option<String>,

    screen_event: Option<SemanticAttentionEvent>,
    completion_event: Option<SemanticAttentionEvent>,
}

impl TaskAttentionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.task_id.is_some()
    }

    pub fn has_unseen_completion(&self) -> bool {
        self.done_unseen || self.failed_unseen
    }

    pub fn prompt_summary(&self) -> Option<&str> {
        self.prompt_summary.as_deref()
    }

    pub fn last_duration(&self) -> Option<Duration> {
        self.last_duration
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    pub fn display_name(&self) -> Option<&str> {
        if self.is_active() {
            self.display_name.as_deref()
        } else if self.has_unseen_completion() {
            self.finished_display_name.as_deref()
        } else {
            None
        }
    }

    /// Returns a 300ms follow-up delay ONLY when waiting to confirm a silent prompt or
    /// decaying an active task's no-match streak; returns `None` when idle (zero idle timers).
    pub fn timer_hint(&self) -> Option<Duration> {
        if self.pending_prompt_confirmation || (self.is_active() && self.no_match_streak > 0) {
            Some(TASK_CONFIRM_DELAY)
        } else {
            None
        }
    }

    /// Projects the current task state onto [`TaskSnapshot`] for `PaneRuntimeStatus`.
    pub fn snapshot(&self) -> TaskSnapshot {
        if self.is_active() && self.stable_state == TaskState::Blocked {
            return TaskSnapshot {
                state: TaskState::Blocked,
                name: self.display_name.clone(),
                progress: None,
            };
        }
        if self.failed_unseen {
            return TaskSnapshot {
                state: TaskState::Error,
                name: self
                    .finished_display_name
                    .clone()
                    .or_else(|| self.display_name.clone()),
                progress: None,
            };
        }
        if self.done_unseen {
            return TaskSnapshot {
                state: TaskState::Done,
                name: self
                    .finished_display_name
                    .clone()
                    .or_else(|| self.display_name.clone()),
                progress: None,
            };
        }
        if self.is_active() && self.stable_state == TaskState::Working {
            return TaskSnapshot {
                state: TaskState::Working,
                name: self.display_name.clone(),
                progress: self.progress_text.clone(),
            };
        }
        TaskSnapshot::default()
    }

    /// Returns the semantic attention event driving `NotificationRouter` for the `Task` category.
    pub fn semantic_event(&self) -> Option<SemanticAttentionEvent> {
        if self.is_active() && self.stable_state == TaskState::Blocked {
            return self.screen_event;
        }
        if self.has_unseen_completion() {
            return self.completion_event;
        }
        if self.is_active() {
            return self.screen_event;
        }
        None
    }

    /// Full reset dropping both live identity and unseen completions (used when a Coding Agent
    /// takes ownership of the pane, on root PTY exit/restart, or when task detection is disabled).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Consumes any unseen completion (`Done`/`Error`) when the user focuses or types in the tab.
    pub fn mark_seen(&mut self) {
        if !self.has_unseen_completion() {
            return;
        }
        self.done_unseen = false;
        self.failed_unseen = false;
        self.finished_task_id = None;
        self.finished_display_name = None;
        self.finished_family = None;
        self.completion_event = None;
    }

    /// Clears any live/provisional task state when returning to a root shell prompt, preserving
    /// any previously latched unseen completion (`Done`/`Error`).
    pub fn clear_active_on_shell_prompt(&mut self) {
        if !self.is_active() {
            return;
        }
        if self.has_unseen_completion() {
            self.task_id = None;
            self.display_name = None;
            self.family = None;
            self.stable_state = TaskState::None;
            self.no_match_streak = 0;
            self.last_prompt_line = None;
            self.pending_prompt_confirmation = false;
            self.prompt_summary = None;
            self.working_since = None;
            self.progress_text = None;
            self.screen_event = None;
        } else {
            self.clear_live_identity();
        }
    }

    /// Folds one preprocessed screen snapshot into the task state machine.
    /// Returns `true` when externally visible state changed.
    pub fn observe_screen(
        &mut self,
        screen: &PreprocessedScreen,
        cfg: &TaskDetectionConfig,
        is_focused: bool,
        now: Instant,
        next_event_id: &mut u64,
    ) -> bool {
        if !cfg.enabled {
            let had_anything = self.is_active() || self.has_unseen_completion();
            if had_anything {
                self.reset();
            }
            return had_anything;
        }

        if let Some(fam) = self.family
            && !cfg.is_family_enabled(fam)
        {
            self.reset();
            return true;
        }

        // Fullscreen TUI owning alt-screen (vim/less/htop, outside tmux/zellij): never adopt new
        // tasks; decay any previously held task.
        if screen.alt_screen_is_agent_owned() {
            return self.note_no_match();
        }

        let manifest = bundled_task_manifest();
        let bottom_line = last_non_empty_line(&screen.text).map(str::trim);

        // Step 1: Prompts overlay takes precedence so `[y/N]` / `sudo` / passphrase prompts
        // interrupting an active build/test still surface `Blocked` while preserving the held
        // task's display name (e.g. "Cargo").
        if cfg.is_family_enabled(TaskFamily::Prompts)
            && let Some((prompt_entry, cls)) = manifest.prompt_overlay(screen)
        {
            if !self.is_active() {
                self.adopt(prompt_entry);
            }
            return self.fold_observation(
                cls,
                bottom_line,
                None,
                is_focused,
                now,
                next_event_id,
            );
        }

        // If we had only provisionally adopted `prompt` awaiting 2-scan confirmation and the
        // prompt line already scrolled away, drop the uncommitted prompt immediately so a real
        // task on the screen can be identified without waiting 3 no-match scans.
        if self.task_id.as_deref() == Some("prompt") && self.stable_state == TaskState::None {
            self.clear_live_identity();
        }

        // Step 2: Classify an already-held task (including `Done`/`Failed` summaries).
        if let Some(id) = self.task_id.clone() {
            if let Some(entry) = manifest.task_by_id(&id)
                && let Some(cls) = manifest.classify_task(entry, screen)
            {
                let progress = manifest.extract_progress(entry, screen);
                return self.fold_observation(
                    cls,
                    bottom_line,
                    progress,
                    is_focused,
                    now,
                    next_event_id,
                );
            }
            return self.note_no_match();
        }

        // Step 3: Identify a new non-prompt task from `Working`/`Blocked` rules.
        if let Some((entry, cls)) = manifest.identify_task(screen, cfg) {
            self.adopt(entry);
            let progress = manifest.extract_progress(entry, screen);
            return self.fold_observation(
                cls,
                bottom_line,
                progress,
                is_focused,
                now,
                next_event_id,
            );
        }

        false
    }

    /// Authoritative OSC 133 `CommandEnd` fusion: immediately concludes any active task using
    /// the shell's reported exit code (`0` -> `Done`, non-zero -> `Error`).
    pub fn finalize_osc133(
        &mut self,
        exit_code: Option<i32>,
        is_focused: bool,
        now: Instant,
        next_event_id: &mut u64,
    ) -> bool {
        if !self.is_active() {
            return false;
        }
        if self.stable_state == TaskState::None {
            self.clear_active_on_shell_prompt();
            return false;
        }
        self.exit_code = exit_code;
        let failed = exit_code.unwrap_or(0) != 0;
        self.conclude_run(failed, is_focused, now, next_event_id)
    }

    fn adopt(&mut self, entry: &TaskEntry) {
        if self.task_id.as_deref() == Some(entry.id.as_str()) {
            return;
        }
        self.task_id = Some(entry.id.clone());
        self.display_name = Some(entry.display_name.clone());
        self.family = Some(entry.family);
        self.finished_task_id = None;
        self.finished_display_name = None;
        self.finished_family = None;
        self.stable_state = TaskState::None;
        self.no_match_streak = 0;
        self.last_prompt_line = None;
        self.pending_prompt_confirmation = false;
        self.prompt_summary = None;
        self.working_since = None;
        self.finished_at = None;
        self.exit_code = None;
        self.last_duration = None;
        self.done_unseen = false;
        self.failed_unseen = false;
        self.progress_text = None;
        self.screen_event = None;
        self.completion_event = None;
    }

    fn fold_observation(
        &mut self,
        cls: TaskClassification,
        bottom_line: Option<&str>,
        progress: Option<String>,
        is_focused: bool,
        now: Instant,
        next_event_id: &mut u64,
    ) -> bool {
        if !self.is_active() {
            return false;
        }
        self.no_match_streak = 0;

        let mut changed = false;
        if self.progress_text != progress {
            self.progress_text = progress;
            changed = true;
        }

        if cls.state == TaskRuleState::Blocked {
            let line = bottom_line.unwrap_or("").to_string();
            if self.last_prompt_line.as_deref() != Some(line.as_str()) {
                // First sighting (or line changed while scrolling): record and schedule a
                // 300ms trailing-edge watchdog scan before committing Blocked.
                self.last_prompt_line = Some(line);
                self.pending_prompt_confirmation = self.stable_state != TaskState::Blocked;
                return changed;
            }
            // Second consecutive scan with identical bottom line -> commit Blocked!
            self.pending_prompt_confirmation = false;
            self.prompt_summary = extract_task_prompt_summary(&line);
            if self.stable_state != TaskState::Blocked {
                self.stable_state = TaskState::Blocked;
                self.done_unseen = false;
                self.failed_unseen = false;
                self.completion_event = None;
                let id = alloc_id(next_event_id);
                self.screen_event = Some(SemanticAttentionEvent {
                    id,
                    category: AttentionCategory::Task,
                    status: TabAgentStatus::Blocked,
                });
                changed = true;
            }
            return changed;
        }

        self.last_prompt_line = None;
        self.pending_prompt_confirmation = false;
        self.prompt_summary = None;

        match cls.state {
            TaskRuleState::Working => {
                if self.stable_state != TaskState::Working {
                    self.stable_state = TaskState::Working;
                    if self.working_since.is_none() {
                        self.working_since = Some(now);
                    }
                    self.done_unseen = false;
                    self.failed_unseen = false;
                    self.completion_event = None;
                    let id = alloc_id(next_event_id);
                    self.screen_event = Some(SemanticAttentionEvent {
                        id,
                        category: AttentionCategory::Task,
                        status: TabAgentStatus::Working,
                    });
                    changed = true;
                }
                changed
            }
            TaskRuleState::Done => self.conclude_run(false, is_focused, now, next_event_id),
            TaskRuleState::Failed => self.conclude_run(true, is_focused, now, next_event_id),
            TaskRuleState::Blocked => unreachable!(),
        }
    }

    fn note_no_match(&mut self) -> bool {
        if !self.is_active() {
            return false;
        }
        self.no_match_streak = self.no_match_streak.saturating_add(1);
        if self.no_match_streak < NO_MATCH_CLEAR_STREAK {
            return false;
        }
        self.clear_live_identity();
        true
    }

    fn conclude_run(
        &mut self,
        failed: bool,
        is_focused: bool,
        now: Instant,
        next_event_id: &mut u64,
    ) -> bool {
        self.finished_at = Some(now);
        if self.last_duration.is_none()
            && let Some(start) = self.working_since
        {
            self.last_duration = Some(now.saturating_duration_since(start));
        }
        if !is_focused {
            if failed {
                self.failed_unseen = true;
                self.done_unseen = false;
            } else {
                self.done_unseen = true;
                self.failed_unseen = false;
            }
            let id = alloc_id(next_event_id);
            self.completion_event = Some(SemanticAttentionEvent {
                id,
                category: AttentionCategory::Task,
                status: if failed {
                    TabAgentStatus::Error
                } else {
                    TabAgentStatus::Done
                },
            });
        }
        self.clear_live_identity();
        true
    }

    fn clear_live_identity(&mut self) {
        if self.task_id.is_some() {
            self.finished_task_id = self.task_id.take();
            self.finished_display_name = self.display_name.take();
            self.finished_family = self.family.take();
        }
        self.stable_state = TaskState::None;
        self.no_match_streak = 0;
        self.last_prompt_line = None;
        self.pending_prompt_confirmation = false;
        self.prompt_summary = None;
        self.working_since = None;
        self.progress_text = None;
        self.screen_event = None;
    }
}

fn alloc_id(counter: &mut u64) -> u64 {
    *counter = counter.wrapping_add(1);
    if *counter == 0 {
        *counter = 1;
    }
    *counter
}

fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines().rev().find(|l| !is_blank(l))
}
