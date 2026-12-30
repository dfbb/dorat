use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dorat_core::protocol::ServerControl;
use dorat_core::workspace::{
    PaneRuntimeStatus, TabAgentStatus, cwd_display_leaf, parse_osc7_uri_to_local_path,
};
use dorat_vt::{
    ProgramStatusReport, ProgressReportState, SemanticPromptEvent, SemanticPromptKind,
    TerminalEvent,
};

use crate::agent_status::notification_content::NotificationContext;
use crate::agent_status::notifications::AttentionCategory;
use crate::agent_status::{TrackerTimerHint, is_real_user_pty_input};
use crate::client_outbound::ClientSender;
use crate::session::TabStatusUpdate;

use super::ServerManager;
use super::sessions::normalize_shell_osc_title;

pub(super) struct StatusWatchdogEntry {
    generation: u64,
    deadline: Instant,
    handle: tokio::task::AbortHandle,
}

pub(super) enum StatusInputEvent {
    TitleChanged(String),
    ProgramStatus(ProgramStatusReport),
    SemanticPrompt(SemanticPromptEvent),
    ProgressReport(ProgressReportState, Option<u8>),
}


impl ServerManager {
    pub(super) fn dispatch_terminal_events(&self, tab_id: &str, events: Vec<TerminalEvent>) {
        self.dispatch_terminal_events_with_output(tab_id, events, 0);
    }

    pub(super) fn dispatch_terminal_events_with_output(
        &self,
        tab_id: &str,
        events: Vec<TerminalEvent>,
        output_bytes: usize,
    ) {
        if events.is_empty() && output_bytes == 0 {
            return;
        }
        let mut state_dirty = false;
        let mut persist_needed = false;
        let mut status_events = Vec::new();
        let mut pending_osc_title: Option<String> = None;
        let mut saw_prompt_start = false;
        let mut saw_bell = false;
        const TAB_NOTIFICATION_MIN_INTERVAL: Duration = Duration::from_secs(1);

        for ev in events {
            match ev {
                TerminalEvent::WritePty(_) | TerminalEvent::RenderHold(_) => {}
                TerminalEvent::ProgramStatus(report) => {
                    status_events.push(StatusInputEvent::ProgramStatus(report));
                }
                TerminalEvent::SemanticPrompt(sem) => {
                    if sem.kind == SemanticPromptKind::PromptStart {
                        saw_prompt_start = true;
                    }
                    status_events.push(StatusInputEvent::SemanticPrompt(sem));
                }
                TerminalEvent::ProgressReport { state, progress } => {
                    status_events.push(StatusInputEvent::ProgressReport(state, progress));
                }
                TerminalEvent::TitleChanged(title) => {
                    // Feed raw OSC title to `TabAgentStatusTracker` for agent detection while
                    // forwarding the latest title to `TabMeta` below.
                    status_events.push(StatusInputEvent::TitleChanged(title.clone()));
                    pending_osc_title = Some(title);
                }
                TerminalEvent::PwdChanged(raw_uri) => {
                    if let Some(path) =
                        parse_osc7_uri_to_local_path(&raw_uri, self.local_hostname.as_deref())
                    {
                        let cwd_str = path.to_string_lossy().into_owned();
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        if store.set_tab_cwd(tab_id, Some(cwd_str)).is_ok() {
                            state_dirty = true;
                            persist_needed = true;
                        }
                    }
                }
                TerminalEvent::ClipboardWrite(payload) => {
                    let text = String::from_utf8_lossy(&payload).into_owned();
                    // OSC 52 write routes ONLY to currently focused viewers of this tab.
                    self.clients.send_osc52_to_focused_tab_viewers(tab_id, text);
                }
                TerminalEvent::Bell => {
                    // P2-1: Coalesce duplicate BEL events within one batch, suppress redundant
                    // `TabAttention(true)` broadcasts when attention is already set, and rate-limit
                    // Bell desktop notifications per tab (1/s) to prevent control-queue eviction.
                    if saw_bell {
                        continue;
                    }
                    saw_bell = true;
                    let (attention_changed, title) = {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        let was_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let _ = store.set_tab_attention(tab_id, true);
                        let now_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let title = store
                            .tab(tab_id)
                            .map(|t| t.display_title().to_string())
                            .unwrap_or_else(|| "Terminal".to_string());
                        (!was_attention && now_attention, title)
                    };
                    if attention_changed {
                        self.broadcast_control(&ServerControl::TabAttention {
                            tab_id: tab_id.to_string(),
                            attention: true,
                        });
                    }
                    let allow_notify = self
                        .tab_session(tab_id)
                        .is_none_or(|tab| tab.allow_bell_notification(TAB_NOTIFICATION_MIN_INTERVAL));
                    if allow_notify
                        && let Some(target) = self.pick_single_notification_target()
                    {
                        target.enqueue_control(&ServerControl::DesktopNotification {
                            tab_id: tab_id.to_string(),
                            title,
                            body: "Terminal bell".to_string(),
                            subtitle: None,
                            slot_id: None,
                            category: None,
                        });
                    }
                }
                TerminalEvent::DesktopNotification { title, body } => {
                    let attention_changed = {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        let was_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let _ = store.set_tab_attention(tab_id, true);
                        let now_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        !was_attention && now_attention
                    };
                    if attention_changed {
                        self.broadcast_control(&ServerControl::TabAttention {
                            tab_id: tab_id.to_string(),
                            attention: true,
                        });
                    }
                    let allow_notify = self
                        .tab_session(tab_id)
                        .is_none_or(|tab| tab.allow_osc9_notification(TAB_NOTIFICATION_MIN_INTERVAL));
                    if allow_notify
                        && let Some(target) = self.pick_single_notification_target()
                    {
                        target.enqueue_control(&ServerControl::DesktopNotification {
                            tab_id: tab_id.to_string(),
                            title,
                            body,
                            subtitle: None,
                            slot_id: None,
                            category: None,
                        });
                    }
                }
            }
        }

        if saw_prompt_start
            && let Some(tab) = self.tab_session(tab_id)
        {
            self.try_flush_pending_initial_command(&tab, tab.current_pty_gen());
        }

        if (!status_events.is_empty() || output_bytes > 0)
            && let Some(tab) = self.tab_session(tab_id)
        {
            let threshold = self
                .config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .high_output_threshold_bytes_per_sec;
            let update = tab.update_agent_status(|tracker, ctx| {
                tracker.set_high_output_threshold(threshold);
                for sev in status_events {
                    match sev {
                        StatusInputEvent::TitleChanged(raw_title) => {
                            tracker.on_title_changed(&raw_title, ctx);
                        }
                        StatusInputEvent::ProgramStatus(report) => {
                            tracker.on_program_status(report, ctx);
                        }
                        StatusInputEvent::SemanticPrompt(sem) => {
                            tracker.on_semantic_prompt(sem, ctx);
                        }
                        StatusInputEvent::ProgressReport(state, progress) => {
                            tracker.on_progress_report(state, progress, ctx);
                        }
                    }
                }
                if output_bytes > 0 {
                    tracker.note_pty_output_bytes(output_bytes, ctx);
                }
            });
            self.commit_tab_agent_status(tab_id, update);
        }

        if let Some(title) = pending_osc_title {
            let shell_exe = self.tab_session(tab_id).and_then(|tab| tab.shell_exe());
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let (prev_title, tab_cwd, initial_title) = store
                .tab(tab_id)
                .map(|t| (Some(t.title.clone()), t.cwd.clone(), t.initial_title.clone()))
                .unwrap_or((None, None, None));
            let next_title = normalize_shell_osc_title(
                &title,
                tab_cwd.as_deref(),
                initial_title.as_deref(),
                shell_exe.as_deref(),
            );
            if store.set_tab_title(tab_id, next_title).is_ok()
                && store.tab(tab_id).map(|t| t.title.as_str()) != prev_title.as_deref()
            {
                state_dirty = true;
                persist_needed = true;
            }
        }

        if persist_needed {
            self.schedule_state_persist();
        }
        if state_dirty {
            self.broadcast_state_snapshot();
        }
    }

    pub(super) fn notify_tab_focus_changed(&self, tab_id: &str) {
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_focus_changed(ctx.is_focused, ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    pub(super) fn notify_tab_pty_input(&self, tab_id: &str, data: &[u8]) {
        if !is_real_user_pty_input(data) {
            return;
        }
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_pty_input(data, ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    fn run_tab_status_timer_tick(&self, tab_id: &str) {
        if self.is_shutting_down() {
            return;
        }
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_timer_tick(ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    pub(super) fn commit_tab_agent_status(&self, tab_id: &str, update: TabStatusUpdate) {
        self.reconcile_status_watchdog(tab_id, update.timer_hint);
        let (should_broadcast, tab_display_title, tab_cwd) = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let prev_semantic = store
                .tab(tab_id)
                .map(|t| (t.agent_status, t.runtime_status.clone()));
            let _ = store.set_tab_status(tab_id, update.status, update.runtime_status.clone());
            let should_broadcast = match prev_semantic {
                Some((prev_status, prev_runtime)) => {
                    prev_status != update.status
                        || !runtime_status_semantically_eq(&prev_runtime, &update.runtime_status)
                }
                None => false,
            };
            let (title, cwd) = store
                .tab(tab_id)
                .map(|t| (Some(t.display_title().to_string()), t.cwd.clone()))
                .unwrap_or((None, None));
            (should_broadcast, title, cwd)
        };
        if should_broadcast {
            self.broadcast_control(&ServerControl::TabStatus {
                tab_id: tab_id.to_string(),
                status: update.status,
                runtime_status: update.runtime_status,
            });
        }

        // Track 2: route confirmed semantic Agent & Task attention events through NotificationRouter.
        let (notif_cfg, lang) = {
            let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            (cfg.notifications.clone(), cfg.resolved_language())
        };
        let cwd_leaf = tab_cwd.as_deref().and_then(cwd_display_leaf);
        let agent_name = update.active_agent_name.as_deref().unwrap_or("Agent");
        let task_name = update.active_task_name.as_deref().unwrap_or("Task");

        let agent_ctx = NotificationContext {
            status: update.agent_event.map_or(TabAgentStatus::None, |e| e.status),
            category: AttentionCategory::Agent,
            name: agent_name,
            cwd_leaf,
            tab_display_title: tab_display_title.as_deref(),
            raw_osc_title: update.raw_osc_title.as_deref(),
            prompt_summary: update.prompt_summary.as_deref(),
            duration: update.duration,
            exit_code: update.exit_code,
        };
        let task_ctx = NotificationContext {
            status: update.task_event.map_or(TabAgentStatus::None, |e| e.status),
            category: AttentionCategory::Task,
            name: task_name,
            cwd_leaf,
            tab_display_title: tab_display_title.as_deref(),
            raw_osc_title: update.raw_osc_title.as_deref(),
            prompt_summary: update.prompt_summary.as_deref(),
            duration: update.duration,
            exit_code: update.exit_code,
        };

        let (agent_decision, task_decision) = {
            let mut router = self
                .notification_router
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let agent = router.on_transition(
                tab_id,
                update.agent_event,
                update.is_focused,
                &notif_cfg,
                &agent_ctx,
                lang,
            );
            let task = router.on_transition(
                tab_id,
                update.task_event,
                update.is_focused,
                &notif_cfg,
                &task_ctx,
                lang,
            );
            (agent, task)
        };

        for decision in [agent_decision, task_decision].into_iter().flatten() {
            {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.set_tab_attention(tab_id, true);
            }
            self.broadcast_control(&ServerControl::TabAttention {
                tab_id: tab_id.to_string(),
                attention: true,
            });
            if let Some(target) = self.pick_single_notification_target() {
                target.enqueue_control(&ServerControl::DesktopNotification {
                    tab_id: decision.tab_id,
                    title: decision.payload.title,
                    body: decision.payload.body,
                    subtitle: decision.payload.subtitle,
                    slot_id: Some(decision.slot_id),
                    category: Some(decision.category.as_str().to_string()),
                });
            }
        }
    }

    fn reconcile_status_watchdog(&self, tab_id: &str, hint: TrackerTimerHint) {
        let delay = match hint {
            TrackerTimerHint::None => {
                self.abort_tab_status_watchdog(tab_id);
                return;
            }
            TrackerTimerHint::After(d) => d,
        };
        if self.is_shutting_down() {
            self.abort_tab_status_watchdog(tab_id);
            return;
        }

        let target_deadline = Instant::now() + delay;
        let mut map = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(tab_id)
            && !existing.handle.is_finished()
            && existing.deadline <= target_deadline + Duration::from_millis(5)
        {
            return;
        }
        if let Some(old) = map.remove(tab_id) {
            old.handle.abort();
        }
        let (Ok(rt), Some(mgr)) = (tokio::runtime::Handle::try_current(), self.self_weak.upgrade())
        else {
            return;
        };

        let generation = self.next_watchdog_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let tid = tab_id.to_string();
        let handle = rt.spawn(async move {
            tokio::select! {
                _ = mgr.shutdown_notified() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            {
                let mut watchdogs = mgr
                    .tab_status_watchdogs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if watchdogs
                    .get(&tid)
                    .is_some_and(|e| e.generation == generation)
                {
                    watchdogs.remove(&tid);
                } else {
                    return;
                }
            }
            mgr.run_tab_status_timer_tick(&tid);
        });
        map.insert(
            tab_id.to_string(),
            StatusWatchdogEntry {
                generation,
                deadline: target_deadline,
                handle: handle.abort_handle(),
            },
        );
    }

    pub(super) fn abort_tab_status_watchdog(&self, tab_id: &str) {
        if let Some(entry) = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            entry.handle.abort();
        }
    }

    pub(super) fn abort_all_status_watchdogs(&self) {
        let entries: Vec<StatusWatchdogEntry> = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            entry.handle.abort();
        }
    }

    /// Selects the single most-recently-focused connected client to receive a `DesktopNotification`,
    /// regardless of which tab it is currently viewing (avoiding both duplicate popups and lost
    /// background code-agent alerts).
    fn pick_single_notification_target(&self) -> Option<ClientSender> {
        self.clients.pick_single_notification_target()
    }

    pub(super) fn clear_tab_attention_if_set(&self, tab_id: &str) {
        let cleared = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.tab(tab_id).is_some_and(|t| t.attention) {
                let _ = store.set_tab_attention(tab_id, false);
                true
            } else {
                false
            }
        };
        if cleared {
            self.broadcast_control(&ServerControl::TabAttention {
                tab_id: tab_id.to_string(),
                attention: false,
            });
        }
    }

}

/// Compares all client-visible semantic fields of [`PaneRuntimeStatus`], ignoring noisy
/// per-chunk `output_bytes_per_sec` jitter so streaming PTY output only broadcasts `TabStatus`
/// when `high_output` or another semantic field actually transitions.
fn runtime_status_semantically_eq(a: &PaneRuntimeStatus, b: &PaneRuntimeStatus) -> bool {
    a.shell_state == b.shell_state
        && a.foreground_process == b.foreground_process
        && a.foreground_pgid == b.foreground_pgid
        && a.foreground_is_child == b.foreground_is_child
        && a.high_output == b.high_output
        && a.last_exit_code == b.last_exit_code
        && a.active_agent_name == b.active_agent_name
        && a.task_state == b.task_state
        && a.task_name == b.task_name
        && a.task_progress == b.task_progress
}

