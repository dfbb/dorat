use std::collections::HashSet;

use dorat_vt::{ProgramStatusReport, ProgramStatusState};

use super::AgentApp;

/// Maximum number of active OSC 7501 records retained per tab (LRU eviction).
pub const MAX_PROGRAM_STATUS_RECORDS: usize = 256;
/// Maximum number of unknown (non-built-in) custom OSC 7501 app names retained in
/// `reported_agent_ids` for pane-lifetime anti-resurrection.
pub const MAX_UNKNOWN_PROGRAM_STATUS_AGENTS: usize = 64;

/// Per-tab store for authoritative OSC 7501 (`ProgramStatus`) reports.
///
/// Follows WispTerm's `program_status.zig` & `libghostty-vt` OSC 7501 contract:
/// - Records are keyed by `id` (`""` is the root record) and replaced in full on update.
/// - Capacity is capped at [`MAX_PROGRAM_STATUS_RECORDS`] (256) with LRU eviction.
/// - `Clear` with empty `id` clears all records; non-empty `id` clears that exact record
///   and any descendant whose `id` starts with `"{id}/"`.
/// - `primary_record()` / `primary_state()` selects the highest-priority active record
///   across ALL stored entries (`Error > Blocked > Working > Done > Idle`, newest wins ties),
///   so agents like Codex (`:id=...`) work alongside root-only reporters.
/// - `inherited_app()` resolves `app` up the `id` hierarchy (`a/b` -> `a` -> `""`).
/// - `drop_transient()` removes `Working`/`Blocked`/`Idle` records while preserving
///   terminal `Done`/`Error` records until dismissed by the presentation layer.
#[derive(Debug, Clone)]
struct StoredProgramStatus {
    revision: u64,
    dismissed: bool,
    report: ProgramStatusReport,
}

#[derive(Debug, Default, Clone)]
pub struct ProgramStatusStore {
    /// Ordered from least-recently-used (front) to most-recently-used (back).
    records: Vec<StoredProgramStatus>,
    next_revision: u64,
    /// Pane-lifetime set of agent identifiers that have reported via OSC 7501 on this tab.
    /// Survives `apply(Clear)`, `clear_all()`, and `drop_transient()` so residual screen frames
    /// or stale titles cannot resurrect an exited OSC 7501 agent; cleared ONLY on `RestartTab`.
    reported_agent_ids: HashSet<String>,
    unknown_reported_count: usize,
}

impl ProgramStatusStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `app` has previously reported via OSC 7501 during this pane's lifetime.
    pub fn has_reported_agent(&self, app: AgentApp) -> bool {
        self.reported_agent_ids.contains(app.label())
    }

    /// Returns `true` if an app name (built-in or custom) has previously reported via OSC 7501.
    pub fn has_reported_agent_id(&self, raw_app: &str) -> bool {
        let trimmed = raw_app.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(app) = AgentApp::from_process_name(trimmed) {
            return self.has_reported_agent(app);
        }
        self.reported_agent_ids
            .contains(&trimmed.to_ascii_lowercase())
    }

    /// Clears the pane-lifetime anti-resurrection exclusion set (ONLY called on `RestartTab`).
    pub fn clear_reported_agents(&mut self) {
        self.reported_agent_ids.clear();
        self.unknown_reported_count = 0;
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ProgramStatusReport> {
        self.records
            .iter()
            .find(|entry| entry.report.id == id)
            .map(|entry| &entry.report)
    }

    pub fn root_record(&self) -> Option<&ProgramStatusReport> {
        self.get("")
    }

    pub fn root_state(&self) -> Option<ProgramStatusState> {
        self.root_record().map(|r| r.state)
    }

    pub fn has_root(&self) -> bool {
        self.root_record().is_some()
    }

    fn primary_entry(&self) -> Option<&StoredProgramStatus> {
        // P2-2: Prefer non-dismissed entries so a dismissed terminal child Error/Done (rank 5/2)
        // never shadows a subsequent active root Blocked (4) or Working (3) report. Fall back to
        // dismissed entries only when every stored record has been dismissed so `is_osc_active()`
        // and `primary_app()` remain coherent until the program exits or emits a new revision.
        let mut best_active: Option<&StoredProgramStatus> = None;
        let mut best_dismissed: Option<&StoredProgramStatus> = None;
        for entry in &self.records {
            let slot = if entry.dismissed {
                &mut best_dismissed
            } else {
                &mut best_active
            };
            if slot.is_none_or(|cur| {
                state_rank(entry.report.state) >= state_rank(cur.report.state)
            }) {
                *slot = Some(entry);
            }
        }
        best_active.or(best_dismissed)
    }

    /// Returns `true` when the currently selected primary record is an already-dismissed
    /// terminal (`Done`/`Error`) record (no active non-dismissed records exist).
    pub fn primary_is_dismissed(&self) -> bool {
        self.primary_entry().is_some_and(|e| e.dismissed)
    }

    /// Marks all stored terminal (`Done`/`Error`) records as dismissed so they no longer shadow
    /// lower-rank active states (`Working`/`Blocked`) from other records (P2-2). Any subsequent
    /// `apply()` for a record clears its `dismissed` flag with a new revision.
    pub fn dismiss_terminal_records(&mut self) -> bool {
        let mut any = false;
        for entry in &mut self.records {
            if matches!(
                entry.report.state,
                ProgramStatusState::Done | ProgramStatusState::Error
            ) && !entry.dismissed
            {
                entry.dismissed = true;
                any = true;
            }
        }
        any
    }

    /// Selects the highest-priority active record across all stored OSC 7501 entries
    /// (matching WispTerm `Store.primary()`: `Error > Blocked > Working > Done > Idle`,
    /// breaking ties in favor of the most recently inserted/updated entry).
    pub fn primary_record(&self) -> Option<&ProgramStatusReport> {
        self.primary_entry().map(|entry| &entry.report)
    }

    /// Returns `(id, state, revision)` of the current primary record so callers can distinguish
    /// a genuinely new/updated primary terminal state from unrelated low-priority child updates.
    pub fn primary_identity(&self) -> Option<(String, ProgramStatusState, u64)> {
        self.primary_entry()
            .map(|entry| (entry.report.id.clone(), entry.report.state, entry.revision))
    }

    pub fn primary_state(&self) -> Option<ProgramStatusState> {
        self.primary_record().map(|r| r.state)
    }

    /// Resolves `app` for `record`, walking parent `id` segments (`a/b` -> `a` -> `""`)
    /// matching WispTerm's `Store.inheritedApp`.
    pub fn inherited_app<'a>(&'a self, record: &'a ProgramStatusReport) -> Option<&'a str> {
        if !record.app.is_empty() {
            return Some(record.app.as_str());
        }
        let mut id = record.id.as_str();
        while !id.is_empty() {
            id = match id.rfind('/') {
                Some(idx) => &id[..idx],
                None => "",
            };
            if let Some(parent) = self.get(id)
                && !parent.app.is_empty()
            {
                return Some(parent.app.as_str());
            }
        }
        None
    }

    pub fn primary_app(&self) -> Option<&str> {
        self.primary_record().and_then(|r| self.inherited_app(r))
    }

    /// Applies an incoming OSC 7501 report.
    pub fn apply(&mut self, report: ProgramStatusReport) {
        if report.state == ProgramStatusState::Clear {
            if report.id.is_empty() {
                self.records.clear();
            } else {
                let target = report.id.as_str();
                self.records
                    .retain(|existing| !id_matches_subtree(&existing.report.id, target));
            }
            return;
        }

        if let Some(pos) = self.records.iter().position(|e| e.report.id == report.id) {
            self.records.remove(pos);
        } else if self.records.len() >= MAX_PROGRAM_STATUS_RECORDS {
            // Prefer evicting the oldest non-root record so child bursts cannot evict the root.
            let evict_idx = self
                .records
                .iter()
                .position(|e| !e.report.id.is_empty())
                .unwrap_or(0);
            self.records.remove(evict_idx);
        }
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        self.records.push(StoredProgramStatus {
            revision: self.next_revision,
            dismissed: false,
            report,
        });
        let inherited = self
            .records
            .last()
            .and_then(|e| self.inherited_app(&e.report))
            .map(str::to_string);
        if let Some(app_raw) = inherited {
            self.record_reported_agent(&app_raw);
        }
    }

    fn record_reported_agent(&mut self, raw_app: &str) {
        let trimmed = raw_app.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(app) = AgentApp::from_process_name(trimmed) {
            self.reported_agent_ids.insert(app.label().to_string());
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if self.reported_agent_ids.contains(&lower) {
            return;
        }
        if self.unknown_reported_count < MAX_UNKNOWN_PROGRAM_STATUS_AGENTS
            && self.reported_agent_ids.insert(lower)
        {
            self.unknown_reported_count += 1;
        }
    }

    /// Removes only the root record (`id == ""`), returning `true` if one existed.
    pub fn clear_root(&mut self) -> bool {
        let before = self.records.len();
        self.records.retain(|e| !e.report.id.is_empty());
        self.records.len() != before
    }

    /// Clears all records (root and children).
    pub fn clear_all(&mut self) {
        self.records.clear();
    }

    /// Drops transient states (`Working`, `Blocked`, `Idle`) while preserving `Done` and `Error`.
    /// Returns `true` if any record was removed.
    pub fn drop_transient(&mut self) -> bool {
        let before = self.records.len();
        self.records.retain(|e| {
            matches!(
                e.report.state,
                ProgramStatusState::Done | ProgramStatusState::Error
            )
        });
        self.records.len() != before
    }
}

fn state_rank(state: ProgramStatusState) -> u8 {
    match state {
        ProgramStatusState::Error => 5,
        ProgramStatusState::Blocked => 4,
        ProgramStatusState::Working => 3,
        ProgramStatusState::Done => 2,
        ProgramStatusState::Idle => 1,
        ProgramStatusState::Clear => 0,
    }
}

fn id_matches_subtree(candidate: &str, target: &str) -> bool {
    candidate == target
        || candidate
            .strip_prefix(target)
            .is_some_and(|rest| rest.starts_with('/'))
}
