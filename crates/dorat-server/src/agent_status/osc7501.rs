use dorat_vt::{ProgramStatusReport, ProgramStatusState};

/// Maximum number of active OSC 7501 records retained per tab (LRU eviction).
pub const MAX_PROGRAM_STATUS_RECORDS: usize = 256;

/// Per-tab store for authoritative OSC 7501 (`ProgramStatus`) reports.
///
/// Follows the `libghostty-vt` / OSC 7501 contract:
/// - Records are keyed by `id` (`""` is the root record) and replaced in full on update.
/// - Capacity is capped at [`MAX_PROGRAM_STATUS_RECORDS`] (256) with LRU eviction.
/// - `Clear` with empty `id` clears all records; non-empty `id` clears that exact record
///   and any descendant whose `id` starts with `"{id}/"`.
/// - `root_state()` extracts only the root record (`id == ""`).
/// - `drop_transient()` removes `Working`/`Blocked`/`Idle` records while preserving
///   terminal `Done`/`Error` records until dismissed by the presentation layer.
#[derive(Debug, Default, Clone)]
pub struct ProgramStatusStore {
    /// Ordered from least-recently-used (front) to most-recently-used (back).
    records: Vec<ProgramStatusReport>,
}

impl ProgramStatusStore {
    pub fn new() -> Self {
        Self {
            records: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ProgramStatusReport> {
        self.records.iter().find(|r| r.id == id)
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

    /// Applies an incoming OSC 7501 report.
    pub fn apply(&mut self, report: ProgramStatusReport) {
        if report.state == ProgramStatusState::Clear {
            if report.id.is_empty() {
                self.records.clear();
            } else {
                let target = report.id.as_str();
                self.records
                    .retain(|existing| !id_matches_subtree(&existing.id, target));
            }
            return;
        }

        if let Some(pos) = self.records.iter().position(|r| r.id == report.id) {
            self.records.remove(pos);
        } else if self.records.len() >= MAX_PROGRAM_STATUS_RECORDS {
            // Prefer evicting the oldest non-root record so child bursts cannot evict the root.
            let evict_idx = self
                .records
                .iter()
                .position(|r| !r.id.is_empty())
                .unwrap_or(0);
            self.records.remove(evict_idx);
        }
        self.records.push(report);
    }

    /// Removes only the root record (`id == ""`), returning `true` if one existed.
    pub fn clear_root(&mut self) -> bool {
        let before = self.records.len();
        self.records.retain(|r| !r.id.is_empty());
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
        self.records.retain(|r| {
            matches!(
                r.state,
                ProgramStatusState::Done | ProgramStatusState::Error
            )
        });
        self.records.len() != before
    }
}

fn id_matches_subtree(candidate: &str, target: &str) -> bool {
    candidate == target
        || candidate
            .strip_prefix(target)
            .is_some_and(|rest| rest.starts_with('/'))
}
