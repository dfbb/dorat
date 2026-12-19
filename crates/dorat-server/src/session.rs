use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::config::{DEFAULT_HISTORY_SCREEN_MAX_LINES, TaskDetectionConfig};
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::history_crypto::{
    HistoryCipher, HistoryCipherProvider, HistoryCryptoError, classify_crypto_error,
};
use dorat_core::history_format::{
    WalFrameKind, decode_checkpoint, decode_checkpoint_with_cipher,
    decode_pty_output_wal_payload, decode_resize_wal_payload, is_checkpoint_bytes_encrypted,
    read_wal_frames_and_repair_with_cipher, scan_wal_frames_and_repair_structural,
    validate_checkpoint_file,
};
use dorat_core::protocol::{
    MAX_FRAME_LEN, ProtocolError, ServerControl, SnapshotPhase, TabGridSize, WireFrame,
    try_encode_frame,
};
use dorat_core::ring::{SeqEventRing, SeqPayload};
use dorat_core::theme::GhosttyTheme;
use dorat_core::workspace::{PaneRuntimeStatus, TabAgentStatus, TabId};
use dorat_pty::{ForegroundProcessInfo, PtyHandle, PtySize};
use dorat_vt::{
    FramedSnapshot, SnapshotError, Terminal, TerminalConfig, TerminalEvent, ThemeColors, VtError,
};
use tokio::sync::{Notify, mpsc};

use crate::agent_status::notifications::SemanticAttentionEvent;
use crate::agent_status::{PerceptionContext, TabAgentStatusTracker, TrackerTimerHint};
use crate::history::{CaptureOutcome, CapturedCheckpoint, HistoryWriter};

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
/// Continuation byte budget passed to `libghostty-vt` terminals.
pub const CONTINUATION_MAX_BYTES: usize = 65_536;
/// Default per-tab bounded sequenced event ring capacity (2 MiB).
pub const DEFAULT_EVENT_RING_BYTES: usize = 2 * 1024 * 1024;
/// Maximum wait for VT parser to reach ground state after `ContinuationOverflow`.
pub const CONTINUATION_GROUND_WAIT: Duration = Duration::from_millis(500);
/// Default maximum scrollback rows exported on `FormatterSync` path (dynamically overridden
/// per-tab from `config.history.screen_max_lines`).
pub const FORMATTER_MAX_SCROLLBACK_ROWS: usize = DEFAULT_HISTORY_SCREEN_MAX_LINES;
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

    /// Marks the outbound stream as undergoing a graceful server-initiated shutdown
    /// (e.g. daemon exit or `Remote Access: Off`) so WebSocket close-code selection sends
    /// `CloseCode::Away (1001)` instead of `CloseCode::Policy (1008)`.
    pub fn mark_graceful_shutdown(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.graceful_shutdown = true;
    }

    /// Atomically marks graceful shutdown and closes the outbound stream after flushing
    /// an optional final frame (e.g., `ServerControl::ServerShuttingDown`). Returns `false`
    /// if the stream was already closed or evicted.
    pub fn close_with_graceful_frame(&self, final_frame: Option<WireFrame>) -> bool {
        let notified = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.evicted {
                false
            } else {
                state.graceful_shutdown = true;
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
                true
            }
        };
        if notified {
            self.shared.notify.notify_waiters();
        }
        notified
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

struct SubscriberEntry {
    sender: ClientSender,
    last_sent_seq: u64,
}

struct TabInner {
    terminal: Terminal,
    ring: SeqEventRing,
    size: TabGridSize,
    screen_max_lines: usize,
    subscribers: HashMap<u64, SubscriberEntry>,
    focused_clients: HashSet<u64>,
    conpty_fallback: bool,
    pending_history_dir: Option<PathBuf>,
    /// Set when on-disk history could not be loaded due to a key-load failure or transient I/O
    /// error; prevents compaction or WAL appends from overwriting preserved on-disk history.
    preserve_unloaded_disk_history: bool,
}

/// Snapshot returned after mutating a tab's [`TabAgentStatusTracker`], carrying fused
/// runtime status, watchdog timer hint, and Track 2 notification routing metadata.
#[derive(Debug, Clone)]
pub struct TabStatusUpdate {
    pub status: TabAgentStatus,
    pub runtime_status: PaneRuntimeStatus,
    pub timer_hint: TrackerTimerHint,
    pub is_focused: bool,
    pub agent_event: Option<SemanticAttentionEvent>,
    pub task_event: Option<SemanticAttentionEvent>,
    pub prompt_summary: Option<String>,
    pub active_agent_name: Option<String>,
    pub active_task_name: Option<String>,
    pub raw_osc_title: Option<String>,
    pub duration: Option<Duration>,
    pub exit_code: Option<i32>,
}

impl TabStatusUpdate {
    fn inactive() -> Self {
        Self {
            status: TabAgentStatus::None,
            runtime_status: PaneRuntimeStatus::default(),
            timer_hint: TrackerTimerHint::None,
            is_focused: false,
            agent_event: None,
            task_event: None,
            prompt_summary: None,
            active_agent_name: None,
            active_task_name: None,
            raw_osc_title: None,
            duration: None,
            exit_code: None,
        }
    }
}

/// Authoritative server-side terminal session owning a `libghostty-vt` `Terminal`,
/// sequenced event ring, subscriber registry, and deadlock-free per-tab PTY writer queue.
pub struct TabSession {
    id: TabId,
    pty_write_tx: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    current_pty: Arc<Mutex<(u64, Option<Arc<PtyHandle>>)>>,
    pty_resize_lock: Mutex<()>,
    pty_gen: Arc<AtomicU64>,
    pty_write_tap: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>,
    history_writer: Option<HistoryWriter>,
    history_cipher_provider: Option<Arc<HistoryCipherProvider>>,
    inner: Mutex<TabInner>,
    pending_events: Arc<Mutex<Vec<TerminalEvent>>>,
    pending_bell_queued: Arc<AtomicBool>,
    pending_osc9_queued: Arc<AtomicU64>,
    last_bell_notify_at: Mutex<Option<Instant>>,
    last_osc9_notify_at: Mutex<Option<Instant>>,
    ground_notify: Arc<Notify>,
    next_sync_id: AtomicU64,
    last_activity: Mutex<Instant>,
    last_pty_output_at: Mutex<Option<Instant>>,
    last_cwd_sample: Mutex<Option<Instant>>,
    last_sampled_os_cwd: Mutex<Option<PathBuf>>,
    agent_status_tracker: Mutex<TabAgentStatusTracker>,
    pending_initial_command: Mutex<Option<(u64, String)>>,
    launched_with_initial_command: AtomicBool,
    dormant: AtomicBool,
    closed: AtomicBool,
}

type PtyWriterParts = (
    mpsc::UnboundedSender<(u64, Vec<u8>)>,
    Arc<Mutex<(u64, Option<Arc<PtyHandle>>)>>,
    Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>,
);

fn spawn_pty_writer_thread(id: &str) -> PtyWriterParts {
    let (pty_write_tx, mut pty_write_rx) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();
    let current_pty: Arc<Mutex<(u64, Option<Arc<PtyHandle>>)>> = Arc::new(Mutex::new((0, None)));
    let pty_write_tap: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>> =
        Arc::new(Mutex::new(None));

    // Spawn dedicated per-tab PTY writer thread. ALL writes (user PtyInput,
    // TerminalEvent::WritePty, and ?1004 focus sequences) serialize through this
    // single FIFO queue and NEVER block while holding `TabInner` lock.
    // Every message is stamped with its originating `pty_gen`; stale writes queued
    // before a RestartTab or close are dropped before touching the new PTY handle.
    let writer_pty = Arc::clone(&current_pty);
    let writer_tap = Arc::clone(&pty_write_tap);
    let thread_name = format!("dorat-ptywr-{}", id.chars().take(12).collect::<String>());
    let _ = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            while let Some((msg_gen, bytes)) = pty_write_rx.blocking_recv() {
                if bytes.is_empty() {
                    continue;
                }
                let (cur_gen, handle) = {
                    let guard = writer_pty.lock().unwrap_or_else(|e| e.into_inner());
                    (guard.0, guard.1.clone())
                };
                if cur_gen != msg_gen {
                    continue;
                }
                if let Some(tap) = writer_tap.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = tap.send(bytes.clone());
                }
                if let Some(pty) = handle
                    && let Err(e) = pty.write_all(&bytes)
                {
                    tracing::debug!(error = %e, "pty writer thread write_all error");
                }
            }
        });

    (pty_write_tx, current_pty, pty_write_tap)
}

/// Moves an unreadable encrypted history file (AEAD authentication failure) aside to
/// `<file>.quarantine` instead of deleting it permanently, preventing irreversible data loss
/// on unexpected key mismatches while unblocking clean tab hydration.
fn quarantine_unreadable_history_file(path: &Path) -> Option<PathBuf> {
    let mut os = path.as_os_str().to_os_string();
    os.push(".quarantine");
    let quarantine_path = PathBuf::from(os);
    if std::fs::rename(path, &quarantine_path).is_ok() {
        return Some(quarantine_path);
    }
    let _ = std::fs::remove_file(&quarantine_path);
    if std::fs::rename(path, &quarantine_path).is_ok() {
        return Some(quarantine_path);
    }
    let _ = std::fs::remove_file(path);
    None
}

impl TabSession {
    pub fn new(
        id: TabId,
        size: TabGridSize,
        scrollback_max_bytes: usize,
        screen_max_lines: usize,
        theme: &ThemeColors,
        history_writer: Option<HistoryWriter>,
    ) -> Result<Arc<Self>, VtError> {
        let clamped_size = TabGridSize {
            cols: size.cols.max(MIN_COLS),
            rows: size.rows.max(MIN_ROWS),
            cell_w_px: size.cell_w_px.max(1),
            cell_h_px: size.cell_h_px.max(1),
        };

        let (pty_write_tx, current_pty, pty_write_tap) = spawn_pty_writer_thread(&id);
        let pty_gen = Arc::new(AtomicU64::new(0));
        let pending_events: Arc<Mutex<Vec<TerminalEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_bell_queued = Arc::new(AtomicBool::new(false));
        let pending_osc9_queued = Arc::new(AtomicU64::new(0));

        let cb_write_tx = pty_write_tx.clone();
        let cb_pty_gen = Arc::clone(&pty_gen);
        let cb_events = Arc::clone(&pending_events);
        let cb_bell_queued = Arc::clone(&pending_bell_queued);
        let cb_osc9_queued = Arc::clone(&pending_osc9_queued);
        let term_cfg = TerminalConfig {
            cols: clamped_size.cols,
            rows: clamped_size.rows,
            cell_w_px: clamped_size.cell_w_px,
            cell_h_px: clamped_size.cell_h_px,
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
                    let cur_gen = cb_pty_gen.load(Ordering::Acquire);
                    let _ = cb_write_tx.send((cur_gen, bytes));
                }
                TerminalEvent::Bell => {
                    // P2-1: O(1) coalesce BEL flood within a single PTY output batch.
                    if !cb_bell_queued.swap(true, Ordering::AcqRel) {
                        cb_events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(TerminalEvent::Bell);
                    }
                }
                ev @ TerminalEvent::DesktopNotification { .. } => {
                    // P2-1: Cap queued OSC 9 notifications per PTY batch to bound memory/queue load.
                    if cb_osc9_queued.fetch_add(1, Ordering::AcqRel) < 4 {
                        cb_events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(ev);
                    }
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
            pty_gen,
            pty_write_tap,
            history_writer,
            history_cipher_provider: None,
            inner: Mutex::new(TabInner {
                terminal,
                ring: SeqEventRing::new(DEFAULT_EVENT_RING_BYTES),
                size: clamped_size,
                screen_max_lines,
                subscribers: HashMap::new(),
                focused_clients: HashSet::new(),
                conpty_fallback: false,
                pending_history_dir: None,
                preserve_unloaded_disk_history: false,
            }),
            pending_events,
            pending_bell_queued,
            pending_osc9_queued,
            last_bell_notify_at: Mutex::new(None),
            last_osc9_notify_at: Mutex::new(None),
            ground_notify: Arc::new(Notify::new()),
            next_sync_id: AtomicU64::new(1),
            last_activity: Mutex::new(Instant::now()),
            last_pty_output_at: Mutex::new(None),
            last_cwd_sample: Mutex::new(None),
            last_sampled_os_cwd: Mutex::new(None),
            agent_status_tracker: Mutex::new(TabAgentStatusTracker::new()),
            pending_initial_command: Mutex::new(None),
            launched_with_initial_command: AtomicBool::new(false),
            dormant: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    /// Creates a restored `Dormant` `TabSession` (no OS PTY spawned yet).
    ///
    /// When `tab_history_dir` is `Some(dir)`, disk history replay (`screen.ckpt.zlib` +
    /// `screen.wal`) is deferred lazily until first attach/inspection/wake so server startup
    /// stays O(1) and touches zero encryption key stores regardless of tab count.
    #[allow(clippy::too_many_arguments)]
    pub fn new_dormant(
        id: TabId,
        size: TabGridSize,
        scrollback_max_bytes: usize,
        screen_max_lines: usize,
        theme: &ThemeColors,
        tab_history_dir: Option<&Path>,
        history_writer: Option<HistoryWriter>,
        history_cipher_provider: Option<Arc<HistoryCipherProvider>>,
    ) -> Result<Arc<Self>, VtError> {
        let clamped_size = TabGridSize {
            cols: size.cols.max(MIN_COLS),
            rows: size.rows.max(MIN_ROWS),
            cell_w_px: size.cell_w_px.max(1),
            cell_h_px: size.cell_h_px.max(1),
        };

        let (pty_write_tx, current_pty, pty_write_tap) = spawn_pty_writer_thread(&id);
        let pty_gen = Arc::new(AtomicU64::new(0));
        let pending_events: Arc<Mutex<Vec<TerminalEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_bell_queued = Arc::new(AtomicBool::new(false));
        let pending_osc9_queued = Arc::new(AtomicU64::new(0));

        let cb_write_tx = pty_write_tx.clone();
        let cb_pty_gen = Arc::clone(&pty_gen);
        let cb_events = Arc::clone(&pending_events);
        let cb_bell_queued = Arc::clone(&pending_bell_queued);
        let cb_osc9_queued = Arc::clone(&pending_osc9_queued);

        // Fast O(header+CRC) structural self-heal & seq seeding on cold start (zero decryption,
        // zero KeyStore touch, zero zlib decompression / VT replay):
        // - validates & removes structurally corrupt `screen.ckpt.zlib`, capturing `ckpt_last_seq`
        // - repairs crash-corrupted trailing `screen.wal` frames structurally, capturing max WAL seq
        let mut ckpt_last_seq: u64 = 0;
        let mut max_replayed_seq: u64 = 0;
        let mut cold_start_preserve_disk_history = false;
        if let Some(dir) = tab_history_dir {
            let ckpt_path = dir.join("screen.ckpt.zlib");
            if ckpt_path.exists() {
                match validate_checkpoint_file(&ckpt_path) {
                    Ok(hdr) => {
                        ckpt_last_seq = hdr.last_seq;
                        max_replayed_seq = max_replayed_seq.max(hdr.last_seq);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                        let qpath = quarantine_unreadable_history_file(&ckpt_path);
                        tracing::warn!(
                            tab_id = %id,
                            path = %ckpt_path.display(),
                            quarantine = ?qpath,
                            error = %e,
                            "corrupt screen.ckpt.zlib on cold start; quarantined cleanly"
                        );
                    }
                    Err(e) => {
                        // P2-3: Transient I/O error (EACCES, EMFILE, sharing violation, AV lock):
                        // never delete a potentially valid checkpoint; protect disk history from overwrite.
                        cold_start_preserve_disk_history = true;
                        tracing::warn!(
                            tab_id = %id,
                            path = %ckpt_path.display(),
                            error = %e,
                            "transient I/O error validating screen.ckpt.zlib on cold start; preserving file"
                        );
                    }
                }
            }
            let wal_path = dir.join("screen.wal");
            if std::fs::metadata(&wal_path).is_ok_and(|m| m.len() > 0) {
                match scan_wal_frames_and_repair_structural(&wal_path) {
                    Ok(scan) => {
                        if scan.repaired {
                            tracing::warn!(
                                tab_id = %id,
                                path = %wal_path.display(),
                                "repaired truncated or corrupt trailing WAL frame on cold start"
                            );
                        }
                        max_replayed_seq = max_replayed_seq.max(scan.max_seq);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        cold_start_preserve_disk_history = true;
                        tracing::warn!(
                            tab_id = %id,
                            path = %wal_path.display(),
                            error = %e,
                            "transient I/O error scanning screen.wal on cold start; preserving file"
                        );
                    }
                }
            }
        }
        if let Some(ref hw) = history_writer
            && ckpt_last_seq > 0
        {
            hw.init_tab_ckpt_seq(&id, ckpt_last_seq);
        }

        let pending_history_dir = tab_history_dir.map(Path::to_path_buf);
        let term_cfg = TerminalConfig {
            cols: clamped_size.cols,
            rows: clamped_size.rows,
            cell_w_px: clamped_size.cell_w_px,
            cell_h_px: clamped_size.cell_h_px,
            scrollback_max_bytes,
            continuation_max_bytes: CONTINUATION_MAX_BYTES,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            // Silent replay mode while deferred history awaits lazy hydration.
            enable_write_pty: pending_history_dir.is_none(),
            is_dark: theme.is_dark,
        };

        let mut terminal = Terminal::new(
            term_cfg,
            Some(Box::new(move |ev| match ev {
                TerminalEvent::WritePty(bytes) => {
                    let cur_gen = cb_pty_gen.load(Ordering::Acquire);
                    let _ = cb_write_tx.send((cur_gen, bytes));
                }
                TerminalEvent::Bell => {
                    // P2-1: O(1) coalesce BEL flood within a single PTY output batch.
                    if !cb_bell_queued.swap(true, Ordering::AcqRel) {
                        cb_events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(TerminalEvent::Bell);
                    }
                }
                ev @ TerminalEvent::DesktopNotification { .. } => {
                    // P2-1: Cap queued OSC 9 notifications per PTY batch to bound memory/queue load.
                    if cb_osc9_queued.fetch_add(1, Ordering::AcqRel) < 4 {
                        cb_events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(ev);
                    }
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
            pty_gen,
            pty_write_tap,
            history_writer,
            history_cipher_provider,
            inner: Mutex::new(TabInner {
                terminal,
                ring: SeqEventRing::new_with_start_seq(DEFAULT_EVENT_RING_BYTES, max_replayed_seq),
                size: clamped_size,
                screen_max_lines,
                subscribers: HashMap::new(),
                focused_clients: HashSet::new(),
                conpty_fallback: false,
                pending_history_dir,
                preserve_unloaded_disk_history: cold_start_preserve_disk_history,
            }),
            pending_events,
            pending_bell_queued,
            pending_osc9_queued,
            last_bell_notify_at: Mutex::new(None),
            last_osc9_notify_at: Mutex::new(None),
            ground_notify: Arc::new(Notify::new()),
            next_sync_id: AtomicU64::new(1),
            last_activity: Mutex::new(Instant::now()),
            last_pty_output_at: Mutex::new(None),
            last_cwd_sample: Mutex::new(None),
            last_sampled_os_cwd: Mutex::new(None),
            agent_status_tracker: Mutex::new(TabAgentStatusTracker::new()),
            pending_initial_command: Mutex::new(None),
            launched_with_initial_command: AtomicBool::new(false),
            dormant: AtomicBool::new(true),
            closed: AtomicBool::new(false),
        }))
    }

    /// Lazily replays persisted `screen.ckpt.zlib` + `screen.wal` on first attach/inspection/wake.
    ///
    /// Only queries `history_cipher_provider` when at least one on-disk file carries the
    /// encrypted flag (`flags == 0x01`). Only `Ok(None)` from the key provider counts as a true
    /// `MissingKey` (quarantined rather than deleted); ANY `Err` from key loading or transient
    /// filesystem `io::Error` preserves on-disk files untouched and sets
    /// `preserve_unloaded_disk_history = true` so later compaction/plaintext switches cannot
    /// overwrite them.
    fn ensure_history_hydrated_locked(&self, inner: &mut TabInner) {
        let Some(dir) = inner.pending_history_dir.take() else {
            return;
        };

        let _ = inner.terminal.set_write_pty_enabled(false);
        let mut ckpt_last_seq: u64 = 0;
        let mut max_replayed_seq: u64 = 0;
        let mut current_size = inner.size;
        let mut unloaded_disk_history = false;

        let ckpt_path = dir.join("screen.ckpt.zlib");
        let ckpt_bytes = match std::fs::read(&ckpt_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                // P2-3: Transient I/O error reading checkpoint: preserve untouched & block overwrites.
                unloaded_disk_history = true;
                tracing::warn!(
                    tab_id = %self.id,
                    path = %ckpt_path.display(),
                    error = %e,
                    "transient I/O error reading screen.ckpt.zlib during hydration; preserving file"
                );
                None
            }
        };
        let ckpt_is_encrypted = ckpt_bytes
            .as_ref()
            .is_some_and(|bytes| is_checkpoint_bytes_encrypted(bytes));

        let wal_path = dir.join("screen.wal");
        let mut wal_io_failed = false;
        let wal_scan = match std::fs::metadata(&wal_path) {
            Ok(meta) if meta.len() > 0 => match scan_wal_frames_and_repair_structural(&wal_path) {
                Ok(scan) => Some(scan),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    wal_io_failed = true;
                    unloaded_disk_history = true;
                    tracing::warn!(
                        tab_id = %self.id,
                        path = %wal_path.display(),
                        error = %e,
                        "transient I/O error scanning screen.wal during hydration; preserving file"
                    );
                    None
                }
            },
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                wal_io_failed = true;
                unloaded_disk_history = true;
                tracing::warn!(
                    tab_id = %self.id,
                    path = %wal_path.display(),
                    error = %e,
                    "transient I/O error stating screen.wal during hydration; preserving file"
                );
                None
            }
        };
        let wal_has_encrypted = wal_scan.is_some_and(|s| s.has_encrypted_frames);
        if wal_scan.is_some_and(|s| s.repaired) {
            tracing::warn!(
                tab_id = %self.id,
                path = %wal_path.display(),
                "repaired truncated or corrupt trailing WAL frame"
            );
        }

        let mut cipher: Option<Arc<HistoryCipher>> = None;
        let mut key_load_error: Option<String> = None;
        if (ckpt_is_encrypted || wal_has_encrypted)
            && let Some(ref provider) = self.history_cipher_provider
        {
            // P1-2: ONLY `Ok(None)` means the key genuinely does not exist (`MissingKey`).
            // ANY `Err` (`KeyUnavailable`, `KeyStore`, `Io`, invalid length, etc.) must preserve
            // encrypted history files untouched and block overwrites for this tab.
            match provider.get_existing() {
                Ok(c) => cipher = c,
                Err(e) => {
                    tracing::warn!(
                        tab_id = %self.id,
                        error = %e,
                        "failed to load scrollback encryption key during hydration; preserving encrypted files"
                    );
                    key_load_error = Some(e.to_string());
                }
            }
        }

        if let Some(bytes) = ckpt_bytes {
            if ckpt_is_encrypted
                && let Some(ref reason) = key_load_error
            {
                unloaded_disk_history = true;
                tracing::warn!(
                    tab_id = %self.id,
                    reason = %reason,
                    "scrollback encryption key unreadable; skipping encrypted checkpoint without deleting"
                );
            } else {
                match decode_checkpoint_with_cipher(&bytes, cipher.as_deref()) {
                    Ok((hdr, raw_replay)) => {
                        if hdr.cols > 0 && hdr.rows > 0 {
                            let nc = hdr.cols.max(MIN_COLS);
                            let nr = hdr.rows.max(MIN_ROWS);
                            if (nc, nr) != (current_size.cols, current_size.rows)
                                && inner
                                    .terminal
                                    .resize(nc, nr, current_size.cell_w_px, current_size.cell_h_px)
                                    .is_ok()
                            {
                                current_size.cols = nc;
                                current_size.rows = nr;
                            }
                        }
                        inner.terminal.vt_write(&raw_replay);
                        ckpt_last_seq = hdr.last_seq;
                        max_replayed_seq = max_replayed_seq.max(hdr.last_seq);
                    }
                    Err(e) => match classify_crypto_error(&e) {
                        Some(HistoryCryptoError::MissingKey) => {
                            let qpath = quarantine_unreadable_history_file(&ckpt_path);
                            tracing::warn!(
                                tab_id = %self.id,
                                quarantine = ?qpath,
                                "unable to decrypt screen.ckpt.zlib (missing key); quarantined without deleting"
                            );
                        }
                        Some(HistoryCryptoError::AuthenticationFailed) => {
                            let qpath = quarantine_unreadable_history_file(&ckpt_path);
                            tracing::warn!(
                                tab_id = %self.id,
                                quarantine = ?qpath,
                                "unable to decrypt screen.ckpt.zlib (AEAD authentication failure); quarantined without deleting"
                            );
                        }
                        Some(other) => {
                            unloaded_disk_history = true;
                            tracing::warn!(
                                tab_id = %self.id,
                                error = %other,
                                "scrollback encryption key error during checkpoint decode; preserving screen.ckpt.zlib"
                            );
                        }
                        None if e.kind() == std::io::ErrorKind::InvalidData => {
                            let qpath = quarantine_unreadable_history_file(&ckpt_path);
                            tracing::warn!(
                                tab_id = %self.id,
                                path = %ckpt_path.display(),
                                quarantine = ?qpath,
                                error = %e,
                                "corrupt screen.ckpt.zlib; quarantined and continuing cleanly"
                            );
                        }
                        None => {
                            unloaded_disk_history = true;
                            tracing::warn!(
                                tab_id = %self.id,
                                path = %ckpt_path.display(),
                                error = %e,
                                "transient I/O error decoding screen.ckpt.zlib; preserving file"
                            );
                        }
                    },
                }
            }
        }

        if wal_io_failed {
            // Already logged & marked `unloaded_disk_history = true` above.
        } else if wal_has_encrypted
            && let Some(ref reason) = key_load_error
        {
            unloaded_disk_history = true;
            tracing::warn!(
                tab_id = %self.id,
                reason = %reason,
                "scrollback encryption key unreadable; skipping encrypted WAL without deleting"
            );
        } else {
            match read_wal_frames_and_repair_with_cipher(&wal_path, cipher.as_deref()) {
                Ok((frames, repaired)) => {
                    if repaired {
                        tracing::warn!(
                            tab_id = %self.id,
                            path = %wal_path.display(),
                            "repaired truncated or corrupt trailing WAL frame"
                        );
                    }
                    for frame in frames {
                        max_replayed_seq = max_replayed_seq.max(frame.seq);
                        if frame.seq <= ckpt_last_seq {
                            continue;
                        }
                        match frame.kind {
                            WalFrameKind::PtyOutputZlib => {
                                match decode_pty_output_wal_payload(&frame.payload) {
                                    Ok(raw) => inner.terminal.vt_write(&raw),
                                    Err(e) => {
                                        tracing::warn!(
                                            tab_id = %self.id,
                                            seq = frame.seq,
                                            error = %e,
                                            "corrupt WAL zlib payload; stopping WAL replay"
                                        );
                                        break;
                                    }
                                }
                            }
                            WalFrameKind::Resize => match decode_resize_wal_payload(&frame.payload)
                            {
                                Ok((c, r)) => {
                                    let nc = c.max(MIN_COLS);
                                    let nr = r.max(MIN_ROWS);
                                    if inner
                                        .terminal
                                        .resize(
                                            nc,
                                            nr,
                                            current_size.cell_w_px,
                                            current_size.cell_h_px,
                                        )
                                        .is_ok()
                                    {
                                        current_size.cols = nc;
                                        current_size.rows = nr;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        tab_id = %self.id,
                                        seq = frame.seq,
                                        error = %e,
                                        "corrupt WAL resize payload; ignoring frame"
                                    );
                                }
                            },
                        }
                    }
                }
                Err(e) => match classify_crypto_error(&e) {
                    Some(HistoryCryptoError::MissingKey) => {
                        let qpath = quarantine_unreadable_history_file(&wal_path);
                        tracing::warn!(
                            tab_id = %self.id,
                            quarantine = ?qpath,
                            "unable to decrypt screen.wal (missing key); quarantined without deleting"
                        );
                    }
                    Some(HistoryCryptoError::AuthenticationFailed) => {
                        let qpath = quarantine_unreadable_history_file(&wal_path);
                        tracing::warn!(
                            tab_id = %self.id,
                            quarantine = ?qpath,
                            "unable to decrypt screen.wal (AEAD authentication failure); quarantined without deleting"
                        );
                    }
                    Some(other) => {
                        unloaded_disk_history = true;
                        tracing::warn!(
                            tab_id = %self.id,
                            error = %other,
                            "scrollback encryption key error during WAL replay; preserving screen.wal"
                        );
                    }
                    None => {
                        unloaded_disk_history = true;
                        tracing::warn!(
                            tab_id = %self.id,
                            path = %wal_path.display(),
                            error = %e,
                            "transient I/O error reading screen.wal; preserving file"
                        );
                    }
                },
            }
        }

        // Record whether on-disk history was left unread so compaction and WAL writes never
        // overwrite preserved encrypted/unreadable history (P1-1, P1-2, P2-3, P2-4).
        inner.preserve_unloaded_disk_history = unloaded_disk_history;

        self.reset_terminal_after_replay_locked(inner, false);

        inner.size = current_size;
        if max_replayed_seq > inner.ring.current_seq() {
            inner.ring = SeqEventRing::new_with_start_seq(DEFAULT_EVENT_RING_BYTES, max_replayed_seq);
        }
        if let Some(ref hw) = self.history_writer
            && ckpt_last_seq > 0
        {
            hw.init_tab_ckpt_seq(&self.id, ckpt_last_seq);
        }
    }

    /// Resets TUI modes after silent VT replay (shared between dormant disk hydration and
    /// closed-tab restore), draining Kitty keyboard stacks, restoring primary cursor position,
    /// clearing replay side-effect events, and re-enabling `WritePty`.
    fn reset_terminal_after_replay_locked(&self, inner: &mut TabInner, ensure_fresh_line: bool) {
        // Abort any incomplete escape/CSI/OSC sequence left by a mid-sequence crash.
        if !inner.terminal.is_vt_ground() {
            inner.terminal.vt_write(b"\x18");
        }

        // CRITICAL alt-screen cursor order:
        // 1. Exit alternate screen FIRST so the primary screen & its cursor are active.
        //    Drain the alternate screen's independent 8-slot Kitty keyboard stack before leaving
        //    (Ghostty `switchScreen` preserves per-screen `FlagStack` state across transitions).
        if inner.terminal.is_alt_screen() {
            inner.terminal.vt_write(b"\x1b[<99u");
            if inner.terminal.is_mode_enabled(1049, false) {
                inner.terminal.vt_write(b"\x1b[?1049l\x1b[?1047l\x1b[?47l");
            } else {
                inner.terminal.vt_write(b"\x1b[?1047l\x1b[?47l");
            }
        }
        // 2. Read primary-screen cursor position (0-indexed) BEFORE DECSTBM (\x1b[r) homes it.
        let (cx, cy) = inner.terminal.cursor_position();
        // 3. Feed full TUI mode reset sequence.
        //    `\x1b[<99u` drains Ghostty's entire 8-slot Kitty keyboard `FlagStack` (and clears
        //    `CSI =` flags), `\x1b[>4m` clears `modifyOtherKeys`, and `\x1b[2l` clears KAM.
        inner.terminal.vt_write(
            b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1004l\x1b[?2026l\x1b[<99u\x1b[>4m\x1b[2l\x1b(B\x0f\x1b[r\x1b[?25h\x1b[0m",
        );
        // 4. Restore primary-screen cursor via 1-indexed CUP so new shell prompts do not overwrite row 0.
        let cup = format!("\x1b[{};{}H", usize::from(cy) + 1, usize::from(cx) + 1);
        inner.terminal.vt_write(cup.as_bytes());
        if ensure_fresh_line && cx > 0 {
            inner.terminal.vt_write(b"\r\n");
        }
        // 5. Drain any pending events collected during silent replay.
        self.pending_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_bell_queued.store(false, Ordering::Release);
        self.pending_osc9_queued.store(0, Ordering::Release);
        // 6. Re-enable WritePty & notification callbacks so live shell queries receive responses.
        let _ = inner.terminal.set_write_pty_enabled(true);
    }

    /// Hydrates any deferred on-disk history into memory (decrypting via `history_cipher_provider`
    /// if encrypted) BEFORE closing a Dormant tab so `capture_primary_checkpoint` can produce a
    /// plaintext `DCKP` snapshot for `ClosedLocalTabs` before `remove_tab_dir` deletes disk files.
    pub fn hydrate_for_checkpoint_capture(&self) {
        if self.is_closed() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
    }

    /// Silently replays a plaintext `DCKP` checkpoint into a freshly created `TabSession` BEFORE
    /// spawning its new login shell PTY, resetting all TUI modes and reflowing to `target_size`.
    pub fn seed_reopened_checkpoint(
        &self,
        ckpt_bytes: &[u8],
        target_size: TabGridSize,
    ) -> io::Result<()> {
        if ckpt_bytes.is_empty() {
            return Ok(());
        }
        // Blueprint P1-1: ClosedLocalTabs ALWAYS stores plaintext DCKP (`flags == 0x00`).
        let (hdr, raw_replay) = decode_checkpoint(ckpt_bytes)?;
        let clamped_target = TabGridSize {
            cols: target_size.cols.max(MIN_COLS),
            rows: target_size.rows.max(MIN_ROWS),
            cell_w_px: target_size.cell_w_px.max(1),
            cell_h_px: target_size.cell_h_px.max(1),
        };

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = inner.terminal.set_write_pty_enabled(false);
        if hdr.cols > 0 && hdr.rows > 0 {
            let nc = hdr.cols.max(MIN_COLS);
            let nr = hdr.rows.max(MIN_ROWS);
            let (cur_c, cur_r) = inner.terminal.size();
            if (nc, nr) != (cur_c, cur_r) {
                let _ = inner.terminal.resize(
                    nc,
                    nr,
                    clamped_target.cell_w_px,
                    clamped_target.cell_h_px,
                );
            }
        }
        inner.terminal.vt_write(&raw_replay);
        self.reset_terminal_after_replay_locked(&mut inner, true);

        let (cur_c, cur_r) = inner.terminal.size();
        if (cur_c, cur_r) != (clamped_target.cols, clamped_target.rows)
            || inner.size.cell_w_px != clamped_target.cell_w_px
            || inner.size.cell_h_px != clamped_target.cell_h_px
        {
            let _ = inner.terminal.resize(
                clamped_target.cols,
                clamped_target.rows,
                clamped_target.cell_w_px,
                clamped_target.cell_h_px,
            );
        }
        inner.size = clamped_target;
        Ok(())
    }

    /// Discards any deferred disk history path (called when history persistence is disabled).
    /// Preserves `preserve_unloaded_disk_history` so previously unreadable encrypted files remain
    /// protected against accidental overwrite if persistence is later re-enabled.
    pub fn discard_pending_history(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pending_history_dir.take().is_some() {
            let _ = inner.terminal.set_write_pty_enabled(true);
        }
    }

    /// Discards deferred disk history AND clears the `preserve_unloaded_disk_history` guard
    /// (called only on explicit `ClearHistoryCache` after the user requests deleting history).
    pub fn clear_pending_and_preserved_history(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pending_history_dir.take().is_some() {
            let _ = inner.terminal.set_write_pty_enabled(true);
        }
        inner.preserve_unloaded_disk_history = false;
    }

    pub fn is_dormant(&self) -> bool {
        self.dormant.load(Ordering::Acquire)
    }

    /// Atomically clears the `dormant` flag, returning `true` only to the single winner
    /// responsible for waking this tab's PTY.
    pub fn clear_dormant(&self) -> bool {
        self.dormant.swap(false, Ordering::AcqRel)
    }

    pub fn set_dormant(&self, dormant: bool) {
        self.dormant.store(dormant, Ordering::Release);
    }

    pub fn has_live_pty(&self) -> bool {
        self.current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .is_some()
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
        inner.terminal.cursor_position()
    }

    /// Returns `(cursor_x, prefix_text)` for the active row strictly before the cursor,
    /// hydrating persisted history first if needed.
    pub fn cursor_row_prefix_text(&self) -> (u16, String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
        let (cx, cy) = inner.terminal.cursor_position();
        let prefix = inner
            .terminal
            .active_row_prefix_text(cx, cy)
            .unwrap_or_default();
        (cx, prefix)
    }

    pub fn is_alt_screen(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
        inner.terminal.is_alt_screen()
    }

    pub fn is_mouse_tracking_enabled(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
        inner.terminal.is_mouse_tracking_enabled()
    }

    /// Samples the foreground process CWD from the live PTY handle off-lock (macOS `proc_pidinfo`).
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        let pty = self
            .current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .clone()?;
        pty.foreground_cwd()
    }

    /// Returns the resolved Windows shell executable path used to spawn the live PTY off-lock,
    /// or `None` on Unix or when no PTY is attached.
    pub fn shell_exe(&self) -> Option<String> {
        let pty = self
            .current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .clone()?;
        pty.shell_exe().map(ToOwned::to_owned)
    }

    /// Best-effort snapshot of the foreground process attached to the live PTY off-lock.
    pub fn foreground_process(
        &self,
        recognizes: &dyn Fn(&str) -> bool,
    ) -> Option<ForegroundProcessInfo> {
        let pty = self
            .current_pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .clone()?;
        pty.foreground_process(recognizes)
    }

    /// Updates the high-output rate threshold (bytes/sec) for this tab's runtime tracker.
    pub fn set_high_output_threshold(&self, threshold_bytes_per_sec: u64) {
        self.agent_status_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_high_output_threshold(threshold_bytes_per_sec);
    }

    /// Propagates Track 2 task detection & prompt summary config alongside the high-output
    /// rate threshold to this tab's [`TabAgentStatusTracker`].
    pub fn apply_perception_config(
        &self,
        threshold_bytes_per_sec: u64,
        task_config: TaskDetectionConfig,
        include_prompt_summary: bool,
    ) {
        let mut tracker = self
            .agent_status_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        tracker.set_high_output_threshold(threshold_bytes_per_sec);
        tracker.set_task_config(task_config);
        tracker.set_include_prompt_summary(include_prompt_summary);
    }

    /// Registers a single-shot initial command bound to `pty_gen` for OSC 133;A / fallback injection.
    pub fn set_pending_initial_command(&self, pty_gen: u64, command: String) {
        *self
            .pending_initial_command
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((pty_gen, command));
    }

    /// Returns `true` if a pending initial command is still armed for `expected_gen`.
    pub fn has_pending_initial_command(&self, expected_gen: u64) -> bool {
        self.pending_initial_command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(pty_gen, _)| *pty_gen == expected_gen)
    }

    /// Atomically takes the pending initial command ONLY if it matches `expected_gen`.
    pub fn take_pending_initial_command_if_gen(&self, expected_gen: u64) -> Option<String> {
        let mut guard = self
            .pending_initial_command
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|(pty_gen, _)| *pty_gen == expected_gen)
        {
            guard.take().map(|(_, cmd)| cmd)
        } else {
            None
        }
    }

    /// Cancels any un-injected pending initial command (on close, restart, or PTY exit).
    pub fn clear_pending_initial_command(&self) {
        *self
            .pending_initial_command
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Permanently marks this tab as launched via an `initial_command` (e.g. SSH Quick Connect).
    /// Sticky for the entire tab lifetime so closed-tab restore never resurrects a remote session
    /// as a local shell (Blueprint P1-4).
    pub fn mark_launched_with_initial_command(&self) {
        self.launched_with_initial_command
            .store(true, Ordering::Release);
    }

    pub fn was_launched_with_initial_command(&self) -> bool {
        self.launched_with_initial_command.load(Ordering::Acquire)
    }

    fn snapshot_tracker_update(
        tracker: &mut TabAgentStatusTracker,
        now: Instant,
        is_focused: bool,
    ) -> TabStatusUpdate {
        let status = tracker.status();
        let runtime_status = tracker.runtime_status(now);
        let timer_hint = tracker.timer_hint(now);
        let agent_event = tracker.agent_semantic_event();
        let task_event = tracker.task_semantic_event();
        let prompt_summary = tracker.prompt_summary().map(str::to_string);
        let active_agent_name = tracker.active_agent_display_name().map(str::to_string);
        let active_task_name = tracker.active_task_display_name().map(str::to_string);
        let raw_title = tracker.raw_osc_title().trim();
        let raw_osc_title = if raw_title.is_empty() {
            None
        } else {
            Some(raw_title.to_string())
        };
        let duration = tracker.last_duration();
        let exit_code = tracker.last_exit_code();
        TabStatusUpdate {
            status,
            runtime_status,
            timer_hint,
            is_focused,
            agent_event,
            task_event,
            prompt_summary,
            active_agent_name,
            active_task_name,
            raw_osc_title,
            duration,
            exit_code,
        }
    }

    /// Evaluates a mutation on this tab's [`TabAgentStatusTracker`] off `TabInner` lock using
    /// lazy [`PerceptionContext`] probes (Blueprint P2-1), skipping dormant and closed tabs.
    pub fn update_agent_status<F>(&self, f: F) -> TabStatusUpdate
    where
        F: FnOnce(&mut TabAgentStatusTracker, &PerceptionContext<'_>),
    {
        if self.is_closed() || self.is_dormant() {
            return TabStatusUpdate::inactive();
        }
        let now = Instant::now();
        let is_focused = self.has_focused_clients();
        let probe_fg = |recognizes: &dyn Fn(&str) -> bool| self.foreground_process(recognizes);
        let read_screen = || self.viewport_plain_text().ok();
        let is_alt_screen = || self.is_alt_screen();
        let screen_cols = || usize::from(self.size().cols);
        let ctx = PerceptionContext {
            now,
            is_focused,
            probe_foreground: &probe_fg,
            read_screen: &read_screen,
            is_alt_screen: &is_alt_screen,
            screen_cols: &screen_cols,
        };
        let mut tracker = self
            .agent_status_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f(&mut tracker, &ctx);
        Self::snapshot_tracker_update(&mut tracker, now, is_focused)
    }

    /// Resets this tab's [`TabAgentStatusTracker`] (used on `RestartTab`).
    pub fn reset_agent_status(&self) -> TabStatusUpdate {
        let now = Instant::now();
        let is_focused = self.has_focused_clients();
        let mut tracker = self
            .agent_status_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = tracker.on_restart_tab();
        Self::snapshot_tracker_update(&mut tracker, now, is_focused)
    }

    /// Seeds the baseline OS foreground CWD right after PTY spawn so subsequent real `cd` changes
    /// are detected without clobbering OSC 7 updates when the local OS cwd is unchanged.
    pub fn reset_os_cwd_baseline(&self, initial_cwd: Option<PathBuf>) {
        let normalized = initial_cwd.map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        *self
            .last_sampled_os_cwd
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = normalized;
    }

    /// Records the latest sampled OS foreground CWD and returns `true` ONLY when a previous
    /// baseline existed and the OS CWD actually changed from it.
    pub fn record_sampled_os_cwd(&self, os_cwd: PathBuf) -> bool {
        let normalized = std::fs::canonicalize(&os_cwd).unwrap_or(os_cwd);
        let mut guard = self
            .last_sampled_os_cwd
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let changed = match guard.as_ref() {
            Some(prev) => prev != &normalized,
            None => false,
        };
        *guard = Some(normalized);
        changed
    }

    /// Throttle gate (`>= min_interval`) for periodic foreground CWD sampling on tab switch.
    pub fn should_sample_cwd(&self, min_interval: Duration) -> bool {
        let mut guard = self
            .last_cwd_sample
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(last) = *guard
            && now.duration_since(last) < min_interval
        {
            return false;
        }
        *guard = Some(now);
        true
    }

    /// Captures an atomic primary-screen checkpoint under `TabInner` lock.
    ///
    /// When `allow_alt_screen == false` (normal threshold compaction), returns `AltScreen` or
    /// `NotGround` instead of capturing unless `!term.is_alt_screen() && term.is_vt_ground()`.
    /// When `allow_alt_screen == true` (graceful shutdown), uses single-pass
    /// `format_primary_screen_replay` so alt-screen tabs still preserve their primary history.
    pub fn capture_primary_checkpoint(
        &self,
        max_lines: usize,
        allow_alt_screen: bool,
    ) -> CaptureOutcome {
        if self.is_closed() {
            return CaptureOutcome::MissingOrClosed;
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pending_history_dir.is_some() || inner.preserve_unloaded_disk_history {
            // Untouched dormant tab OR tab whose on-disk history could not be loaded (key store
            // error / transient I/O error): preserve existing on-disk checkpoint/WAL untouched.
            return CaptureOutcome::PreserveExisting;
        }
        if !allow_alt_screen {
            if inner.terminal.is_alt_screen() {
                return CaptureOutcome::AltScreen;
            }
            if !inner.terminal.is_vt_ground() {
                return CaptureOutcome::NotGround;
            }
        }
        let last_seq = inner.ring.current_seq();
        let (cols, rows) = inner.terminal.size();
        match inner.terminal.format_primary_screen_replay(max_lines) {
            Ok(replay) => CaptureOutcome::Captured(CapturedCheckpoint {
                last_seq,
                cols,
                rows,
                max_lines: u32::try_from(max_lines).unwrap_or(u32::MAX),
                replay,
            }),
            Err(e) => {
                tracing::warn!(
                    tab_id = %self.id,
                    error = %e,
                    "failed to format primary screen replay for checkpoint"
                );
                CaptureOutcome::Error
            }
        }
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

    /// Installs a new live `PtyHandle` bound to `pty_gen` (returning any previous handle to be
    /// killed/dropped off-lock). Atomically updates the writer thread's active generation so
    /// queued inputs from an earlier generation are discarded rather than written to the new PTY.
    pub fn replace_pty(&self, pty_gen: u64, pty: Option<Arc<PtyHandle>>) -> Option<Arc<PtyHandle>> {
        let fallback = pty
            .as_ref()
            .is_some_and(|handle| handle.is_conpty_fallback());
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.conpty_fallback = fallback;
        }
        let mut guard = self.current_pty.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = pty_gen;
        std::mem::replace(&mut guard.1, pty)
    }

    /// Marks this tab closed, clears subscribers, cancels any pending initial command,
    /// unblocks any blocked PTY writer thread via `pty.shutdown()`, and extracts the current
    /// `PtyHandle` for asynchronous teardown.
    pub fn close_and_take_pty(&self) -> Option<Arc<PtyHandle>> {
        self.closed.store(true, Ordering::Release);
        let closed_gen = self.next_pty_gen();
        self.clear_pending_initial_command();
        self.ground_notify.notify_waiters();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for sub in inner.subscribers.values() {
                sub.sender.cancel_history_for_tab(&self.id);
            }
            inner.subscribers.clear();
            inner.focused_clients.clear();
        }
        let pty = self.replace_pty(closed_gen, None);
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

    /// Enqueues raw bytes onto the per-tab ordered PTY writer channel stamped with the current
    /// PTY generation.
    pub fn enqueue_pty_write(&self, bytes: Vec<u8>) {
        let pty_gen = self.current_pty_gen();
        self.enqueue_pty_write_for_gen(pty_gen, bytes);
    }

    /// Enqueues raw bytes onto the per-tab ordered PTY writer channel strictly bound to
    /// `expected_gen`. If the tab restarts or closes before the writer thread consumes the
    /// message, the stale payload is dropped without touching the new PTY.
    pub fn enqueue_pty_write_for_gen(&self, expected_gen: u64, bytes: Vec<u8>) {
        if !bytes.is_empty() && !self.is_closed() && self.current_pty_gen() == expected_gen {
            self.touch_activity();
            let _ = self.pty_write_tx.send((expected_gen, bytes));
        }
    }

    /// Returns elapsed duration since the most recent PTY output arrived on this tab, or `None`
    /// if no PTY output has been observed yet.
    pub fn last_pty_output_age(&self) -> Option<Duration> {
        self.last_pty_output_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed())
    }

    /// Resets the observed PTY output timestamp (called when installing a fresh PTY generation).
    pub fn reset_pty_output_timestamp(&self) {
        *self
            .last_pty_output_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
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

    /// Extracts plain text across the live active screen (`GHOSTTY_POINT_TAG_ACTIVE`,
    /// never scrolled-back viewport history).
    pub fn viewport_plain_text(&self) -> Result<String, VtError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_history_hydrated_locked(&mut inner);
        inner.terminal.viewport_plain_text()
    }

    /// Applies updated host theme colors, scrollback byte limit, and dynamic `screen_max_lines`
    /// to the authoritative terminal.
    pub fn apply_config_update(
        &self,
        theme: &ThemeColors,
        scrollback_max_bytes: usize,
        screen_max_lines: usize,
    ) -> Result<(), VtError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.terminal.apply_default_theme(theme)?;
        inner.terminal.set_scrollback_max_bytes(scrollback_max_bytes)?;
        inner.screen_max_lines = screen_max_lines;
        Ok(())
    }

    /// Runs one bounded incremental scrollback compression pass if idle and unfocused.
    pub fn compress_if_idle(&self, idle_threshold: Duration) -> bool {
        if self.idle_duration() < idle_threshold {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pending_history_dir.is_some() || !inner.focused_clients.is_empty() {
            return false;
        }
        inner.terminal.compress_incremental()
    }

    /// Feeds PTY output bytes into the authoritative `Terminal`, records in `SeqEventRing`,
    /// broadcasts `WireFrame::PtyOutput` to all subscribers, and returns side-effect events
    /// to dispatch off-lock.
    pub fn process_pty_output(&self, bytes: Vec<u8>) -> Vec<TerminalEvent> {
        self.process_pty_output_inner(None, bytes)
    }

    /// Generation-gated variant of [`Self::process_pty_output`]: drops stale PTY output from an
    /// older generation if `RestartTab` bumped `pty_gen` concurrently (even right before locking
    /// `TabInner`), ensuring old output never leaks after a restart divider.
    pub fn process_pty_output_for_gen(&self, expected_gen: u64, bytes: Vec<u8>) -> Vec<TerminalEvent> {
        self.process_pty_output_inner(Some(expected_gen), bytes)
    }

    fn process_pty_output_inner(
        &self,
        expected_gen: Option<u64>,
        bytes: Vec<u8>,
    ) -> Vec<TerminalEvent> {
        if bytes.is_empty() || self.is_closed() {
            return Vec::new();
        }
        if let Some(req_gen) = expected_gen
            && self.current_pty_gen() != req_gen
        {
            return Vec::new();
        }
        self.touch_activity();
        *self
            .last_pty_output_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());

        let is_ground;
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(req_gen) = expected_gen
                && self.current_pty_gen() != req_gen
            {
                return Vec::new();
            }
            self.ensure_history_hydrated_locked(&mut inner);
            inner.terminal.vt_write(&bytes);
            is_ground = inner.terminal.is_vt_ground();
            let is_alt_screen = inner.terminal.is_alt_screen();

            let payload = Bytes::from(bytes);
            let seq = inner.ring.push_output(payload.clone());
            if !inner.preserve_unloaded_disk_history
                && let Some(ref hw) = self.history_writer
            {
                // Non-blocking try_send inside TabInner lock guarantees strict FIFO seq order
                // between PtyOutput and Resize WAL events with zero blocking disk I/O.
                hw.record_output(&self.id, seq, payload.clone(), is_alt_screen);
            }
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
        let drained = std::mem::take(&mut *evs);
        self.pending_bell_queued.store(false, Ordering::Release);
        self.pending_osc9_queued.store(0, Ordering::Release);
        drained
    }

    /// Per-tab rate limiter for Bell desktop notifications (P2-1).
    pub fn allow_bell_notification(&self, min_interval: Duration) -> bool {
        let mut guard = self
            .last_bell_notify_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(last) = *guard
            && now.duration_since(last) < min_interval
        {
            return false;
        }
        *guard = Some(now);
        true
    }

    /// Per-tab rate limiter for OSC 9 desktop notifications (P2-1).
    pub fn allow_osc9_notification(&self, min_interval: Duration) -> bool {
        let mut guard = self
            .last_osc9_notify_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(last) = *guard
            && now.duration_since(last) < min_interval
        {
            return false;
        }
        *guard = Some(now);
        true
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
            self.ensure_history_hydrated_locked(&mut inner);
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
            if !inner.preserve_unloaded_disk_history
                && let Some(ref hw) = self.history_writer
            {
                hw.record_resize(&self.id, seq, new_size.cols, new_size.rows);
            }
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
            .1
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
            self.ensure_history_hydrated_locked(&mut inner);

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
        let mut max_sb = inner.screen_max_lines;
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
            .1
            .take()
        {
            pty.shutdown();
        }
    }
}
