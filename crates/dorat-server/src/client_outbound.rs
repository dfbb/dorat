use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::protocol::{ServerControl, SnapshotPhase, WireFrame};
use dorat_core::workspace::TabId;
use dorat_vt::FramedSnapshot;
use tokio::sync::Notify;

/// Maximum queued high-priority live frames per client connection before backpressure shedding/eviction.
pub const MAX_OUTBOUND_FRAMES: usize = 4096;
/// Maximum queued high-priority live bytes per client connection before backpressure shedding/eviction (4 MiB).
pub const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
/// Maximum consecutive `high_prio` frames popped while `history_cursors` is non-empty
/// before fairly interleaving one lazy `HistoryRecord` (or `Finish`) chunk.
pub const HISTORY_INTERLEAVE_INTERVAL: usize = 8;
/// Pacing window for remote background `SnapshotPhase::HistoryRecord` streaming.
pub const REMOTE_HISTORY_WINDOW: Duration = Duration::from_millis(20);
/// Maximum `HistoryRecord` payload bytes emitted per remote pacing window (16 KiB).
pub const REMOTE_HISTORY_MAX_BYTES: usize = 16 * 1024;
/// Maximum `HistoryRecord` chunks emitted per remote pacing window.
pub const REMOTE_HISTORY_MAX_CHUNKS: usize = 4;
/// Maximum concurrent in-flight snapshot memory across all connected clients (64 MiB).
pub const MAX_GLOBAL_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Global byte budget capping concurrent in-flight `FramedSnapshot` memory (64 MiB).
#[derive(Debug)]
pub struct SnapshotBudget {
    max_bytes: usize,
    used_bytes: AtomicUsize,
}

impl SnapshotBudget {
    pub fn new(max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_bytes,
            used_bytes: AtomicUsize::new(0),
        })
    }

    pub fn try_acquire(self: &Arc<Self>, bytes: usize) -> Option<SnapshotBudgetLease> {
        let mut cur = self.used_bytes.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(bytes)?;
            if next > self.max_bytes {
                return None;
            }
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(SnapshotBudgetLease {
                        budget: Arc::clone(self),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes.load(Ordering::Acquire)
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

/// RAII lease releasing reserved bytes from `SnapshotBudget` when dropped.
#[derive(Debug)]
pub struct SnapshotBudgetLease {
    budget: Arc<SnapshotBudget>,
    bytes: usize,
}

impl Drop for SnapshotBudgetLease {
    fn drop(&mut self) {
        self.budget
            .used_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Lazy cursor over record-aligned history chunks in a `FramedSnapshot`.
///
/// History chunks are NEVER pre-enqueued into the bounded 4 MiB live queue;
/// `ClientOutbound` lazily pulls the next chunk when `high_prio` is empty or
/// after `HISTORY_INTERLEAVE_INTERVAL` consecutive live frames for fairness.
#[derive(Debug)]
pub struct HistoryCursor {
    pub tab_id: TabId,
    pub sync_id: u64,
    pub snapshot_seq: u64,
    pub snapshot: Arc<FramedSnapshot>,
    pub next_idx: usize,
    _lease: SnapshotBudgetLease,
}

impl HistoryCursor {
    pub fn new(
        tab_id: TabId,
        sync_id: u64,
        snapshot_seq: u64,
        snapshot: Arc<FramedSnapshot>,
        lease: SnapshotBudgetLease,
    ) -> Self {
        Self {
            tab_id,
            sync_id,
            snapshot_seq,
            snapshot,
            next_idx: 0,
            _lease: lease,
        }
    }

    pub fn remaining_chunks(&self) -> usize {
        self.snapshot.history_ranges.len().saturating_sub(self.next_idx)
    }
}

pub(crate) fn approx_frame_bytes(frame: &WireFrame) -> usize {
    match frame {
        WireFrame::ControlJson(s) => 1 + s.len(),
        WireFrame::PtyInput { tab_id, data } => 3 + tab_id.len() + data.len(),
        WireFrame::PtyOutput { tab_id, data, .. } => 11 + tab_id.len() + data.len(),
        WireFrame::PtyResizeEvent { tab_id, .. } => 23 + tab_id.len(),
        WireFrame::SnapshotChunk { tab_id, data, .. } => 20 + tab_id.len() + data.len(),
        WireFrame::FormatterSync { tab_id, data, .. } => 23 + tab_id.len() + data.len(),
        WireFrame::AttachmentUpload {
            tab_id,
            filename_hint,
            data,
            ..
        } => 13 + tab_id.len() + filename_hint.len() + data.len(),
    }
}

/// Per-connection token-window pacer for remote background `SnapshotPhase::HistoryRecord`
/// streaming, limiting bursts to [`REMOTE_HISTORY_MAX_BYTES`] (16 KiB) and
/// [`REMOTE_HISTORY_MAX_CHUNKS`] (4) per [`REMOTE_HISTORY_WINDOW`] (20 ms) while never
/// delaying `high_prio` live frames.
#[derive(Debug, Clone, Default)]
pub struct RemoteHistoryPacer {
    window_start: Option<tokio::time::Instant>,
    bytes_in_window: usize,
    chunks_in_window: usize,
}

impl RemoteHistoryPacer {
    pub fn new() -> Self {
        Self::default()
    }

    fn refresh_window(&mut self, now: tokio::time::Instant) {
        if let Some(start) = self.window_start
            && now.saturating_duration_since(start) >= REMOTE_HISTORY_WINDOW
        {
            self.window_start = None;
            self.bytes_in_window = 0;
            self.chunks_in_window = 0;
        }
    }

    /// Returns `Some(deadline)` if the current pacing window's byte or chunk budget is
    /// exhausted and further `HistoryRecord` frames must wait until `deadline`.
    pub fn next_allowed_at(&mut self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.refresh_window(now);
        if self.bytes_in_window >= REMOTE_HISTORY_MAX_BYTES
            || self.chunks_in_window >= REMOTE_HISTORY_MAX_CHUNKS
        {
            self.window_start.map(|start| start + REMOTE_HISTORY_WINDOW)
        } else {
            None
        }
    }

    /// Records one emitted `SnapshotPhase::HistoryRecord` chunk against the current window.
    pub fn record_history_chunk(&mut self, payload_bytes: usize, now: tokio::time::Instant) {
        self.refresh_window(now);
        if self.window_start.is_none() {
            self.window_start = Some(now);
        }
        self.bytes_in_window = self.bytes_in_window.saturating_add(payload_bytes);
        self.chunks_in_window = self.chunks_in_window.saturating_add(1);
    }
}

struct OutboundState {
    high_prio: VecDeque<(WireFrame, usize)>,
    high_prio_bytes: usize,
    pending_ready_count: usize,
    history_cursors: VecDeque<HistoryCursor>,
    consecutive_high_prio: usize,
    lagged_tabs: HashSet<TabId>,
    closing_frame: Option<WireFrame>,
    closed: bool,
    evicted: bool,
    graceful_shutdown: bool,
}

struct OutboundShared {
    state: Mutex<OutboundState>,
    notify: Notify,
    max_frames: usize,
    max_bytes: usize,
}

/// Close semantics for [`ClientSender::close`].
#[derive(Debug, Clone)]
pub enum CloseMode {
    /// Close immediately with no final frame; clears queued live/history frames and preserves any existing `closing_frame`.
    Immediate,
    /// Close after flushing a final control frame (e.g. protocol mismatch `Error` or `ShutdownServer` ack).
    WithFrame(WireFrame),
    /// Atomically mark graceful server shutdown (`is_graceful_shutdown() == true` -> WS `CloseCode::Away` 1001)
    /// and close after flushing an optional final frame (e.g. `ServerShuttingDown`).
    /// No-op returning `false` if already closed or evicted.
    Graceful(Option<WireFrame>),
}

/// Producer handle for pushing frames and lazy snapshot cursors to a client connection.
///
/// All methods are synchronous and non-blocking so they can be invoked while holding
/// `TabInner` lock to guarantee `SnapshotPhase::Ready` precedes live `seq > snapshot_seq`.
#[derive(Clone)]
pub struct ClientSender {
    shared: Arc<OutboundShared>,
}

/// Consumer handle owned by a connection writer task (IPC/WS) or test harness.
///
/// Prioritizes `high_prio` frames while fairly interleaving lazy `HistoryCursor`
/// chunks every `HISTORY_INTERLEAVE_INTERVAL` consecutive live frames.
pub struct ClientOutbound {
    shared: Arc<OutboundShared>,
}

/// Creates a paired `(ClientSender, ClientOutbound)` with the default 4096-frame / 4 MiB live caps.
pub fn create_client_outbound() -> (ClientSender, ClientOutbound) {
    create_client_outbound_with_limits(MAX_OUTBOUND_FRAMES, MAX_OUTBOUND_BYTES)
}

/// Creates a paired `(ClientSender, ClientOutbound)` with explicit live queue bounds.
pub fn create_client_outbound_with_limits(
    max_frames: usize,
    max_bytes: usize,
) -> (ClientSender, ClientOutbound) {
    let shared = Arc::new(OutboundShared {
        state: Mutex::new(OutboundState {
            high_prio: VecDeque::new(),
            high_prio_bytes: 0,
            pending_ready_count: 0,
            history_cursors: VecDeque::new(),
            consecutive_high_prio: 0,
            lagged_tabs: HashSet::new(),
            closing_frame: None,
            closed: false,
            evicted: false,
            graceful_shutdown: false,
        }),
        notify: Notify::new(),
        max_frames,
        max_bytes,
    });
    (
        ClientSender {
            shared: Arc::clone(&shared),
        },
        ClientOutbound { shared },
    )
}

impl ClientSender {
    fn is_initial_sync_frame(frame: &WireFrame) -> bool {
        matches!(
            frame,
            WireFrame::SnapshotChunk { .. } | WireFrame::FormatterSync { .. }
        )
    }

    fn is_ready_chunk(frame: &WireFrame) -> bool {
        matches!(
            frame,
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                ..
            }
        )
    }

    fn frame_tab_id(frame: &WireFrame) -> Option<&str> {
        match frame {
            WireFrame::PtyOutput { tab_id, .. }
            | WireFrame::PtyResizeEvent { tab_id, .. }
            | WireFrame::SnapshotChunk { tab_id, .. }
            | WireFrame::FormatterSync { tab_id, .. } => Some(tab_id.as_str()),
            WireFrame::ControlJson(_)
            | WireFrame::PtyInput { .. }
            | WireFrame::AttachmentUpload { .. } => None,
        }
    }

    fn live_tab_frame_id(frame: &WireFrame) -> Option<&str> {
        match frame {
            WireFrame::PtyOutput { tab_id, .. } | WireFrame::PtyResizeEvent { tab_id, .. } => {
                Some(tab_id.as_str())
            }
            _ => None,
        }
    }

    fn can_fit_locked(shared: &OutboundShared, state: &OutboundState, live_cost: usize) -> bool {
        state.high_prio.len() < shared.max_frames
            && (live_cost == 0
                || state.high_prio_bytes.saturating_add(live_cost) <= shared.max_bytes)
    }

    fn push_unchecked_locked(state: &mut OutboundState, frame: WireFrame, live_cost: usize) {
        if Self::is_ready_chunk(&frame) {
            state.pending_ready_count = state.pending_ready_count.saturating_add(1);
        }
        state.high_prio.push_back((frame, live_cost));
        state.high_prio_bytes = state.high_prio_bytes.saturating_add(live_cost);
    }

    /// Drops all queued frames and lazy history cursors belonging to `tab_id`.
    fn drop_tab_frames_locked(state: &mut OutboundState, tab_id: &str) {
        let mut retained = VecDeque::with_capacity(state.high_prio.len());
        while let Some((frame, cost)) = state.high_prio.pop_front() {
            if Self::frame_tab_id(&frame) == Some(tab_id) {
                state.high_prio_bytes = state.high_prio_bytes.saturating_sub(cost);
                if Self::is_ready_chunk(&frame) {
                    state.pending_ready_count = state.pending_ready_count.saturating_sub(1);
                }
            } else {
                retained.push_back((frame, cost));
            }
        }
        state.high_prio = retained;
        state.history_cursors.retain(|c| c.tab_id != tab_id);
    }

    /// Sheds all tabs that currently have live `PtyOutput`/`PtyResizeEvent` frames queued
    /// (excluding `skip_tab_id`), marking each lagged and releasing their snapshot budgets.
    fn shed_live_tabs_locked(state: &mut OutboundState, skip_tab_id: Option<&str>) -> Vec<TabId> {
        let mut shed_tabs = Vec::new();
        let mut seen = HashSet::new();
        for (frame, _) in &state.high_prio {
            if let Some(tid) = Self::live_tab_frame_id(frame)
                && skip_tab_id != Some(tid)
                && seen.insert(tid.to_string())
            {
                shed_tabs.push(tid.to_string());
            }
        }
        for tid in &shed_tabs {
            Self::drop_tab_frames_locked(state, tid);
            state.lagged_tabs.insert(tid.clone());
        }
        shed_tabs
    }

    fn build_resync_frame(tab_id: &str, reason: &str) -> Option<(WireFrame, usize)> {
        let resync = ServerControl::ResyncRequired {
            tab_id: tab_id.to_string(),
            reason: reason.to_string(),
            oldest_available_seq: None,
        };
        let frame = WireFrame::server_control(&resync).ok()?;
        let cost = approx_frame_bytes(&frame);
        Some((frame, cost))
    }

    /// Enqueues `ResyncRequired` notices for a list of shed tabs if headroom permits,
    /// collapsing to a single wildcard `tab_id: ""` notice if individual frames won't all fit.
    /// Returns `false` if even a single wildcard `ResyncRequired` cannot fit.
    fn enqueue_resync_notices_locked(
        shared: &OutboundShared,
        state: &mut OutboundState,
        tab_ids: &[TabId],
        reason: &str,
    ) -> bool {
        if tab_ids.is_empty() {
            return true;
        }
        let mut encoded = Vec::with_capacity(tab_ids.len());
        let mut total_cost = 0usize;
        for tid in tab_ids {
            if let Some((f, c)) = Self::build_resync_frame(tid, reason) {
                total_cost = total_cost.saturating_add(c);
                encoded.push((f, c));
            }
        }
        if state.high_prio.len().saturating_add(encoded.len()) <= shared.max_frames
            && state.high_prio_bytes.saturating_add(total_cost) <= shared.max_bytes
        {
            for (f, c) in encoded {
                Self::push_unchecked_locked(state, f, c);
            }
            return true;
        }
        if let Some((wildcard, c)) = Self::build_resync_frame("", reason)
            && Self::can_fit_locked(shared, state, c)
        {
            Self::push_unchecked_locked(state, wildcard, c);
            return true;
        }
        false
    }

    fn evict_connection_locked(state: &mut OutboundState, overflow_tab_id: Option<&str>) {
        state.evicted = true;
        state.high_prio.clear();
        state.high_prio_bytes = 0;
        state.pending_ready_count = 0;
        // Drop any in-flight history cursors immediately to release global snapshot budget.
        state.history_cursors.clear();
        state.consecutive_high_prio = 0;
        let resync = ServerControl::ResyncRequired {
            tab_id: overflow_tab_id.unwrap_or_default().to_string(),
            reason: "slow client outbound queue overflow".to_string(),
            oldest_available_seq: None,
        };
        state.closing_frame = WireFrame::server_control(&resync).ok();
    }

    fn push_high_prio_locked(
        shared: &OutboundShared,
        state: &mut OutboundState,
        frame: WireFrame,
        overflow_tab_id: Option<&str>,
    ) -> bool {
        if state.closed || state.evicted {
            return false;
        }

        // 1. Live per-tab data plane (`PtyOutput` / `PtyResizeEvent`):
        //    on overflow, shed THAT tab only and emit `ResyncRequired { tab_id }` instead of
        //    killing the entire client connection for a noisy background tab.
        if let Some(tab_id_str) = Self::live_tab_frame_id(&frame) {
            let tab_id = tab_id_str.to_string();
            if state.lagged_tabs.contains(&tab_id) {
                return false;
            }
            let cost = approx_frame_bytes(&frame);
            if Self::can_fit_locked(shared, state, cost) {
                Self::push_unchecked_locked(state, frame, cost);
                return true;
            }

            Self::drop_tab_frames_locked(state, &tab_id);
            state.lagged_tabs.insert(tab_id.clone());

            let mut shed_list = vec![tab_id.clone()];
            if Self::enqueue_resync_notices_locked(
                shared,
                state,
                &shed_list,
                "slow client tab queue overflow",
            ) {
                return false;
            }

            // Another noisy tab filled the queue; shed other live tabs too before evicting.
            let other_shed = Self::shed_live_tabs_locked(state, Some(&tab_id));
            shed_list.extend(other_shed);
            if Self::enqueue_resync_notices_locked(
                shared,
                state,
                &shed_list,
                "slow client tab queue overflow",
            ) {
                return false;
            }

            // Even after shedding all live output, control frames exceed queue limits -> evict.
            Self::evict_connection_locked(state, Some(&tab_id));
            return false;
        }

        // 2. Initial sync frames (`SnapshotChunk` / `FormatterSync`):
        //    bypass the 4 MiB live-stream `max_bytes` quota (`live_cost = 0`) so wide/colorful
        //    initial sync frames never trigger an infinite eviction-reconnect loop.
        if Self::is_initial_sync_frame(&frame) {
            if Self::can_fit_locked(shared, state, 0) {
                Self::push_unchecked_locked(state, frame, 0);
                return true;
            }
            let shed = Self::shed_live_tabs_locked(state, overflow_tab_id);
            if Self::can_fit_locked(shared, state, 0) {
                Self::push_unchecked_locked(state, frame, 0);
                let _ = Self::enqueue_resync_notices_locked(
                    shared,
                    state,
                    &shed,
                    "slow client tab queue overflow",
                );
                return true;
            }
            Self::evict_connection_locked(state, overflow_tab_id);
            return false;
        }

        // 3. Control frames: shed live `PtyOutput`/`PtyResizeEvent` first; only evict the
        //    entire connection if control frames still exceed limits after shedding live output.
        let cost = approx_frame_bytes(&frame);
        if Self::can_fit_locked(shared, state, cost) {
            Self::push_unchecked_locked(state, frame, cost);
            return true;
        }

        let shed = Self::shed_live_tabs_locked(state, None);
        if Self::can_fit_locked(shared, state, cost) {
            Self::push_unchecked_locked(state, frame, cost);
            let _ = Self::enqueue_resync_notices_locked(
                shared,
                state,
                &shed,
                "slow client tab queue overflow",
            );
            return true;
        }

        Self::evict_connection_locked(state, overflow_tab_id);
        false
    }

    /// Enqueues a high-priority frame (control, live output, live resize, Ready, FormatterSync).
    /// Returns `false` if the client is closed/evicted or the target tab was shed for backpressure.
    pub fn enqueue_high_prio(&self, frame: WireFrame, overflow_tab_id: Option<&str>) -> bool {
        let ok = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            Self::push_high_prio_locked(&self.shared, &mut state, frame, overflow_tab_id)
        };
        self.shared.notify.notify_waiters();
        ok
    }

    /// Enqueues a JSON control frame on the high-priority queue.
    pub fn enqueue_control(&self, msg: &ServerControl) -> bool {
        match WireFrame::server_control(msg) {
            Ok(frame) => self.enqueue_high_prio(frame, None),
            Err(e) => {
                tracing::error!(error = %e, "failed to serialize ServerControl frame");
                false
            }
        }
    }

    /// Atomically clears stale frames/lagged state for `tab_id`, enqueues `SnapshotPhase::Ready`
    /// into `high_prio` (bypassing the 4 MiB live byte cap), and registers the lazy `HistoryCursor`.
    pub fn enqueue_snapshot_ready_and_history(
        &self,
        tab_id: &str,
        ready_frame: WireFrame,
        cursor: HistoryCursor,
    ) -> bool {
        let ok = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.evicted {
                false
            } else {
                state.lagged_tabs.remove(tab_id);
                Self::drop_tab_frames_locked(&mut state, tab_id);
                if Self::push_high_prio_locked(
                    &self.shared,
                    &mut state,
                    ready_frame,
                    Some(tab_id),
                ) {
                    state.history_cursors.push_back(cursor);
                    true
                } else {
                    // Evicted: `cursor` is dropped here, releasing SnapshotBudgetLease.
                    false
                }
            }
        };
        self.shared.notify.notify_waiters();
        ok
    }

    /// Clears stale frames/lagged state for `tab_id` and enqueues `FormatterSync`
    /// (bypassing the 4 MiB live byte cap).
    pub fn enqueue_formatter_sync(&self, tab_id: &str, frame: WireFrame) -> bool {
        let ok = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.evicted {
                false
            } else {
                state.lagged_tabs.remove(tab_id);
                Self::drop_tab_frames_locked(&mut state, tab_id);
                Self::push_high_prio_locked(&self.shared, &mut state, frame, Some(tab_id))
            }
        };
        self.shared.notify.notify_waiters();
        ok
    }

    /// Returns the actual remaining `(frames, bytes)` headroom in `high_prio`.
    pub fn remaining_high_prio_headroom(&self) -> (usize, usize) {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.evicted {
            return (0, 0);
        }
        (
            self.shared.max_frames.saturating_sub(state.high_prio.len()),
            self.shared
                .max_bytes
                .saturating_sub(state.high_prio_bytes),
        )
    }

    /// Atomically enqueues incremental catch-up frames ONLY if they fit within the actual
    /// remaining `high_prio` frame and byte headroom. Returns `false` without evicting if
    /// headroom is insufficient so the caller can fall back to full Snapshot/FormatterSync.
    pub fn enqueue_catchup_frames(&self, tab_id: &str, frames: Vec<WireFrame>) -> bool {
        let ok = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.evicted {
                false
            } else {
                let needed_frames = frames.len();
                let needed_bytes: usize = frames
                    .iter()
                    .map(|f| {
                        if Self::is_initial_sync_frame(f) {
                            0
                        } else {
                            approx_frame_bytes(f)
                        }
                    })
                    .sum();
                let rem_frames = self.shared.max_frames.saturating_sub(state.high_prio.len());
                let rem_bytes = self
                    .shared
                    .max_bytes
                    .saturating_sub(state.high_prio_bytes);
                if needed_frames > rem_frames || needed_bytes > rem_bytes {
                    false
                } else {
                    state.lagged_tabs.remove(tab_id);
                    state.history_cursors.retain(|c| c.tab_id != tab_id);
                    for frame in frames {
                        let cost = if Self::is_initial_sync_frame(&frame) {
                            0
                        } else {
                            approx_frame_bytes(&frame)
                        };
                        Self::push_unchecked_locked(&mut state, frame, cost);
                    }
                    true
                }
            }
        };
        if ok {
            self.shared.notify.notify_waiters();
        }
        ok
    }

    /// Cancels any in-flight lazy history cursor for `tab_id`, immediately releasing its snapshot budget.
    pub fn cancel_history_for_tab(&self, tab_id: &str) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.history_cursors.retain(|c| c.tab_id != tab_id);
        state.lagged_tabs.remove(tab_id);
    }

    /// Returns whether `tab_id` is currently marked lagged pending client re-attach.
    pub fn is_tab_lagged(&self, tab_id: &str) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lagged_tabs.contains(tab_id)
    }

    fn clear_queues_locked(state: &mut OutboundState) {
        state.high_prio.clear();
        state.high_prio_bytes = 0;
        state.pending_ready_count = 0;
        state.history_cursors.clear();
        state.consecutive_high_prio = 0;
        state.lagged_tabs.clear();
    }

    /// Closes the outbound stream according to `mode`, dropping queued frames and history cursors
    /// (releasing snapshot budget leases). Returns `false` if already closed or evicted.
    pub fn close(&self, mode: CloseMode) -> bool {
        let (changed, notify) = match mode {
            CloseMode::Immediate => {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let was_open = !state.closed && !state.evicted;
                state.closed = true;
                Self::clear_queues_locked(&mut state);
                (was_open, true)
            }
            CloseMode::WithFrame(frame) => {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let was_open = !state.closed && !state.evicted;
                state.closed = true;
                Self::clear_queues_locked(&mut state);
                state.closing_frame = Some(frame);
                (was_open, true)
            }
            CloseMode::Graceful(final_frame) => {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed || state.evicted {
                    (false, false)
                } else {
                    state.graceful_shutdown = true;
                    state.closed = true;
                    Self::clear_queues_locked(&mut state);
                    if final_frame.is_some() {
                        state.closing_frame = final_frame;
                    }
                    (true, true)
                }
            }
        };
        if notify {
            self.shared.notify.notify_waiters();
        }
        changed
    }

    pub fn is_closed_or_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed || state.evicted
    }

    pub fn is_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.evicted
    }

    pub fn is_graceful_shutdown(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.graceful_shutdown
    }
}

enum PullOutcome {
    Frame(WireFrame),
    Empty,
    PacedHistory,
    Closed,
}

impl ClientOutbound {
    fn ready_history_cursor_idx_locked(state: &OutboundState) -> Option<usize> {
        if state.history_cursors.is_empty() {
            return None;
        }
        if state.pending_ready_count == 0 {
            return Some(0);
        }
        state.history_cursors.iter().position(|cursor| {
            !state.high_prio.iter().any(|(f, _)| {
                matches!(
                    f,
                    WireFrame::SnapshotChunk {
                        tab_id,
                        sync_id,
                        phase: SnapshotPhase::Ready,
                        ..
                    } if *tab_id == cursor.tab_id && *sync_id == cursor.sync_id
                )
            })
        })
    }

    fn poll_next_history_locked(state: &mut OutboundState) -> Option<WireFrame> {
        let ready_idx = Self::ready_history_cursor_idx_locked(state)?;

        if let Some(cursor) = state.history_cursors.get_mut(ready_idx)
            && let Some(chunk_slice) = cursor.snapshot.history_chunk(cursor.next_idx)
        {
            let data = Bytes::copy_from_slice(chunk_slice);
            cursor.next_idx += 1;
            return Some(WireFrame::SnapshotChunk {
                tab_id: cursor.tab_id.clone(),
                sync_id: cursor.sync_id,
                snapshot_seq: cursor.snapshot_seq,
                phase: SnapshotPhase::HistoryRecord,
                data,
            });
        }

        // All history records emitted: remove cursor (releasing SnapshotBudgetLease) and send Finish.
        let finished = state.history_cursors.remove(ready_idx)?;
        Some(WireFrame::SnapshotChunk {
            tab_id: finished.tab_id,
            sync_id: finished.sync_id,
            snapshot_seq: finished.snapshot_seq,
            phase: SnapshotPhase::Finish,
            data: Bytes::new(),
        })
    }

    fn poll_pull_locked_with_history(
        state: &mut OutboundState,
        allow_history_record: bool,
    ) -> PullOutcome {
        if state.evicted || state.closed {
            if let Some(final_frame) = state.closing_frame.take() {
                return PullOutcome::Frame(final_frame);
            }
            return PullOutcome::Closed;
        }

        // Fair interleaving: after K consecutive high_prio frames while lazy history is
        // queued (and its Ready frame has already been emitted), emit 1 history chunk
        // (or Finish) so continuous output can never starve scrollback or leak snapshot budget.
        if allow_history_record
            && state.consecutive_high_prio >= HISTORY_INTERLEAVE_INTERVAL
            && let Some(hist_frame) = Self::poll_next_history_locked(state)
        {
            state.consecutive_high_prio = 0;
            return PullOutcome::Frame(hist_frame);
        }

        if let Some((frame, cost)) = state.high_prio.pop_front() {
            state.high_prio_bytes = state.high_prio_bytes.saturating_sub(cost);
            if ClientSender::is_ready_chunk(&frame) {
                state.pending_ready_count = state.pending_ready_count.saturating_sub(1);
            }
            if !state.history_cursors.is_empty() {
                state.consecutive_high_prio = state.consecutive_high_prio.saturating_add(1);
            } else {
                state.consecutive_high_prio = 0;
            }
            return PullOutcome::Frame(frame);
        }

        if allow_history_record {
            if let Some(hist_frame) = Self::poll_next_history_locked(state) {
                state.consecutive_high_prio = 0;
                return PullOutcome::Frame(hist_frame);
            }
            state.consecutive_high_prio = 0;
            return PullOutcome::Empty;
        }

        if let Some(ready_idx) = Self::ready_history_cursor_idx_locked(state) {
            if state.history_cursors[ready_idx].remaining_chunks() > 0 {
                return PullOutcome::PacedHistory;
            }
            if let Some(finished) = state.history_cursors.remove(ready_idx) {
                state.consecutive_high_prio = 0;
                return PullOutcome::Frame(WireFrame::SnapshotChunk {
                    tab_id: finished.tab_id,
                    sync_id: finished.sync_id,
                    snapshot_seq: finished.snapshot_seq,
                    phase: SnapshotPhase::Finish,
                    data: Bytes::new(),
                });
            }
        }

        state.consecutive_high_prio = 0;
        PullOutcome::Empty
    }

    /// Asynchronously waits for the next outbound frame, prioritizing live frames over
    /// lazy history records. Returns `None` once the connection is closed or evicted (after
    /// delivering any final `ResyncRequired` / `Error` frame).
    pub async fn next_frame(&mut self) -> Option<WireFrame> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            // Register waiter BEFORE inspecting state to avoid missed wakeups.
            notified.as_mut().enable();

            let outcome = {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                Self::poll_pull_locked_with_history(&mut state, true)
            };

            match outcome {
                PullOutcome::Frame(f) => return Some(f),
                PullOutcome::Closed => return None,
                PullOutcome::Empty | PullOutcome::PacedHistory => {
                    notified.await;
                }
            }
        }
    }

    /// Non-blocking single frame pull (useful for deterministic unit tests and draining).
    pub fn try_next_frame(&mut self) -> Option<WireFrame> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match Self::poll_pull_locked_with_history(&mut state, true) {
            PullOutcome::Frame(f) => Some(f),
            PullOutcome::Empty | PullOutcome::PacedHistory | PullOutcome::Closed => None,
        }
    }

    /// Asynchronously waits for the next outbound frame with an optional remote background
    /// `SnapshotPhase::HistoryRecord` pacing gate.
    ///
    /// High-priority live frames (`ControlJson`, `PtyOutput`, `PtyResizeEvent`,
    /// `SnapshotPhase::Ready`, `FormatterSync`) and close notifications are NEVER throttled
    /// and immediately wake this call even while a `HistoryRecord` pacing sleep is pending.
    pub async fn next_frame_with_history_gate(
        &self,
        pace_history: bool,
        history_budget: &mut RemoteHistoryPacer,
    ) -> Option<WireFrame> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            // Register waiter BEFORE inspecting state to avoid missed wakeups.
            notified.as_mut().enable();

            let now = tokio::time::Instant::now();
            let pace_deadline = if pace_history {
                history_budget.next_allowed_at(now)
            } else {
                None
            };
            let allow_history = pace_deadline.is_none();

            let outcome = {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                Self::poll_pull_locked_with_history(&mut state, allow_history)
            };

            match outcome {
                PullOutcome::Frame(frame) => {
                    if pace_history
                        && let WireFrame::SnapshotChunk {
                            phase: SnapshotPhase::HistoryRecord,
                            data,
                            ..
                        } = &frame
                    {
                        history_budget.record_history_chunk(data.len(), now);
                    }
                    return Some(frame);
                }
                PullOutcome::Closed => return None,
                PullOutcome::Empty => {
                    notified.await;
                }
                PullOutcome::PacedHistory => {
                    if let Some(deadline) = pace_deadline {
                        tokio::select! {
                            biased;
                            _ = notified => {}
                            _ = tokio::time::sleep_until(deadline) => {}
                        }
                    } else {
                        notified.await;
                    }
                }
            }
        }
    }

    /// Non-blocking single frame pull honoring the remote `HistoryRecord` pacing gate.
    pub fn try_next_frame_with_history_gate(
        &self,
        pace_history: bool,
        history_budget: &mut RemoteHistoryPacer,
    ) -> Option<WireFrame> {
        let now = tokio::time::Instant::now();
        let allow_history = !pace_history || history_budget.next_allowed_at(now).is_none();
        let frame = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            match Self::poll_pull_locked_with_history(&mut state, allow_history) {
                PullOutcome::Frame(f) => Some(f),
                PullOutcome::Empty | PullOutcome::PacedHistory | PullOutcome::Closed => None,
            }
        };
        if pace_history
            && let Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::HistoryRecord,
                data,
                ..
            }) = &frame
        {
            history_budget.record_history_chunk(data.len(), now);
        }
        frame
    }

    pub fn is_closed(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.closed || state.evicted) && state.closing_frame.is_none()
    }

    pub fn is_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.evicted
    }

    pub fn is_graceful_shutdown(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.graceful_shutdown
    }

    pub fn high_prio_len(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.high_prio.len()
    }

    pub fn high_prio_bytes(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.high_prio_bytes
    }

    pub fn pending_history_chunks(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .history_cursors
            .iter()
            .map(HistoryCursor::remaining_chunks)
            .sum()
    }

    pub fn has_pending_history(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        !state.history_cursors.is_empty()
    }
}


#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use dorat_core::protocol::{ServerControl, SnapshotPhase, WireFrame};
    use dorat_vt::FramedSnapshot;

    use super::{
        CloseMode, HISTORY_INTERLEAVE_INTERVAL, HistoryCursor, REMOTE_HISTORY_MAX_BYTES,
        REMOTE_HISTORY_MAX_CHUNKS, REMOTE_HISTORY_WINDOW, RemoteHistoryPacer, SnapshotBudget,
        create_client_outbound, create_client_outbound_with_limits,
    };

    fn make_snapshot(chunk_sizes: &[usize]) -> Arc<FramedSnapshot> {
        let mut raw = vec![b'R'; 16];
        let mut history_ranges = Vec::with_capacity(chunk_sizes.len());
        for (i, &size) in chunk_sizes.iter().enumerate() {
            let start = raw.len();
            raw.resize(start + size, b'A'.wrapping_add(i as u8));
            history_ranges.push(start..raw.len());
        }
        Arc::new(FramedSnapshot {
            raw: Arc::from(raw.into_boxed_slice()),
            ready_range: 0..16,
            history_ranges,
        })
    }

    fn make_ready(tab_id: &str, sync_id: u64, seq: u64) -> WireFrame {
        WireFrame::SnapshotChunk {
            tab_id: tab_id.to_string(),
            sync_id,
            snapshot_seq: seq,
            phase: SnapshotPhase::Ready,
            data: Bytes::from_static(b"ready"),
        }
    }

    fn make_output(tab_id: &str, seq: u64, payload_len: usize) -> WireFrame {
        WireFrame::PtyOutput {
            tab_id: tab_id.to_string(),
            seq,
            data: Bytes::from(vec![b'x'; payload_len]),
        }
    }

    fn decode_control(frame: WireFrame) -> ServerControl {
        match frame {
            WireFrame::ControlJson(json) => {
                serde_json::from_str(&json).expect("valid ServerControl JSON")
            }
            other => panic!("expected ControlJson, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_budget_enforces_cap_overflow_and_raii_release() {
        let budget = SnapshotBudget::new(100);
        let lease_a = budget.try_acquire(60).expect("first lease fits");
        assert_eq!(budget.used_bytes(), 60);
        assert_eq!(budget.max_bytes(), 100);

        assert!(budget.try_acquire(41).is_none());
        assert!(budget.try_acquire(usize::MAX).is_none());
        assert_eq!(budget.used_bytes(), 60);

        let lease_b = budget.try_acquire(40).expect("exact cap lease fits");
        assert_eq!(budget.used_bytes(), 100);
        assert!(budget.try_acquire(1).is_none());

        drop(lease_a);
        assert_eq!(budget.used_bytes(), 40);
        drop(lease_b);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn remote_history_pacer_caps_chunks_and_bytes_per_window() {
        assert_eq!(REMOTE_HISTORY_WINDOW, Duration::from_millis(20));
        assert_eq!(REMOTE_HISTORY_MAX_CHUNKS, 4);
        assert_eq!(REMOTE_HISTORY_MAX_BYTES, 16 * 1024);

        // Chunk-count cap (4 chunks of 1 KiB).
        let mut pacer = RemoteHistoryPacer::new();
        let t0 = tokio::time::Instant::now();
        for _ in 0..4 {
            assert_eq!(pacer.next_allowed_at(t0), None);
            pacer.record_history_chunk(1024, t0);
        }
        assert_eq!(pacer.next_allowed_at(t0), Some(t0 + Duration::from_millis(20)));
        tokio::time::advance(Duration::from_millis(19)).await;
        assert!(pacer.next_allowed_at(tokio::time::Instant::now()).is_some());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(pacer.next_allowed_at(tokio::time::Instant::now()), None);

        // Byte-budget cap (2 x 10 KiB chunks exceed 16 KiB).
        let mut byte_pacer = RemoteHistoryPacer::new();
        let t1 = tokio::time::Instant::now();
        byte_pacer.record_history_chunk(10 * 1024, t1);
        assert_eq!(byte_pacer.next_allowed_at(t1), None);
        byte_pacer.record_history_chunk(10 * 1024, t1);
        assert_eq!(
            byte_pacer.next_allowed_at(t1),
            Some(t1 + Duration::from_millis(20))
        );
        tokio::time::advance(Duration::from_millis(20)).await;
        assert_eq!(byte_pacer.next_allowed_at(tokio::time::Instant::now()), None);
    }

    #[test]
    fn ready_precedes_history_interleaves_fairly_and_releases_lease_on_finish() {
        assert_eq!(HISTORY_INTERLEAVE_INTERVAL, 8);
        let (sender, mut outbound) = create_client_outbound();
        let budget = SnapshotBudget::new(4096);
        let snap = make_snapshot(&[12, 12]);
        let snap_bytes = snap.raw.len();
        let lease = budget.try_acquire(snap_bytes).expect("lease");
        let cursor = HistoryCursor::new("t1".to_string(), 7, 42, snap, lease);

        assert!(sender.enqueue_snapshot_ready_and_history("t1", make_ready("t1", 7, 42), cursor));
        for seq in 43..55 {
            assert!(sender.enqueue_high_prio(make_output("t1", seq, 4), Some("t1")));
        }
        assert_eq!(budget.used_bytes(), snap_bytes);
        assert_eq!(outbound.pending_history_chunks(), 2);

        // Ready is always emitted before any HistoryRecord.
        assert!(matches!(
            outbound.try_next_frame(),
            Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                sync_id: 7,
                snapshot_seq: 42,
                ..
            })
        ));

        let mut consecutive_live = 0;
        let mut history_seen = 0;
        let mut finish_seen = false;
        while let Some(frame) = outbound.try_next_frame() {
            match frame {
                WireFrame::PtyOutput { .. } => {
                    consecutive_live += 1;
                    assert!(
                        consecutive_live <= 8 || finish_seen,
                        "live output starved history past interval 8"
                    );
                }
                WireFrame::SnapshotChunk {
                    phase: SnapshotPhase::HistoryRecord,
                    data,
                    ..
                } => {
                    consecutive_live = 0;
                    assert_eq!(data.len(), 12);
                    history_seen += 1;
                }
                WireFrame::SnapshotChunk {
                    phase: SnapshotPhase::Finish,
                    ..
                } => {
                    consecutive_live = 0;
                    finish_seen = true;
                    assert_eq!(budget.used_bytes(), 0);
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(history_seen, 2);
        assert!(finish_seen);
        assert!(!outbound.has_pending_history());
        assert_eq!(budget.used_bytes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn history_gate_preempts_for_live_frame_and_close_and_skips_delay_on_empty_finish() {
        let (sender, outbound) = create_client_outbound();
        let budget = SnapshotBudget::new(64 * 1024);

        // Zero-chunk cursor emits Ready then Finish immediately even when pacer budget is spent.
        let empty_snap = make_snapshot(&[]);
        let empty_lease = budget.try_acquire(16).expect("lease");
        let empty_cursor = HistoryCursor::new("empty".to_string(), 1, 1, empty_snap, empty_lease);
        assert!(sender.enqueue_snapshot_ready_and_history(
            "empty",
            make_ready("empty", 1, 1),
            empty_cursor
        ));
        let mut pacer = RemoteHistoryPacer::new();
        let now = tokio::time::Instant::now();
        for _ in 0..4 {
            pacer.record_history_chunk(1024, now);
        }
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut pacer),
            Some(WireFrame::SnapshotChunk { phase: SnapshotPhase::Ready, .. })
        ));
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut pacer),
            Some(WireFrame::SnapshotChunk { phase: SnapshotPhase::Finish, .. })
        ));
        assert_eq!(budget.used_bytes(), 0);

        // Live frame wakes pending paced history sleep immediately.
        let snap = make_snapshot(&[1024]);
        let lease = budget.try_acquire(1040).expect("lease");
        let cursor = HistoryCursor::new("t1".to_string(), 2, 10, snap, lease);
        assert!(sender.enqueue_snapshot_ready_and_history("t1", make_ready("t1", 2, 10), cursor));
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut pacer),
            Some(WireFrame::SnapshotChunk { phase: SnapshotPhase::Ready, .. })
        ));

        let sender_live = sender.clone();
        let wake_live = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            sender_live.enqueue_high_prio(make_output("t1", 11, 4), Some("t1"));
        });
        let start = tokio::time::Instant::now();
        let frame = outbound
            .next_frame_with_history_gate(true, &mut pacer)
            .await
            .expect("live frame preempts pacing sleep");
        wake_live.await.expect("task ok");
        assert!(matches!(frame, WireFrame::PtyOutput { seq: 11, .. }));
        assert_eq!(start.elapsed(), Duration::from_millis(2));

        // Close wakes pending paced history sleep immediately and releases budget.
        let sender_close = sender.clone();
        let wake_close = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(3)).await;
            sender_close.close(CloseMode::Immediate);
        });
        let start_close = tokio::time::Instant::now();
        let closed_frame = outbound
            .next_frame_with_history_gate(true, &mut pacer)
            .await;
        wake_close.await.expect("task ok");
        assert!(closed_frame.is_none());
        assert_eq!(start_close.elapsed(), Duration::from_millis(3));
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn overflow_sheds_per_tab_collapses_wildcard_and_releases_snapshot_budget() {
        // Per-tab lag shedding drops tab frames + history cursor and emits ResyncRequired { tab_id }.
        let (sender, mut outbound) = create_client_outbound_with_limits(4, 260);
        let budget = SnapshotBudget::new(1024);
        let snap = make_snapshot(&[64]);
        let lease = budget.try_acquire(80).expect("lease");
        let cursor = HistoryCursor::new("noisy".to_string(), 1, 1, snap, lease);
        assert!(sender.enqueue_snapshot_ready_and_history(
            "noisy",
            make_ready("noisy", 1, 1),
            cursor
        ));
        assert_eq!(budget.used_bytes(), 80);

        assert!(sender.enqueue_high_prio(make_output("noisy", 2, 100), Some("noisy")));
        // Next frame overflows 260-byte cap -> sheds "noisy", releases budget, emits ResyncRequired.
        assert!(!sender.enqueue_high_prio(make_output("noisy", 3, 200), Some("noisy")));
        assert!(sender.is_tab_lagged("noisy"));
        assert!(!sender.is_evicted());
        assert_eq!(budget.used_bytes(), 0);
        match decode_control(outbound.try_next_frame().expect("resync frame")) {
            ServerControl::ResyncRequired { tab_id, .. } => assert_eq!(tab_id, "noisy"),
            other => panic!("expected ResyncRequired, got {other:?}"),
        }

        // Wildcard collapse when individual per-tab ResyncRequired notices don't all fit.
        let (wc_sender, mut wc_out) = create_client_outbound_with_limits(2, 512);
        assert!(wc_sender.enqueue_high_prio(make_output("a", 1, 10), Some("a")));
        assert!(wc_sender.enqueue_high_prio(make_output("b", 1, 10), Some("b")));
        // Frame cap (2) is full: frame for "c" sheds "c", single notice for "c" won't fit (2+1>2),
        // so "a" and "b" are also shed; 3 notices won't fit (3>2), collapsing to wildcard "".
        assert!(!wc_sender.enqueue_high_prio(make_output("c", 1, 10), Some("c")));
        assert!(wc_sender.is_tab_lagged("a"));
        assert!(wc_sender.is_tab_lagged("b"));
        assert!(wc_sender.is_tab_lagged("c"));
        assert!(!wc_sender.is_evicted());
        match decode_control(wc_out.try_next_frame().expect("wildcard resync")) {
            ServerControl::ResyncRequired { tab_id, .. } => assert_eq!(tab_id, ""),
            other => panic!("expected wildcard ResyncRequired, got {other:?}"),
        }
    }

    #[test]
    fn non_sheddable_overflow_evicts_and_catchup_and_cancel_do_not_evict() {
        let (sender, mut outbound) = create_client_outbound_with_limits(2, 512);
        let budget = SnapshotBudget::new(1024);
        let snap = make_snapshot(&[32]);
        let lease = budget.try_acquire(48).expect("lease");
        let cursor = HistoryCursor::new("t1".to_string(), 1, 1, snap, lease);
        assert!(sender.enqueue_snapshot_ready_and_history("t1", make_ready("t1", 1, 1), cursor));
        assert_eq!(budget.used_bytes(), 48);

        // Cancel drops cursor + budget without evicting.
        sender.cancel_history_for_tab("t1");
        assert_eq!(budget.used_bytes(), 0);
        assert!(!sender.is_tab_lagged("t1"));
        assert!(outbound.try_next_frame().is_some()); // Ready frame remains

        // Catch-up exceeding remaining headroom returns false without evicting.
        assert!(!sender.enqueue_catchup_frames(
            "t1",
            vec![
                make_output("t1", 2, 16),
                make_output("t1", 3, 16),
                make_output("t1", 4, 16),
            ],
        ));
        assert!(!sender.is_evicted());

        // Control frames filling past max_frames trigger eviction and emit ResyncRequired.
        assert!(sender.enqueue_control(&ServerControl::Pong { nonce: 1 }));
        assert!(sender.enqueue_control(&ServerControl::Pong { nonce: 2 }));
        assert!(!sender.enqueue_control(&ServerControl::Pong { nonce: 3 }));
        assert!(sender.is_evicted());
        assert!(outbound.is_evicted());
        assert!(sender.is_closed_or_evicted());
        match decode_control(outbound.try_next_frame().expect("eviction closing frame")) {
            ServerControl::ResyncRequired { tab_id, .. } => assert_eq!(tab_id, ""),
            other => panic!("expected ResyncRequired, got {other:?}"),
        }
        assert!(outbound.try_next_frame().is_none());
        assert!(outbound.is_closed());
    }

    #[test]
    fn close_mode_semantics_and_close_races() {
        // Immediate returns true once, preserves prior closing_frame, clears history budget.
        let (s1, mut o1) = create_client_outbound();
        let budget = SnapshotBudget::new(1024);
        let lease = budget.try_acquire(64).expect("lease");
        let cursor = HistoryCursor::new("t1".to_string(), 1, 1, make_snapshot(&[16]), lease);
        assert!(s1.enqueue_snapshot_ready_and_history("t1", make_ready("t1", 1, 1), cursor));
        assert!(s1.close(CloseMode::Immediate));
        assert!(!s1.close(CloseMode::Immediate));
        assert_eq!(budget.used_bytes(), 0);
        assert!(!s1.is_graceful_shutdown());
        assert!(!s1.is_evicted());
        assert!(o1.try_next_frame().is_none());
        assert!(o1.is_closed());

        // WithFrame flushes final frame; subsequent Immediate preserves it.
        let (s2, mut o2) = create_client_outbound();
        let err_frame = WireFrame::server_control(&ServerControl::Error {
            code: "protocol_version_mismatch".to_string(),
            message: "mismatch".to_string(),
        })
        .expect("encode");
        assert!(s2.close(CloseMode::WithFrame(err_frame)));
        assert!(!s2.close(CloseMode::Immediate));
        assert!(!s2.is_graceful_shutdown());
        match decode_control(o2.try_next_frame().expect("final frame")) {
            ServerControl::Error { code, .. } => assert_eq!(code, "protocol_version_mismatch"),
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(o2.try_next_frame().is_none());

        // Graceful(Some(frame)) marks graceful_shutdown and flushes final frame.
        let (s3, mut o3) = create_client_outbound();
        let bye = WireFrame::server_control(&ServerControl::ServerShuttingDown {
            reason: "remote disabled".to_string(),
        })
        .expect("encode");
        assert!(s3.close(CloseMode::Graceful(Some(bye))));
        assert!(s3.is_graceful_shutdown());
        assert!(o3.is_graceful_shutdown());
        match decode_control(o3.try_next_frame().expect("shutdown frame")) {
            ServerControl::ServerShuttingDown { reason } => assert_eq!(reason, "remote disabled"),
            other => panic!("expected ServerShuttingDown, got {other:?}"),
        }
        assert!(o3.try_next_frame().is_none());

        // Graceful after Immediate returns false without altering is_graceful_shutdown.
        let (s4, _o4) = create_client_outbound();
        assert!(s4.close(CloseMode::Immediate));
        assert!(!s4.close(CloseMode::Graceful(None)));
        assert!(!s4.is_graceful_shutdown());

        // Graceful after eviction returns false without altering is_graceful_shutdown or is_evicted.
        let (s5, _o5) = create_client_outbound_with_limits(1, 512);
        assert!(s5.enqueue_control(&ServerControl::Pong { nonce: 1 }));
        assert!(!s5.enqueue_control(&ServerControl::Pong { nonce: 2 }));
        assert!(s5.is_evicted());
        assert!(!s5.close(CloseMode::Graceful(None)));
        assert!(s5.is_evicted());
        assert!(!s5.is_graceful_shutdown());
    }
}
