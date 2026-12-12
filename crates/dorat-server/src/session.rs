use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::protocol::{
    MAX_FRAME_LEN, ProtocolError, ServerControl, SnapshotPhase, TabGridSize, WireFrame,
    try_encode_frame,
};
use dorat_core::ring::{SeqEventRing, SeqPayload};
use dorat_core::theme::GhosttyTheme;
use dorat_core::workspace::TabId;
use dorat_pty::{PtyHandle, PtySize};
use dorat_vt::{
    FramedSnapshot, SnapshotError, Terminal, TerminalConfig, TerminalEvent, ThemeColors, VtError,
};
use tokio::sync::{Notify, mpsc};

/// Maximum queued high-priority live frames per client connection before backpressure shedding/eviction.
pub const MAX_OUTBOUND_FRAMES: usize = 4096;
/// Maximum queued high-priority live bytes per client connection before backpressure shedding/eviction (4 MiB).
pub const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
/// Maximum consecutive `high_prio` frames popped while `history_cursors` is non-empty
/// before fairly interleaving one lazy `HistoryRecord` (or `Finish`) chunk.
pub const HISTORY_INTERLEAVE_INTERVAL: usize = 8;
/// Maximum concurrent in-flight snapshot memory across all connected clients (64 MiB).
pub const MAX_GLOBAL_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// Continuation byte budget passed to `libghostty-vt` terminals.
pub const CONTINUATION_MAX_BYTES: usize = 65_536;
/// Default per-tab bounded sequenced event ring capacity (2 MiB).
pub const DEFAULT_EVENT_RING_BYTES: usize = 2 * 1024 * 1024;
/// Maximum wait for VT parser to reach ground state after `ContinuationOverflow`.
pub const CONTINUATION_GROUND_WAIT: Duration = Duration::from_millis(500);
/// Maximum scrollback rows exported on `FormatterSync` path.
pub const FORMATTER_MAX_SCROLLBACK_ROWS: usize = 2000;
/// Idle duration after which background tabs undergo incremental scrollback compression.
pub const IDLE_COMPRESS_AFTER: Duration = Duration::from_secs(30);

/// Converts a `dorat_core::theme::GhosttyTheme` into `dorat_vt::ThemeColors`.
pub fn ghostty_theme_to_vt(theme: &GhosttyTheme) -> ThemeColors {
    let conv = |c: dorat_core::Rgb| dorat_vt::Rgb::new(c.r, c.g, c.b);
    let mut palette = [dorat_vt::Rgb::default(); 256];
    for (i, c) in theme.palette.iter().enumerate() {
        palette[i] = conv(*c);
    }
    ThemeColors {
        fg: conv(theme.foreground),
        bg: conv(theme.background),
        cursor: theme.cursor_color.map(conv),
        palette,
        is_dark: theme.is_dark(),
    }
}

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

fn approx_frame_bytes(frame: &WireFrame) -> usize {
    match frame {
        WireFrame::ControlJson(s) => 1 + s.len(),
        WireFrame::PtyInput { tab_id, data } => 3 + tab_id.len() + data.len(),
        WireFrame::PtyOutput { tab_id, data, .. } => 11 + tab_id.len() + data.len(),
        WireFrame::PtyResizeEvent { tab_id, .. } => 23 + tab_id.len(),
        WireFrame::SnapshotChunk { tab_id, data, .. } => 20 + tab_id.len() + data.len(),
        WireFrame::FormatterSync { tab_id, data, .. } => 23 + tab_id.len() + data.len(),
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
}

struct OutboundShared {
    state: Mutex<OutboundState>,
    notify: Notify,
    max_frames: usize,
    max_bytes: usize,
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
            WireFrame::ControlJson(_) | WireFrame::PtyInput { .. } => None,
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

    /// Closes the outbound stream immediately, dropping queued frames and history cursors.
    pub fn close(&self) {
        self.close_with_frame(None);
    }

    /// Marks the outbound stream closed after flushing an optional final control frame
    /// (e.g., protocol mismatch `Error` or `ShutdownServer` ack).
    pub fn close_with_frame(&self, final_frame: Option<WireFrame>) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.high_prio.clear();
            state.high_prio_bytes = 0;
            state.pending_ready_count = 0;
            state.history_cursors.clear();
            state.consecutive_high_prio = 0;
            state.lagged_tabs.clear();
            if final_frame.is_some() {
                state.closing_frame = final_frame;
            }
        }
        self.shared.notify.notify_waiters();
    }

    pub fn is_closed_or_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed || state.evicted
    }

    pub fn is_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.evicted
    }
}

enum PullOutcome {
    Frame(WireFrame),
    Empty,
    Closed,
}

impl ClientOutbound {
    fn poll_next_history_locked(state: &mut OutboundState) -> Option<WireFrame> {
        if state.history_cursors.is_empty() {
            return None;
        }
        let ready_idx = if state.pending_ready_count == 0 {
            0
        } else {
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
            })?
        };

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

    fn poll_pull_locked(state: &mut OutboundState) -> PullOutcome {
        if state.evicted || state.closed {
            if let Some(final_frame) = state.closing_frame.take() {
                return PullOutcome::Frame(final_frame);
            }
            return PullOutcome::Closed;
        }

        // Fair interleaving: after K consecutive high_prio frames while lazy history is
        // queued (and its Ready frame has already been emitted), emit 1 history chunk
        // (or Finish) so continuous output can never starve scrollback or leak snapshot budget.
        if state.consecutive_high_prio >= HISTORY_INTERLEAVE_INTERVAL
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

        if let Some(hist_frame) = Self::poll_next_history_locked(state) {
            state.consecutive_high_prio = 0;
            return PullOutcome::Frame(hist_frame);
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
                Self::poll_pull_locked(&mut state)
            };

            match outcome {
                PullOutcome::Frame(f) => return Some(f),
                PullOutcome::Closed => return None,
                PullOutcome::Empty => {
                    notified.await;
                }
            }
        }
    }

    /// Non-blocking single frame pull (useful for deterministic unit tests and draining).
    pub fn try_next_frame(&mut self) -> Option<WireFrame> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match Self::poll_pull_locked(&mut state) {
            PullOutcome::Frame(f) => Some(f),
            PullOutcome::Empty | PullOutcome::Closed => None,
        }
    }

    pub fn is_closed(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.closed || state.evicted) && state.closing_frame.is_none()
    }

    pub fn is_evicted(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.evicted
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

struct SubscriberEntry {
    sender: ClientSender,
    last_sent_seq: u64,
}

struct TabInner {
    terminal: Terminal,
    ring: SeqEventRing,
    size: TabGridSize,
    subscribers: HashMap<u64, SubscriberEntry>,
    focused_clients: HashSet<u64>,
    conpty_fallback: bool,
}

/// Authoritative server-side terminal session owning a `libghostty-vt` `Terminal`,
/// sequenced event ring, subscriber registry, and deadlock-free per-tab PTY writer queue.
pub struct TabSession {
    id: TabId,
    pty_write_tx: mpsc::UnboundedSender<Vec<u8>>,
    current_pty: Arc<Mutex<Option<Arc<PtyHandle>>>>,
    pty_resize_lock: Mutex<()>,
    pty_gen: AtomicU64,
    pty_write_tap: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>,
    inner: Mutex<TabInner>,
    pending_events: Arc<Mutex<Vec<TerminalEvent>>>,
    ground_notify: Arc<Notify>,
    next_sync_id: AtomicU64,
    last_activity: Mutex<Instant>,
    closed: AtomicBool,
}

impl TabSession {
    pub fn new(
        id: TabId,
        size: TabGridSize,
        scrollback_max_bytes: usize,
        theme: &ThemeColors,
    ) -> Result<Arc<Self>, VtError> {
        let cols = size.cols.max(MIN_COLS);
        let rows = size.rows.max(MIN_ROWS);
        let cell_w_px = size.cell_w_px.max(1);
        let cell_h_px = size.cell_h_px.max(1);
        let clamped_size = TabGridSize {
            cols,
            rows,
            cell_w_px,
            cell_h_px,
        };

        let (pty_write_tx, mut pty_write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let current_pty: Arc<Mutex<Option<Arc<PtyHandle>>>> = Arc::new(Mutex::new(None));
        let pty_write_tap: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>> =
            Arc::new(Mutex::new(None));
        let pending_events: Arc<Mutex<Vec<TerminalEvent>>> = Arc::new(Mutex::new(Vec::new()));

        // Spawn dedicated per-tab PTY writer thread. ALL writes (user PtyInput,
        // TerminalEvent::WritePty, and ?1004 focus sequences) serialize through this
        // single FIFO queue and NEVER block while holding `TabInner` lock.
        let writer_pty = Arc::clone(&current_pty);
        let writer_tap = Arc::clone(&pty_write_tap);
        let thread_name = format!(
            "dorat-ptywr-{}",
            id.chars().take(12).collect::<String>()
        );
        let _ = std::thread::Builder::new().name(thread_name).spawn(move || {
            while let Some(bytes) = pty_write_rx.blocking_recv() {
                if bytes.is_empty() {
                    continue;
                }
                if let Some(tap) = writer_tap.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = tap.send(bytes.clone());
                }
                let handle = writer_pty.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(pty) = handle
                    && let Err(e) = pty.write_all(&bytes)
                {
                    tracing::debug!(error = %e, "pty writer thread write_all error");
                }
            }
        });

        let cb_write_tx = pty_write_tx.clone();
        let cb_events = Arc::clone(&pending_events);
        let term_cfg = TerminalConfig {
            cols,
            rows,
            cell_w_px,
            cell_h_px,
            scrollback_max_bytes,
            continuation_max_bytes: CONTINUATION_MAX_BYTES,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            enable_write_pty: true,
            is_dark: theme.is_dark,
        };

        let mut terminal = Terminal::new(
            term_cfg,
            Some(Box::new(move |ev| match ev {
                TerminalEvent::WritePty(bytes) => {
                    // Never write synchronously to PTY inside vt_write/TabInner lock!
                    let _ = cb_write_tx.send(bytes);
                }
                other => {
                    cb_events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(other);
                }
            })),
        )?;
        terminal.apply_default_theme(theme)?;

        Ok(Arc::new(Self {
            id,
            pty_write_tx,
            current_pty,
            pty_resize_lock: Mutex::new(()),
            pty_gen: AtomicU64::new(0),
            pty_write_tap,
            inner: Mutex::new(TabInner {
                terminal,
                ring: SeqEventRing::new(DEFAULT_EVENT_RING_BYTES),
                size: clamped_size,
                subscribers: HashMap::new(),
                focused_clients: HashSet::new(),
                conpty_fallback: false,
            }),
            pending_events,
            ground_notify: Arc::new(Notify::new()),
            next_sync_id: AtomicU64::new(1),
            last_activity: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
        }))
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn current_pty_gen(&self) -> u64 {
        self.pty_gen.load(Ordering::Acquire)
    }

    /// Bumps the PTY generation counter, returning the new generation ID.
    pub fn next_pty_gen(&self) -> u64 {
        self.pty_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Installs a new live `PtyHandle` (returning any previous handle to be killed/dropped off-lock).
    pub fn replace_pty(&self, pty: Option<Arc<PtyHandle>>) -> Option<Arc<PtyHandle>> {
        let fallback = pty
            .as_ref()
            .is_some_and(|handle| handle.is_conpty_fallback());
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.conpty_fallback = fallback;
        }
        let mut guard = self.current_pty.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, pty)
    }

    /// Marks this tab closed, clears subscribers, unblocks any blocked PTY writer thread
    /// via `pty.shutdown()`, and extracts the current `PtyHandle` for asynchronous teardown.
    pub fn close_and_take_pty(&self) -> Option<Arc<PtyHandle>> {
        self.closed.store(true, Ordering::Release);
        self.ground_notify.notify_waiters();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for sub in inner.subscribers.values() {
                sub.sender.cancel_history_for_tab(&self.id);
            }
            inner.subscribers.clear();
            inner.focused_clients.clear();
        }
        let pty = self.replace_pty(None);
        if let Some(ref handle) = pty {
            handle.shutdown();
        }
        pty
    }

    /// Attaches an observer tap receiving a copy of all bytes written to this tab's PTY writer queue.
    pub fn install_pty_write_tap(&self) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.pty_write_tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        rx
    }

    /// Enqueues raw bytes onto the per-tab ordered PTY writer channel.
    pub fn enqueue_pty_write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() && !self.is_closed() {
            self.touch_activity();
            let _ = self.pty_write_tx.send(bytes);
        }
    }

    pub fn touch_activity(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub fn idle_duration(&self) -> Duration {
        self.last_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    pub fn size(&self) -> TabGridSize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).size
    }

    pub fn current_seq(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ring
            .current_seq()
    }

    pub fn is_conpty_fallback(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conpty_fallback
    }

    pub fn is_mode_enabled(&self, mode: u16, ansi: bool) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminal
            .is_mode_enabled(mode, ansi)
    }

    pub fn is_vt_ground(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminal
            .is_vt_ground()
    }

    pub fn set_continuation_max_bytes(&self, bytes: usize) -> Result<(), VtError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminal
            .set_continuation_max_bytes(bytes)
    }

    pub fn has_focused_clients(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .focused_clients
            .is_empty()
    }

    /// Extracts plain text across the active viewport (useful for verification and diagnostics).
    pub fn viewport_plain_text(&self) -> Result<String, VtError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (cols, rows) = inner.terminal.size();
        if cols == 0 || rows == 0 {
            return Ok(String::new());
        }
        inner
            .terminal
            .extract_selection_text((0, 0), (cols - 1, rows - 1))
    }

    /// Applies updated host theme colors and scrollback limit to the authoritative terminal.
    pub fn apply_config_update(
        &self,
        theme: &ThemeColors,
        scrollback_max_bytes: usize,
    ) -> Result<(), VtError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.terminal.apply_default_theme(theme)?;
        inner.terminal.set_scrollback_max_bytes(scrollback_max_bytes)?;
        Ok(())
    }

    /// Runs one bounded incremental scrollback compression pass if idle and unfocused.
    pub fn compress_if_idle(&self, idle_threshold: Duration) -> bool {
        if self.idle_duration() < idle_threshold {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.focused_clients.is_empty() {
            return false;
        }
        inner.terminal.compress_incremental()
    }

    /// Feeds PTY output bytes into the authoritative `Terminal`, records in `SeqEventRing`,
    /// broadcasts `WireFrame::PtyOutput` to all subscribers, and returns side-effect events
    /// to dispatch off-lock.
    pub fn process_pty_output(&self, bytes: Vec<u8>) -> Vec<TerminalEvent> {
        if bytes.is_empty() || self.is_closed() {
            return Vec::new();
        }
        self.touch_activity();

        let is_ground;
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.terminal.vt_write(&bytes);
            is_ground = inner.terminal.is_vt_ground();

            let payload = Bytes::from(bytes);
            let seq = inner.ring.push_output(payload.clone());
            let frame = WireFrame::PtyOutput {
                tab_id: self.id.clone(),
                seq,
                data: payload,
            };

            let mut evicted_ids = Vec::new();
            for (&cid, sub) in inner.subscribers.iter_mut() {
                if sub.sender.enqueue_high_prio(frame.clone(), Some(&self.id)) {
                    sub.last_sent_seq = seq;
                } else {
                    evicted_ids.push(cid);
                }
            }
            for cid in evicted_ids {
                inner.subscribers.remove(&cid);
            }
        }

        if is_ground {
            self.ground_notify.notify_waiters();
        }

        let mut evs = self.pending_events.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *evs)
    }

    /// Resizes authoritative `Terminal`, appends `PtyResizeEvent` to `SeqEventRing`,
    /// notifies all attached subscribers, and ONLY THEN resizes the OS PTY (`SIGWINCH`)
    /// so child redraw output can never overtake `PtyResizeEvent`.
    /// Returns `Ok(Some((new_size, seq)))` if the size changed.
    pub fn resize(
        &self,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<Option<(TabGridSize, u64)>, VtError> {
        let new_size = TabGridSize {
            cols: cols.max(MIN_COLS),
            rows: rows.max(MIN_ROWS),
            cell_w_px: cell_w_px.max(1),
            cell_h_px: cell_h_px.max(1),
        };

        // Serialize concurrent resizes so authoritative Terminal + SeqEventRing and OS PTY
        // ioctl always observe identical order, and SIGWINCH output never overtakes PtyResizeEvent.
        let _order_guard = self
            .pty_resize_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if self.is_closed() {
            return Ok(None);
        }

        let seq = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.size == new_size {
                return Ok(None);
            }
            inner.terminal.resize(
                new_size.cols,
                new_size.rows,
                new_size.cell_w_px,
                new_size.cell_h_px,
            )?;
            inner.size = new_size;
            let seq = inner.ring.push_resize(
                new_size.cols,
                new_size.rows,
                new_size.cell_w_px,
                new_size.cell_h_px,
            );
            let frame = WireFrame::PtyResizeEvent {
                tab_id: self.id.clone(),
                seq,
                cols: new_size.cols,
                rows: new_size.rows,
                cell_w_px: new_size.cell_w_px,
                cell_h_px: new_size.cell_h_px,
            };
            let mut evicted_ids = Vec::new();
            for (&cid, sub) in inner.subscribers.iter_mut() {
                if sub.sender.enqueue_high_prio(frame.clone(), Some(&self.id)) {
                    sub.last_sent_seq = seq;
                } else {
                    evicted_ids.push(cid);
                }
            }
            for cid in evicted_ids {
                inner.subscribers.remove(&cid);
            }
            seq
        };

        // Resize OS PTY strictly AFTER committing VT resize and broadcasting PtyResizeEvent
        // (outside `TabInner` lock so ioctl never blocks VT output processing).
        let pty_handle = self
            .current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(pty) = pty_handle
            && let Err(e) = pty.resize(PtySize {
                cols: new_size.cols,
                rows: new_size.rows,
                cell_w_px: new_size.cell_w_px,
                cell_h_px: new_size.cell_h_px,
            })
        {
            tracing::debug!(tab_id = %self.id, error = %e, "pty resize ioctl failed");
        }

        self.touch_activity();
        Ok(Some((new_size, seq)))
    }

    /// Updates `?1004` logical-OR focus aggregation for `client_id`.
    ///
    /// Injects `\x1b[I` (0 -> 1) or `\x1b[O` (1 -> 0) onto the per-tab PTY writer queue
    /// ONLY when DEC private mode `?1004` (`is_mode_enabled(1004, false)`) is currently enabled.
    pub fn set_client_focus(&self, client_id: u64, focused: bool) {
        let encoded_focus = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let was_focused = !inner.focused_clients.is_empty();
            if focused {
                inner.focused_clients.insert(client_id);
            } else {
                inner.focused_clients.remove(&client_id);
            }
            let is_focused = !inner.focused_clients.is_empty();
            if was_focused != is_focused && inner.terminal.is_mode_enabled(1004, false) {
                Some(dorat_vt::encode_focus(is_focused))
            } else {
                None
            }
        };
        if let Some(bytes) = encoded_focus {
            self.enqueue_pty_write(bytes);
        }
    }

    /// Unsubscribes `client_id` from live output and cancels any pending history cursor for this tab.
    pub fn detach_client(&self, client_id: u64) {
        let sender = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.subscribers.remove(&client_id).map(|s| s.sender)
        };
        if let Some(s) = sender {
            s.cancel_history_for_tab(&self.id);
        }
    }

    /// Attaches `client_id` to this tab, synchronizing state via:
    /// 1. Incremental `SeqEventRing` catch-up if `last_seq` is still within the ring and compact;
    /// 2. Record-aligned `FramedSnapshot` (`Ready` enqueued WHILE HOLDING `TabInner` lock + lazy `HistoryCursor`)
    ///    when `use_snapshot == true`, retrying once after waiting up to 500ms for VT ground on
    ///    `ContinuationOverflow` and falling back to `format_vt_replay(2000, false, false)`;
    /// 3. `format_vt_replay(2000, false, true)` (`FormatterSync`) when `use_snapshot == false`.
    pub async fn attach_client(
        &self,
        client_id: u64,
        sender: ClientSender,
        last_seq: Option<u64>,
        use_snapshot: bool,
        snapshot_budget: &Arc<SnapshotBudget>,
    ) -> Result<(), VtError> {
        let sync_id = self.next_sync_id.fetch_add(1, Ordering::Relaxed);

        // Attempt 1: incremental catch-up or primary sync under TabInner lock.
        let need_ground_wait = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Ok(());
            }

            // 1. Try incremental catch-up if caller supplied `last_seq` and remaining
            //    `high_prio` headroom can hold all catch-up frames atomically.
            if let Some(after_seq) = last_seq
                && let Ok(events) = inner.ring.events_since(after_seq)
            {
                let (rem_frames, rem_bytes) = sender.remaining_high_prio_headroom();
                let total_bytes: usize = events
                    .iter()
                    .map(|ev| match &ev.payload {
                        SeqPayload::Output(b) => 11 + self.id.len() + b.len(),
                        SeqPayload::Resize { .. } => 23 + self.id.len(),
                    })
                    .sum();
                if events.len() <= rem_frames && total_bytes <= rem_bytes {
                    let frames: Vec<WireFrame> = events
                        .into_iter()
                        .map(|ev| match ev.payload {
                            SeqPayload::Output(data) => WireFrame::PtyOutput {
                                tab_id: self.id.clone(),
                                seq: ev.seq,
                                data,
                            },
                            SeqPayload::Resize {
                                cols,
                                rows,
                                cell_w_px,
                                cell_h_px,
                            } => WireFrame::PtyResizeEvent {
                                tab_id: self.id.clone(),
                                seq: ev.seq,
                                cols,
                                rows,
                                cell_w_px,
                                cell_h_px,
                            },
                        })
                        .collect();
                    let cur_seq = inner.ring.current_seq();
                    if sender.enqueue_catchup_frames(&self.id, frames) {
                        inner.subscribers.insert(
                            client_id,
                            SubscriberEntry {
                                sender,
                                last_sent_seq: cur_seq,
                            },
                        );
                        return Ok(());
                    }
                    if sender.is_closed_or_evicted() {
                        return Ok(());
                    }
                    // Remaining headroom shrank concurrently; fall through to full initial sync.
                }
            }

            // 2. FormatterSync path (`prefer_snapshot == false` or `vt_build_id` skew).
            if !use_snapshot {
                self.finish_attach_formatter_locked(
                    &mut inner,
                    client_id,
                    sender,
                    sync_id,
                    true,
                )?;
                return Ok(());
            }

            // 3. Snapshot path under lock: encode + enqueue Ready BEFORE unlocking!
            match inner.terminal.encode_snapshot_framed() {
                Ok(snap) => {
                    self.finish_attach_snapshot_locked(
                        &mut inner,
                        client_id,
                        sender,
                        sync_id,
                        snap,
                        snapshot_budget,
                    )?;
                    return Ok(());
                }
                Err(SnapshotError::ContinuationOverflow) => true,
                Err(SnapshotError::Vt(e)) => return Err(e),
            }
        };

        // ContinuationOverflow: release lock and wait up to 500ms for VT parser ground state.
        if need_ground_wait {
            let deadline = Instant::now() + CONTINUATION_GROUND_WAIT;
            loop {
                let notified = self.ground_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                if self.is_closed()
                    || self
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .terminal
                        .is_vt_ground()
                {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                if tokio::time::timeout(deadline - now, notified)
                    .await
                    .is_err()
                {
                    break;
                }
            }

            // Re-acquire TabInner lock and re-check `is_closed()` BEFORE adding subscriber or
            // leasing snapshot budget so a tab closed mid-wait never leaks subscriptions/budget.
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Ok(());
            }
            if inner.terminal.is_vt_ground()
                && let Ok(snap) = inner.terminal.encode_snapshot_framed()
            {
                self.finish_attach_snapshot_locked(
                    &mut inner,
                    client_id,
                    sender,
                    sync_id,
                    snap,
                    snapshot_budget,
                )?;
                return Ok(());
            }

            tracing::warn!(
                tab_id = %self.id,
                "snapshot ContinuationOverflow retry failed or timed out; falling back to format_vt_replay(2000, false, false)"
            );
            self.finish_attach_formatter_locked(&mut inner, client_id, sender, sync_id, false)?;
        }

        Ok(())
    }

    fn finish_attach_snapshot_locked(
        &self,
        inner: &mut TabInner,
        client_id: u64,
        sender: ClientSender,
        sync_id: u64,
        snap: FramedSnapshot,
        snapshot_budget: &Arc<SnapshotBudget>,
    ) -> Result<(), VtError> {
        let snapshot_seq = inner.ring.current_seq();
        let ready_bytes = Bytes::copy_from_slice(snap.ready_bytes());
        let ready_frame = WireFrame::SnapshotChunk {
            tab_id: self.id.clone(),
            sync_id,
            snapshot_seq,
            phase: SnapshotPhase::Ready,
            data: ready_bytes,
        };
        if let Err(ProtocolError::FrameTooLarge { len }) = try_encode_frame(&ready_frame) {
            tracing::warn!(
                tab_id = %self.id,
                encoded_len = len,
                max_frame_len = MAX_FRAME_LEN,
                "SnapshotPhase::Ready exceeded MAX_FRAME_LEN; falling back to FormatterSync"
            );
            return self.finish_attach_formatter_locked(inner, client_id, sender, sync_id, true);
        }

        let total_bytes = snap.total_bytes();
        let Some(lease) = snapshot_budget.try_acquire(total_bytes) else {
            tracing::warn!(
                tab_id = %self.id,
                needed_bytes = total_bytes,
                used_bytes = snapshot_budget.used_bytes(),
                "global 64 MiB snapshot budget exhausted; falling back to FormatterSync"
            );
            return self.finish_attach_formatter_locked(inner, client_id, sender, sync_id, true);
        };

        let cursor = HistoryCursor::new(
            self.id.clone(),
            sync_id,
            snapshot_seq,
            Arc::new(snap),
            lease,
        );

        // CRITICAL: enqueue Ready AND register subscriber BEFORE releasing `TabInner` lock
        // so no live `seq > snapshot_seq` frame can ever overtake `Ready`.
        if sender.enqueue_snapshot_ready_and_history(&self.id, ready_frame, cursor) {
            inner.subscribers.insert(
                client_id,
                SubscriberEntry {
                    sender,
                    last_sent_seq: snapshot_seq,
                },
            );
        }
        Ok(())
    }

    fn finish_attach_formatter_locked(
        &self,
        inner: &mut TabInner,
        client_id: u64,
        sender: ClientSender,
        sync_id: u64,
        append_continuation: bool,
    ) -> Result<(), VtError> {
        let seq = inner.ring.current_seq();
        let (cols, rows) = inner.terminal.size();
        let mut max_sb = FORMATTER_MAX_SCROLLBACK_ROWS;
        let frame = loop {
            let replay = match inner
                .terminal
                .format_vt_replay(max_sb, false, append_continuation)
            {
                Ok(bytes) => bytes,
                Err(_) if append_continuation => {
                    inner.terminal.format_vt_replay(max_sb, false, false)?
                }
                Err(e) => return Err(e),
            };
            let candidate = WireFrame::FormatterSync {
                tab_id: self.id.clone(),
                sync_id,
                seq,
                cols,
                rows,
                data: Bytes::from(replay),
            };
            match try_encode_frame(&candidate) {
                Ok(_) => break candidate,
                Err(ProtocolError::FrameTooLarge { len }) if max_sb > 0 => {
                    let next_sb = max_sb / 2;
                    tracing::warn!(
                        tab_id = %self.id,
                        encoded_len = len,
                        max_frame_len = MAX_FRAME_LEN,
                        prev_scrollback_rows = max_sb,
                        next_scrollback_rows = next_sb,
                        "FormatterSync exceeded MAX_FRAME_LEN; halving max_scrollback_rows"
                    );
                    max_sb = next_sb;
                }
                Err(ProtocolError::FrameTooLarge { len }) => {
                    tracing::warn!(
                        tab_id = %self.id,
                        encoded_len = len,
                        max_frame_len = MAX_FRAME_LEN,
                        "FormatterSync still exceeded MAX_FRAME_LEN at 0 scrollback rows; sending empty fallback"
                    );
                    break WireFrame::FormatterSync {
                        tab_id: self.id.clone(),
                        sync_id,
                        seq,
                        cols,
                        rows,
                        data: Bytes::new(),
                    };
                }
                Err(_) => break candidate,
            }
        };

        if sender.enqueue_formatter_sync(&self.id, frame) {
            inner.subscribers.insert(
                client_id,
                SubscriberEntry {
                    sender,
                    last_sent_seq: seq,
                },
            );
        }
        Ok(())
    }
}

impl Drop for TabSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Some(pty) = self
            .current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            pty.shutdown();
        }
    }
}
