use std::collections::VecDeque;

use dorat_core::workspace::WorkspaceId;

/// Maximum number of recently closed local tabs retained in memory (LIFO).
pub const CLOSED_TABS_MAX_ENTRIES: usize = 20;
/// Maximum total compressed `DCKP` scrollback payload bytes retained across closed tabs (64 MiB).
/// A single oversized newest entry is always kept even if it exceeds this budget on its own.
pub const CLOSED_TABS_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Pure-value snapshot of a manually closed local tab.
///
/// Intentionally holds NO live PTY handle, NO `TabSession`, and NO executable launch command,
/// guaranteeing that reopening a closed tab always starts a fresh local login shell and never
/// silently reconnects a remote session or replays a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTabEntry {
    pub entry_id: u64,
    pub workspace_id: WorkspaceId,
    pub tab_index: usize,
    pub custom_title: Option<String>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    /// Plaintext (`flags == 0x00`) `DCKP` zlib-compressed primary-screen replay checkpoint
    /// produced by `dorat_core::history_format::encode_checkpoint`, or empty when unavailable.
    pub scrollback_ckpt: Vec<u8>,
}

impl ClosedTabEntry {
    pub fn byte_count(&self) -> usize {
        self.scrollback_ckpt.len()
    }
}

/// Server-owned in-memory LIFO stack of recently closed local tabs.
///
/// Bounded by both entry count (`CLOSED_TABS_MAX_ENTRIES = 20`) and total scrollback byte
/// budget (`CLOSED_TABS_MAX_BYTES = 64 MiB`), always retaining at least the newest single entry.
#[derive(Debug, Clone)]
pub struct ClosedLocalTabs {
    entries: VecDeque<ClosedTabEntry>,
    total_bytes: usize,
    next_entry_id: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ClosedLocalTabs {
    fn default() -> Self {
        Self::new()
    }
}

impl ClosedLocalTabs {
    pub fn new() -> Self {
        Self::with_limits(CLOSED_TABS_MAX_ENTRIES, CLOSED_TABS_MAX_BYTES)
    }

    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            total_bytes: 0,
            next_entry_id: 0,
            max_entries: max_entries.max(1),
            max_bytes,
        }
    }

    /// Pushes `entry` onto the top of the LIFO stack, assigning a unique monotonic `entry_id`,
    /// and evicts the oldest entries until both count and byte caps are satisfied (always
    /// keeping the newest single entry).
    pub fn push(&mut self, mut entry: ClosedTabEntry) -> u64 {
        self.next_entry_id = self.next_entry_id.wrapping_add(1);
        if self.next_entry_id == 0 {
            self.next_entry_id = 1;
        }
        let id = self.next_entry_id;
        entry.entry_id = id;
        self.total_bytes = self.total_bytes.saturating_add(entry.byte_count());
        self.entries.push_back(entry);

        while self.entries.len() > self.max_entries
            || (self.entries.len() > 1 && self.total_bytes > self.max_bytes)
        {
            if let Some(oldest) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(oldest.byte_count());
            }
        }
        id
    }

    /// Returns a reference to the most recently closed tab without removing it.
    pub fn peek(&self) -> Option<&ClosedTabEntry> {
        self.entries.back()
    }

    /// Removes and returns the entry matching `entry_id` anywhere in the stack (searching
    /// newest-first), preventing concurrent close/reopen interleavings from leaving an already
    /// reopened entry behind when another tab is pushed on top mid-transaction.
    pub fn pop_matching(&mut self, entry_id: u64) -> Option<ClosedTabEntry> {
        let idx = self.entries.iter().rposition(|e| e.entry_id == entry_id)?;
        let popped = self.entries.remove(idx)?;
        self.total_bytes = self.total_bytes.saturating_sub(popped.byte_count());
        Some(popped)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

/// Returns `true` when `name` refers to a remote transport or terminal multiplexer process.
/// Tabs running one of these in the foreground when closed are excluded from [`ClosedLocalTabs`]
/// to avoid restoring remote transcripts into a local shell ("wrong-host" hazard).
pub fn is_remote_or_multiplexer_process(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let base = trimmed
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    if base.is_empty() {
        return false;
    }
    let lower = base.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    matches!(
        stem,
        "ssh"
            | "slogin"
            | "autossh"
            | "mosh"
            | "mosh-client"
            | "limactl"
            | "lima"
            | "telnet"
            | "tmux"
            | "screen"
            | "zellij"
            | "dtach"
            | "abduco"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(idx: usize, payload_len: usize) -> ClosedTabEntry {
        ClosedTabEntry {
            entry_id: 0,
            workspace_id: "ws-1".to_string(),
            tab_index: idx,
            custom_title: Some(format!("Tab {idx}")),
            cwd: Some("/tmp".to_string()),
            cols: 80,
            rows: 24,
            scrollback_ckpt: vec![b'x'; payload_len],
        }
    }

    #[test]
    fn test_lifo_order_and_20_entry_cap() {
        let mut stack = ClosedLocalTabs::new();
        assert!(stack.is_empty());

        for i in 1..=25 {
            stack.push(sample_entry(i, 16));
        }

        assert_eq!(stack.len(), CLOSED_TABS_MAX_ENTRIES);
        assert_eq!(stack.total_bytes(), 20 * 16);

        let top = stack.peek().expect("top entry");
        assert_eq!(top.tab_index, 25);
        assert_eq!(top.custom_title.as_deref(), Some("Tab 25"));

        // Pop all 20 and verify strict LIFO order (25 down to 6; oldest 1..=5 evicted).
        let mut popped_indices = Vec::new();
        while let Some(top_id) = stack.peek().map(|e| e.entry_id) {
            let entry = stack.pop_matching(top_id).expect("pop matching");
            popped_indices.push(entry.tab_index);
        }
        let expected: Vec<usize> = (6..=25).rev().collect();
        assert_eq!(popped_indices, expected);
        assert!(stack.is_empty());
        assert_eq!(stack.total_bytes(), 0);
    }

    #[test]
    fn test_64mib_cap_evicts_oldest_but_keeps_single_oversized_newest() {
        let mut stack = ClosedLocalTabs::with_limits(20, 1024);

        stack.push(sample_entry(1, 400));
        stack.push(sample_entry(2, 400));
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.total_bytes(), 800);

        // Third 400B entry pushes total to 1200B > 1024B -> evicts entry #1, leaving #2 and #3.
        stack.push(sample_entry(3, 400));
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.total_bytes(), 800);
        assert_eq!(stack.peek().unwrap().tab_index, 3);

        // Oversized 2048B entry > 1024B budget -> evicts #2 and #3, keeps newest single entry #4.
        stack.push(sample_entry(4, 2048));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.total_bytes(), 2048);
        assert_eq!(stack.peek().unwrap().tab_index, 4);
    }

    #[test]
    fn test_pop_matching_removes_by_entry_id_and_clear_resets_bytes() {
        let mut stack = ClosedLocalTabs::new();
        let id1 = stack.push(sample_entry(1, 128));
        let id2 = stack.push(sample_entry(2, 256));
        assert_ne!(id1, id2);
        assert_eq!(stack.total_bytes(), 384);

        // Nonexistent ID is rejected without disturbing entries or byte count.
        assert!(stack.pop_matching(u64::MAX).is_none());
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.total_bytes(), 384);

        // Audit P2-01: removing an earlier entry by unique ID succeeds even if a newer entry was
        // pushed concurrently on top, leaving `id2` intact and updating `total_bytes`.
        let popped1 = stack.pop_matching(id1).expect("remove id1 by unique id");
        assert_eq!(popped1.tab_index, 1);
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.total_bytes(), 256);
        assert_eq!(stack.peek().unwrap().entry_id, id2);
        // Second removal of already-removed id1 returns None (never duplicates reopen).
        assert!(stack.pop_matching(id1).is_none());

        // Clear empties remaining stack and resets byte accounting.
        stack.clear();
        assert!(stack.is_empty());
        assert_eq!(stack.total_bytes(), 0);
        assert!(stack.peek().is_none());
    }

    #[test]
    fn test_is_remote_or_multiplexer_process_matrix() {
        for blocked in [
            "ssh",
            "SSH.exe",
            "/usr/bin/ssh",
            "C:\\Windows\\System32\\OpenSSH\\ssh.EXE",
            "slogin",
            "autossh",
            "mosh",
            "mosh-client",
            "limactl",
            "lima",
            "telnet",
            "tmux",
            "screen",
            "zellij",
            "dtach",
            "abduco",
        ] {
            assert!(
                is_remote_or_multiplexer_process(blocked),
                "{blocked:?} should be treated as remote/multiplexer"
            );
        }

        for allowed in ["", "   ", "zsh", "bash", "fish", "cargo", "vim", "claude", "codex"] {
            assert!(
                !is_remote_or_multiplexer_process(allowed),
                "{allowed:?} should be treated as local process"
            );
        }
    }
}
