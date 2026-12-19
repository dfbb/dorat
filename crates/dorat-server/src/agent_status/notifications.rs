use std::collections::{HashMap, VecDeque};

use dorat_core::config::{NotificationPolicy, NotificationsConfig};
use dorat_core::i18n::Language;
use dorat_core::workspace::{TabAgentStatus, TabId};
use serde::{Deserialize, Serialize};

use super::notification_content::{NotificationContext, NotificationPayload, compose_notification};

/// Maximum number of semantic event IDs retained per `(tab_id, category)` for FIFO deduplication.
pub const EVENT_DEDUP_CAPACITY: usize = 32;

/// Distinguishes Coding Agent attention events from general long-running Task / prompt events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionCategory {
    Agent,
    Task,
}

impl AttentionCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Task => "task",
        }
    }
}

/// Stable semantic attention event emitted by a Coding Agent or Task tracker.
///
/// The monotonic `id` changes only when a genuinely new state transition or completion occurs,
/// serving as the sole deduplication key (no time-based cooldown that could swallow rapid
/// consecutive approval prompts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SemanticAttentionEvent {
    pub id: u64,
    pub category: AttentionCategory,
    pub status: TabAgentStatus,
}

/// Approved desktop notification ready for unicast delivery by `ServerManager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationDecision {
    pub tab_id: TabId,
    pub slot_id: String,
    pub category: AttentionCategory,
    pub payload: NotificationPayload,
}

/// Canonical per-tab replacement slot identifier (`dorat-agent-{tab_id}` / `dorat-task-{tab_id}`).
pub fn slot_id(tab_id: &str, category: AttentionCategory) -> String {
    match category {
        AttentionCategory::Agent => format!("dorat-agent-{tab_id}"),
        AttentionCategory::Task => format!("dorat-task-{tab_id}"),
    }
}

#[derive(Debug, Default, Clone)]
struct EventDedupHistory {
    order: VecDeque<u64>,
}

impl EventDedupHistory {
    fn insert_if_new(&mut self, event_id: u64) -> bool {
        if self.order.contains(&event_id) {
            return false;
        }
        if self.order.len() >= EVENT_DEDUP_CAPACITY {
            self.order.pop_front();
        }
        self.order.push_back(event_id);
        true
    }
}

fn policy_allows(policy: NotificationPolicy, status: TabAgentStatus) -> bool {
    match policy {
        NotificationPolicy::Off => false,
        NotificationPolicy::BlockedOnly => status == TabAgentStatus::Blocked,
        NotificationPolicy::BlockedAndDone => matches!(
            status,
            TabAgentStatus::Blocked | TabAgentStatus::Done | TabAgentStatus::Error
        ),
    }
}

/// Stateful per-server router turning confirmed agent/task transitions into deduplicated,
/// policy-gated desktop notifications with single-slot replacement identifiers.
#[derive(Debug, Default)]
pub struct NotificationRouter {
    last_events: HashMap<(TabId, AttentionCategory), Option<SemanticAttentionEvent>>,
    handled_events: HashMap<(TabId, AttentionCategory), EventDedupHistory>,
}

impl NotificationRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates one transition for `(tab_id, category)` and returns `Some(NotificationDecision)`
    /// when the event should be delivered to a client.
    ///
    /// Rules enforced:
    /// 1. Discovery Guard: when `old` is `None`, suppresses first-sighting events EXCEPT
    ///    `(Task, Blocked)` (whose 2-scan confirmation already acts as a persistence gate).
    /// 2. Policy gate: independent `agent_policy` / `task_policy` (`Off` / `BlockedOnly` / `BlockedAndDone`).
    /// 3. FIFO-32 event ID deduplication (zero time-based cooldown).
    /// 4. Focus suppression: records the event ID as handled and suppresses delivery when `is_focused`.
    pub fn on_transition(
        &mut self,
        tab_id: &str,
        new_event: Option<SemanticAttentionEvent>,
        is_focused: bool,
        cfg: &NotificationsConfig,
        ctx: &NotificationContext<'_>,
        lang: Language,
    ) -> Option<NotificationDecision> {
        let category = new_event.map_or(ctx.category, |e| e.category);
        let key = (tab_id.to_string(), category);
        let old = self.last_events.get(&key).copied().flatten();
        self.last_events.insert(key.clone(), new_event);

        let new = new_event?;
        if old == Some(new) {
            return None;
        }

        // Discovery Guard: reattaching to an already-blocked Agent must not re-notify,
        // while a Task Blocked event only exists after 2-scan confirmation so its first
        // publication is genuine news.
        if old.is_none()
            && !(new.category == AttentionCategory::Task && new.status == TabAgentStatus::Blocked)
        {
            return None;
        }

        let policy = match new.category {
            AttentionCategory::Agent => cfg.agent_policy,
            AttentionCategory::Task => cfg.task_policy,
        };
        if !policy_allows(policy, new.status) {
            return None;
        }

        let history = self.handled_events.entry(key).or_default();
        if !history.insert_if_new(new.id) {
            return None;
        }

        if is_focused {
            return None;
        }

        let mut effective_ctx = ctx.clone();
        effective_ctx.status = new.status;
        effective_ctx.category = new.category;
        if !cfg.include_prompt_summary {
            effective_ctx.prompt_summary = None;
        }

        let payload = compose_notification(&effective_ctx, lang);
        Some(NotificationDecision {
            tab_id: tab_id.to_string(),
            slot_id: slot_id(tab_id, new.category),
            category: new.category,
            payload,
        })
    }

    /// Cleans up per-tab router state on tab close or restart.
    pub fn on_tab_removed(&mut self, tab_id: &str) {
        for category in [AttentionCategory::Agent, AttentionCategory::Task] {
            let key = (tab_id.to_string(), category);
            self.last_events.remove(&key);
            self.handled_events.remove(&key);
        }
    }

    /// Clears deduplication history for any category turned `Off` via config reload.
    pub fn on_policy_changed(&mut self, cfg: &NotificationsConfig) {
        if cfg.agent_policy == NotificationPolicy::Off {
            self.handled_events
                .retain(|(_, cat), _| *cat != AttentionCategory::Agent);
        }
        if cfg.task_policy == NotificationPolicy::Off {
            self.handled_events
                .retain(|(_, cat), _| *cat != AttentionCategory::Task);
        }
    }
}
