use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::history_crypto::HistoryCipher;
use dorat_core::history_format::{
    CheckpointHeader, compact_shell_history, encode_pty_output_wal_frame_with_cipher,
    encode_resize_wal_frame_with_cipher, is_safe_tab_id, reencrypt_tab_history_files,
    write_checkpoint_atomic_with_cipher,
};
use dorat_core::workspace::TabId;
use tokio::sync::{mpsc, oneshot};

/// Bounded channel capacity for hot-path WAL output/resize events.
pub const WAL_CHANNEL_CAPACITY: usize = 256;
/// Coalescing flush interval for buffered PTY output batches (250 ms).
pub const WAL_COALESCE_INTERVAL: Duration = Duration::from_millis(250);
/// Coalescing byte threshold for buffered PTY output batches (32 KiB).
pub const WAL_COALESCE_MAX_BYTES: usize = 32 * 1024;
/// On-disk `screen.wal` size threshold triggering primary-screen compaction (256 KiB).
pub const COMPACT_WAL_BYTES_THRESHOLD: u64 = 256 * 1024;
/// Cumulative raw PTY bytes since last checkpoint triggering compaction (1 MiB).
pub const COMPACT_RAW_BYTES_THRESHOLD: usize = 1024 * 1024;
/// Hard cap on `screen.wal` size while alternate screen defers compaction (2 MiB).
pub const ALT_SCREEN_WAL_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum raw bytes placed in a single `PtyOutputZlib` WAL frame so compressed
/// payload stays well below `MAX_WAL_FRAME_BYTES` (4 MiB).
const MAX_SINGLE_WAL_RAW_CHUNK: usize = 1024 * 1024;

/// Configurable thresholds for `HistoryWriter` (defaults match the dorat v2 spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryThresholds {
    pub coalesce_interval: Duration,
    pub coalesce_max_bytes: usize,
    pub compact_wal_bytes: u64,
    pub compact_raw_bytes: usize,
    pub alt_screen_wal_max_bytes: u64,
}

impl Default for HistoryThresholds {
    fn default() -> Self {
        Self {
            coalesce_interval: WAL_COALESCE_INTERVAL,
            coalesce_max_bytes: WAL_COALESCE_MAX_BYTES,
            compact_wal_bytes: COMPACT_WAL_BYTES_THRESHOLD,
            compact_raw_bytes: COMPACT_RAW_BYTES_THRESHOLD,
            alt_screen_wal_max_bytes: ALT_SCREEN_WAL_MAX_BYTES,
        }
    }
}

/// Snapshot captured atomically under a tab's `TabInner` lock for checkpoint compaction.
#[derive(Debug, Clone)]
pub struct CapturedCheckpoint {
    pub last_seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub max_lines: u32,
    pub replay: Vec<u8>,
}

/// Result of attempting to capture a primary-screen checkpoint from a live tab.
#[derive(Debug)]
pub enum CaptureOutcome {
    Captured(CapturedCheckpoint),
    /// Tab is still dormant and unhydrated; its existing on-disk checkpoint/WAL must be preserved untouched.
    PreserveExisting,
    AltScreen,
    NotGround,
    MissingOrClosed,
    Error,
}

/// Callback invoked by `HistoryWriter` on compaction thresholds and graceful shutdown.
/// Parameters: `(tab_id, screen_max_lines, allow_alt_screen)`.
pub type CaptureCallback =
    Arc<dyn Fn(&str, usize, bool) -> CaptureOutcome + Send + Sync + 'static>;

/// Callback invoked by `HistoryWriter` when a debounced `state.json` save fires.
pub type StateSaveCallback = Arc<dyn Fn() + Send + Sync + 'static>;

enum HistoryDataEvent {
    Output {
        tab_id: TabId,
        seq: u64,
        data: Bytes,
        is_alt_screen: bool,
    },
    Resize {
        tab_id: TabId,
        seq: u64,
        cols: u16,
        rows: u16,
    },
}

enum SyncOrAsyncAck<T> {
    Async(oneshot::Sender<T>),
    Sync(std::sync::mpsc::SyncSender<T>),
}

impl<T> SyncOrAsyncAck<T> {
    fn send(self, value: T) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(value);
            }
            Self::Sync(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

/// Explicit persistence policy for `HistoryWriter` (separates disabled, plaintext,
/// encrypted, and fail-closed encryption-unavailable states).
#[derive(Clone, Debug)]
pub enum HistoryWriteMode {
    /// `history.enabled == false`.
    Disabled,
    /// `history.enabled == true && !history.encrypt_scrollback`.
    Plaintext,
    /// `history.enabled == true && history.encrypt_scrollback` with an initialized cipher.
    Encrypted(Arc<HistoryCipher>),
    /// `history.enabled == true && history.encrypt_scrollback`, but the master key could not
    /// be initialized. Fail-closed: disk persistence is paused (never downgrades to plaintext)
    /// while live in-memory sessions and existing on-disk encrypted files remain untouched.
    EncryptionUnavailable,
}

impl HistoryWriteMode {
    pub fn is_writing_enabled(&self) -> bool {
        matches!(self, Self::Plaintext | Self::Encrypted(_))
    }

    pub fn is_encryption_paused(&self) -> bool {
        matches!(self, Self::EncryptionUnavailable)
    }

    pub fn cipher(&self) -> Option<&Arc<HistoryCipher>> {
        match self {
            Self::Encrypted(c) => Some(c),
            _ => None,
        }
    }
}

enum HistoryCtrlCmd {
    InitTabSeq {
        tab_id: TabId,
        last_ckpt_seq: u64,
    },
    UpdateConfig {
        write_mode: HistoryWriteMode,
        screen_max_lines: usize,
        live_tab_ids: Vec<TabId>,
    },
    ScheduleStateSave,
    Flush {
        reply: SyncOrAsyncAck<()>,
    },
    CompactTab {
        tab_id: TabId,
        allow_alt_screen: bool,
        reply: SyncOrAsyncAck<bool>,
    },
    RemoveTab {
        tab_id: TabId,
        reply: Option<SyncOrAsyncAck<()>>,
    },
    SweepOrphans {
        valid_tab_ids: HashSet<String>,
        reply: Option<SyncOrAsyncAck<usize>>,
    },
    FlushAndClearAll {
        valid_tab_ids: HashSet<String>,
        reply: SyncOrAsyncAck<io::Result<()>>,
    },
    ShutdownCompact {
        tab_ids: Vec<TabId>,
        shell_max_entries: usize,
        reply: SyncOrAsyncAck<()>,
    },
    StopNow {
        reply: SyncOrAsyncAck<()>,
    },
}

#[derive(Default)]
struct TabWalState {
    wal_file: Option<File>,
    wal_bytes: u64,
    raw_bytes_since_ckpt: usize,
    pending_bytes: Vec<u8>,
    pending_last_seq: u64,
    pending_since: Option<Instant>,
    last_ckpt_seq: u64,
    in_alt_screen: bool,
    wal_capped: bool,
    needs_compaction: bool,
    needs_baseline_on_write: bool,
}

struct HistoryWriterInner {
    history_dir: PathBuf,
    data_tx: mpsc::Sender<HistoryDataEvent>,
    ctrl_tx: mpsc::UnboundedSender<HistoryCtrlCmd>,
    enabled: Arc<AtomicBool>,
    encryption_paused: Arc<AtomicBool>,
    screen_max_lines: Arc<AtomicUsize>,
    overflow_tabs: Arc<Mutex<HashSet<TabId>>>,
    abort_now: Arc<AtomicBool>,
}

/// Non-blocking handle to the asynchronous coalesced WAL & checkpoint persistence worker.
///
/// PTY reader threads and `TabSession` locks ONLY call non-blocking `try_send` methods on this
/// handle — zero blocking disk I/O ever occurs on the terminal hot path.
#[derive(Clone)]
pub struct HistoryWriter {
    inner: Arc<HistoryWriterInner>,
}

impl HistoryWriter {
    /// Spawns a new background `HistoryWriter` using the default dorat v2 thresholds.
    pub fn spawn(
        history_dir: PathBuf,
        write_mode: HistoryWriteMode,
        screen_max_lines: usize,
        capture_fn: CaptureCallback,
        state_save_fn: Option<StateSaveCallback>,
    ) -> Self {
        Self::spawn_with_thresholds(
            history_dir,
            write_mode,
            screen_max_lines,
            HistoryThresholds::default(),
            capture_fn,
            state_save_fn,
        )
    }

    /// Spawns a new background `HistoryWriter` with explicit coalescing/compaction thresholds.
    pub fn spawn_with_thresholds(
        history_dir: PathBuf,
        write_mode: HistoryWriteMode,
        screen_max_lines: usize,
        thresholds: HistoryThresholds,
        capture_fn: CaptureCallback,
        state_save_fn: Option<StateSaveCallback>,
    ) -> Self {
        let (data_tx, data_rx) = mpsc::channel(WAL_CHANNEL_CAPACITY);
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let enabled_flag = Arc::new(AtomicBool::new(write_mode.is_writing_enabled()));
        let encryption_paused_flag = Arc::new(AtomicBool::new(write_mode.is_encryption_paused()));
        let max_lines_atom = Arc::new(AtomicUsize::new(screen_max_lines));
        let overflow_tabs = Arc::new(Mutex::new(HashSet::new()));
        let abort_now = Arc::new(AtomicBool::new(false));

        let worker = HistoryWorker {
            history_dir: history_dir.clone(),
            thresholds,
            enabled: write_mode.is_writing_enabled(),
            encryption_paused: write_mode.is_encryption_paused(),
            write_cipher: write_mode.cipher().cloned(),
            screen_max_lines,
            capture_fn,
            state_save_fn,
            overflow_tabs: Arc::clone(&overflow_tabs),
            abort_now: Arc::clone(&abort_now),
            tabs: HashMap::new(),
            state_save_dirty_since: None,
        };

        // Run the async Tokio worker loop on a dedicated lightweight OS thread so:
        // 1. Disk fsync/rename never blocks main IPC/WebSocket worker threads.
        // 2. Both async (`flush_and_clear_all().await`) and synchronous (`shutdown()`)
        //    callers can synchronize cleanly without deadlocking single-threaded runtimes.
        let spawn_res = std::thread::Builder::new()
            .name("dorat-history".to_string())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    Ok(rt) => rt.block_on(worker.run(data_rx, ctrl_rx)),
                    Err(e) => {
                        tracing::error!(error = %e, "failed to create history writer tokio runtime");
                    }
                }
            });
        if let Err(e) = spawn_res {
            tracing::error!(error = %e, "failed to spawn dorat-history worker thread");
        }

        Self {
            inner: Arc::new(HistoryWriterInner {
                history_dir,
                data_tx,
                ctrl_tx,
                enabled: enabled_flag,
                encryption_paused: encryption_paused_flag,
                screen_max_lines: max_lines_atom,
                overflow_tabs,
                abort_now,
            }),
        }
    }

    pub fn history_dir(&self) -> &Path {
        &self.inner.history_dir
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    /// Returns `true` when `history.encrypt_scrollback` is configured ON but disk persistence is
    /// fail-closed paused because the encryption key could not be initialized.
    pub fn is_encryption_paused(&self) -> bool {
        self.inner.encryption_paused.load(Ordering::Acquire)
    }

    /// Initializes the known checkpoint sequence floor for a restored tab.
    pub fn init_tab_ckpt_seq(&self, tab_id: &str, last_ckpt_seq: u64) {
        if last_ckpt_seq == 0 || !is_safe_tab_id(tab_id) {
            return;
        }
        let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::InitTabSeq {
            tab_id: tab_id.to_string(),
            last_ckpt_seq,
        });
    }

    /// Updates `history.enabled`, `write_cipher`, and `history.screen_max_lines` dynamically
    /// on config hot-reload.
    ///
    /// When flipping `enabled` from `false` to `true`, `live_tab_ids` are rebaselined inside the
    /// worker (stale on-disk `screen.ckpt.zlib`/`screen.wal` removed, `last_ckpt_seq` reset to 0,
    /// and a fresh primary-screen checkpoint captured using the updated `write_cipher`) strictly
    /// before any new WAL events run. When toggling encryption `false -> true` while enabled,
    /// live tabs are compacted and dormant/alt-screen tabs are re-encrypted in place.
    pub fn update_config(
        &self,
        write_mode: HistoryWriteMode,
        screen_max_lines: usize,
        live_tab_ids: Vec<TabId>,
    ) {
        self.inner
            .screen_max_lines
            .store(screen_max_lines, Ordering::Release);
        self.inner
            .encryption_paused
            .store(write_mode.is_encryption_paused(), Ordering::Release);
        if write_mode.is_writing_enabled() {
            // Queue UpdateConfig BEFORE flipping the atomic so biased `ctrl_rx` always purges
            // stale files and rebaselines/reencrypts before any newly recorded `data_rx` event runs.
            let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::UpdateConfig {
                write_mode,
                screen_max_lines,
                live_tab_ids,
            });
            self.inner.enabled.store(true, Ordering::Release);
        } else {
            // Flip atomic OFF first so hot-path threads stop queueing immediately (fail-closed
            // for both Disabled and EncryptionUnavailable).
            self.inner.enabled.store(false, Ordering::Release);
            let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::UpdateConfig {
                write_mode,
                screen_max_lines,
                live_tab_ids: Vec::new(),
            });
        }
    }

    /// Schedules a debounced `state.json` write on the background writer thread.
    pub fn schedule_state_save(&self) {
        if self.inner.abort_now.load(Ordering::Acquire) {
            return;
        }
        let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::ScheduleStateSave);
    }

    /// Records PTY output for `tab_id` without blocking.
    ///
    /// No-op when `history.enabled == false` or `tab_id` fails `is_safe_tab_id`.
    /// On bounded channel saturation, records `tab_id` in `overflow_tabs` so the worker
    /// triggers a full primary-screen compaction once drained.
    pub fn record_output(&self, tab_id: &str, seq: u64, data: Bytes, is_alt_screen: bool) {
        if data.is_empty()
            || !self.inner.enabled.load(Ordering::Acquire)
            || self.inner.abort_now.load(Ordering::Acquire)
            || !is_safe_tab_id(tab_id)
        {
            return;
        }
        let ev = HistoryDataEvent::Output {
            tab_id: tab_id.to_string(),
            seq,
            data,
            is_alt_screen,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.inner.data_tx.try_send(ev) {
            self.inner
                .overflow_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tab_id.to_string());
        }
    }

    /// Records a terminal resize event for `tab_id` without blocking.
    pub fn record_resize(&self, tab_id: &str, seq: u64, cols: u16, rows: u16) {
        if !self.inner.enabled.load(Ordering::Acquire)
            || self.inner.abort_now.load(Ordering::Acquire)
            || !is_safe_tab_id(tab_id)
        {
            return;
        }
        let ev = HistoryDataEvent::Resize {
            tab_id: tab_id.to_string(),
            seq,
            cols,
            rows,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.inner.data_tx.try_send(ev) {
            self.inner
                .overflow_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tab_id.to_string());
        }
    }

    /// Flushes all pending coalesced WAL batches and any pending debounced `state.json` save
    /// without running shutdown compaction.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::Flush {
                reply: SyncOrAsyncAck::Async(tx),
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Forces a single-tab compaction check (flushing pending WAL first).
    pub async fn compact_tab(&self, tab_id: &str, allow_alt_screen: bool) -> bool {
        if !is_safe_tab_id(tab_id) {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::CompactTab {
                tab_id: tab_id.to_string(),
                allow_alt_screen,
                reply: SyncOrAsyncAck::Async(tx),
            })
            .is_ok()
        {
            rx.await.unwrap_or(false)
        } else {
            false
        }
    }

    /// Closes open WAL handles for `tab_id` and removes `<history_dir>/<tab_id>/` asynchronously.
    /// Rejects any `tab_id` failing `is_safe_tab_id`.
    pub async fn remove_tab_dir(&self, tab_id: &str) {
        if !is_safe_tab_id(tab_id) {
            tracing::warn!(tab_id, "refusing to remove unsafe tab history directory");
            return;
        }
        let (tx, rx) = oneshot::channel();
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::RemoveTab {
                tab_id: tab_id.to_string(),
                reply: Some(SyncOrAsyncAck::Async(tx)),
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Enqueues removal of `<history_dir>/<tab_id>/` without waiting (for non-async exit paths).
    pub fn remove_tab_dir_nowait(&self, tab_id: &str) {
        if !is_safe_tab_id(tab_id) {
            tracing::warn!(tab_id, "refusing to remove unsafe tab history directory");
            return;
        }
        let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::RemoveTab {
            tab_id: tab_id.to_string(),
            reply: None,
        });
    }

    /// Sweeps orphaned `<history_dir>/<tab-id>/` subdirectories not in `valid_tab_ids`.
    /// Preserves `state.json`, `window.json`, and any non-tab entries.
    pub async fn sweep_orphans(&self, valid_tab_ids: HashSet<String>) -> usize {
        let (tx, rx) = oneshot::channel();
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::SweepOrphans {
                valid_tab_ids,
                reply: Some(SyncOrAsyncAck::Async(tx)),
            })
            .is_ok()
        {
            rx.await.unwrap_or(0)
        } else {
            0
        }
    }

    /// Enqueues an orphan sweep without blocking (used on synchronous startup).
    pub fn sweep_orphans_nowait(&self, valid_tab_ids: HashSet<String>) {
        let _ = self.inner.ctrl_tx.send(HistoryCtrlCmd::SweepOrphans {
            valid_tab_ids,
            reply: None,
        });
    }

    /// Drains queued writes, closes ALL open WAL file handles, and deletes all per-tab
    /// subdirectories under `<history_dir>/` while preserving `state.json` and `window.json`.
    pub async fn flush_and_clear_all(&self, valid_tab_ids: HashSet<String>) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(HistoryCtrlCmd::FlushAndClearAll {
            valid_tab_ids, ..
        })) = self.inner.ctrl_tx.send(HistoryCtrlCmd::FlushAndClearAll {
            valid_tab_ids,
            reply: SyncOrAsyncAck::Async(tx),
        }) {
            return clear_all_tab_dirs_on_disk(&self.inner.history_dir, &valid_tab_ids);
        }
        rx.await.unwrap_or(Ok(()))
    }

    /// Gracefully flushes & compacts all live tabs (including alt-screen primary snapshots)
    /// and shell histories on daemon shutdown, closes all file handles, and stops the worker.
    pub async fn compact_all_on_shutdown(&self, tab_ids: Vec<TabId>, shell_max_entries: usize) {
        let (tx, rx) = oneshot::channel();
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::ShutdownCompact {
                tab_ids,
                shell_max_entries,
                reply: SyncOrAsyncAck::Async(tx),
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Synchronous counterpart to `compact_all_on_shutdown` for `ServerManager::shutdown()`.
    /// Safe to call from both synchronous code and single-threaded Tokio runtimes because the
    /// worker runs on its own OS thread.
    pub fn compact_all_on_shutdown_blocking(&self, tab_ids: Vec<TabId>, shell_max_entries: usize) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::ShutdownCompact {
                tab_ids,
                shell_max_entries,
                reply: SyncOrAsyncAck::Sync(tx),
            })
            .is_ok()
        {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        }
    }

    /// Immediately stops the worker and closes open WAL handles WITHOUT compacting or flushing.
    /// Used in crash-simulation tests to emulate sudden process termination (`SIGKILL`).
    pub fn stop_without_compacting(&self) {
        self.inner.abort_now.store(true, Ordering::Release);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if self
            .inner
            .ctrl_tx
            .send(HistoryCtrlCmd::StopNow {
                reply: SyncOrAsyncAck::Sync(tx),
            })
            .is_ok()
        {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

struct HistoryWorker {
    history_dir: PathBuf,
    thresholds: HistoryThresholds,
    enabled: bool,
    encryption_paused: bool,
    write_cipher: Option<Arc<HistoryCipher>>,
    screen_max_lines: usize,
    capture_fn: CaptureCallback,
    state_save_fn: Option<StateSaveCallback>,
    overflow_tabs: Arc<Mutex<HashSet<TabId>>>,
    abort_now: Arc<AtomicBool>,
    tabs: HashMap<TabId, TabWalState>,
    state_save_dirty_since: Option<Instant>,
}

impl HistoryWorker {
    async fn run(
        mut self,
        mut data_rx: mpsc::Receiver<HistoryDataEvent>,
        mut ctrl_rx: mpsc::UnboundedReceiver<HistoryCtrlCmd>,
    ) {
        let tick_period = self
            .thresholds
            .coalesce_interval
            .clamp(Duration::from_millis(5), Duration::from_millis(250));
        let mut tick = tokio::time::interval(tick_period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick.
        tick.tick().await;

        loop {
            if self.abort_now.load(Ordering::Acquire) {
                self.tabs.clear();
                break;
            }

            tokio::select! {
                biased;

                maybe_ctrl = ctrl_rx.recv() => {
                    match maybe_ctrl {
                        Some(cmd) => {
                            if self.handle_ctrl_cmd(cmd, &mut data_rx) {
                                break;
                            }
                        }
                        None => {
                            self.tabs.clear();
                            break;
                        }
                    }
                }

                maybe_data = data_rx.recv() => {
                    match maybe_data {
                        Some(ev) => {
                            self.handle_data_event(ev);
                            self.process_overflow_tabs();
                        }
                        None => {
                            self.tabs.clear();
                            break;
                        }
                    }
                }

                _ = tick.tick() => {
                    self.flush_due_batches();
                    self.process_overflow_tabs();
                    self.retry_pending_compactions();
                    self.flush_due_state_save();
                }
            }
        }
    }

    fn drain_data_channel(&mut self, data_rx: &mut mpsc::Receiver<HistoryDataEvent>) {
        while let Ok(ev) = data_rx.try_recv() {
            self.handle_data_event(ev);
        }
        self.process_overflow_tabs();
    }

    fn discard_data_channel(&mut self, data_rx: &mut mpsc::Receiver<HistoryDataEvent>) {
        while data_rx.try_recv().is_ok() {}
        self.overflow_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Handles a control command. Returns `true` when the worker loop should exit.
    fn handle_ctrl_cmd(
        &mut self,
        cmd: HistoryCtrlCmd,
        data_rx: &mut mpsc::Receiver<HistoryDataEvent>,
    ) -> bool {
        match cmd {
            HistoryCtrlCmd::InitTabSeq {
                tab_id,
                last_ckpt_seq,
            } => {
                let st = self.tabs.entry(tab_id).or_default();
                st.last_ckpt_seq = st.last_ckpt_seq.max(last_ckpt_seq);
                false
            }
            HistoryCtrlCmd::UpdateConfig {
                write_mode,
                screen_max_lines,
                live_tab_ids,
            } => {
                let was_enabled = self.enabled;
                let was_paused = self.encryption_paused;
                let was_encrypted = self.write_cipher.is_some();
                let enabled = write_mode.is_writing_enabled();
                let now_paused = write_mode.is_encryption_paused();
                let write_cipher = write_mode.cipher().cloned();
                // Always update `write_cipher` BEFORE rebaselining/re-encrypting so fresh
                // checkpoints written on `enabled: false -> true` are immediately encrypted.
                self.enabled = enabled;
                self.encryption_paused = now_paused;
                self.write_cipher = write_cipher;
                self.screen_max_lines = screen_max_lines;
                let now_encrypted = self.write_cipher.is_some();
                if !enabled {
                    // Discard any in-flight events queued just before disable/pause, preserve all
                    // files on disk, close open WAL handles, and drop buffered unsaved output.
                    self.discard_data_channel(data_rx);
                    for st in self.tabs.values_mut() {
                        st.wal_file = None;
                        st.pending_bytes.clear();
                        st.pending_last_seq = 0;
                        st.pending_since = None;
                        st.needs_compaction = false;
                        st.needs_baseline_on_write = false;
                    }
                } else if !was_enabled {
                    if was_paused {
                        // P1-1: Recovering from fail-closed EncryptionUnavailable pause (either
                        // back to Encrypted or switching to Plaintext) MUST NOT delete/rebaseline
                        // existing on-disk encrypted history for dormant or unhydrated tabs.
                        if now_encrypted {
                            self.reencrypt_live_tabs(live_tab_ids);
                        } else {
                            self.compact_live_tabs_preserving_existing(live_tab_ids);
                        }
                    } else {
                        self.rebaseline_live_tabs(live_tab_ids);
                    }
                } else if !was_encrypted && now_encrypted {
                    self.drain_data_channel(data_rx);
                    self.reencrypt_live_tabs(live_tab_ids);
                }
                false
            }
            HistoryCtrlCmd::ScheduleStateSave => {
                if self.state_save_dirty_since.is_none() {
                    self.state_save_dirty_since = Some(Instant::now());
                }
                false
            }
            HistoryCtrlCmd::Flush { reply } => {
                self.drain_data_channel(data_rx);
                if self.enabled {
                    let tab_ids: Vec<TabId> = self.tabs.keys().cloned().collect();
                    for tid in tab_ids {
                        self.flush_tab_pending(&tid);
                    }
                    self.retry_pending_compactions();
                }
                if self.state_save_dirty_since.take().is_some()
                    && let Some(ref save_fn) = self.state_save_fn
                {
                    save_fn();
                }
                reply.send(());
                false
            }
            HistoryCtrlCmd::CompactTab {
                tab_id,
                allow_alt_screen,
                reply,
            } => {
                self.drain_data_channel(data_rx);
                let ok = if self.enabled {
                    self.try_compact_tab(&tab_id, allow_alt_screen)
                } else {
                    false
                };
                reply.send(ok);
                false
            }
            HistoryCtrlCmd::RemoveTab { tab_id, reply } => {
                self.drain_data_channel(data_rx);
                self.tabs.remove(&tab_id);
                if is_safe_tab_id(&tab_id) {
                    let dir = self.history_dir.join(&tab_id);
                    if let Err(e) = fs::remove_dir_all(&dir)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        tracing::warn!(
                            tab_id = %tab_id,
                            dir = %dir.display(),
                            error = %e,
                            "failed to remove tab history directory"
                        );
                    }
                }
                if let Some(ack) = reply {
                    ack.send(());
                }
                false
            }
            HistoryCtrlCmd::SweepOrphans {
                valid_tab_ids,
                reply,
            } => {
                // Close handles for any tracked tabs that are no longer valid before removal.
                self.tabs.retain(|tid, _| valid_tab_ids.contains(tid));
                let removed = sweep_orphan_dirs_on_disk(&self.history_dir, &valid_tab_ids);
                if let Some(ack) = reply {
                    ack.send(removed);
                }
                false
            }
            HistoryCtrlCmd::FlushAndClearAll {
                valid_tab_ids,
                reply,
            } => {
                // Drain queued events and close ALL open WAL file handles before deleting dirs
                // (critical on Windows to avoid file-handle sharing violations).
                self.discard_data_channel(data_rx);
                self.tabs.clear();
                let res = clear_all_tab_dirs_on_disk(&self.history_dir, &valid_tab_ids);
                // Rebaseline every live tab so the first subsequent WAL event establishes a
                // fresh primary-screen checkpoint without immediately recreating deleted dirs.
                for tid in valid_tab_ids {
                    if is_safe_tab_id(&tid) {
                        let st = self.tabs.entry(tid).or_default();
                        st.last_ckpt_seq = 0;
                        st.needs_baseline_on_write = true;
                    }
                }
                reply.send(res);
                false
            }
            HistoryCtrlCmd::ShutdownCompact {
                tab_ids,
                shell_max_entries,
                reply,
            } => {
                self.drain_data_channel(data_rx);
                if self.enabled {
                    for tid in &tab_ids {
                        if !is_safe_tab_id(tid) {
                            continue;
                        }
                        self.try_compact_tab(tid, true);
                        if shell_max_entries > 0 {
                            let hist_path = self.history_dir.join(tid).join("shell_history");
                            if hist_path.exists() {
                                if let Err(e) =
                                    compact_shell_history(&hist_path, shell_max_entries)
                                {
                                    tracing::warn!(
                                        tab_id = %tid,
                                        path = %hist_path.display(),
                                        error = %e,
                                        "failed to compact shell_history on shutdown"
                                    );
                                }
                                set_private_history_permissions(&hist_path);
                            }
                        }
                    }
                }
                // Release all file handles cleanly before replying.
                self.tabs.clear();
                reply.send(());
                true
            }
            HistoryCtrlCmd::StopNow { reply } => {
                self.discard_data_channel(data_rx);
                self.tabs.clear();
                reply.send(());
                true
            }
        }
    }

    fn handle_data_event(&mut self, ev: HistoryDataEvent) {
        if !self.enabled {
            return;
        }
        match ev {
            HistoryDataEvent::Output {
                tab_id,
                seq,
                data,
                is_alt_screen,
            } => {
                if !is_safe_tab_id(&tab_id) || data.is_empty() {
                    return;
                }
                let mut should_flush = false;
                let mut should_compact = false;
                let mut returned_from_capped_alt = false;

                {
                    let st = self.tabs.entry(tab_id.clone()).or_default();
                    // Compaction boundary safety: drop any event already captured in the
                    // latest checkpoint so no WAL frame ever straddles `ckpt.last_seq`.
                    if seq <= st.last_ckpt_seq {
                        return;
                    }

                    if st.needs_baseline_on_write {
                        st.needs_baseline_on_write = false;
                        st.needs_compaction = true;
                    }

                    st.in_alt_screen = is_alt_screen;

                    if is_alt_screen {
                        if st.wal_capped
                            || st.wal_bytes >= self.thresholds.alt_screen_wal_max_bytes
                        {
                            st.wal_capped = true;
                            st.pending_bytes.clear();
                            st.pending_last_seq = 0;
                            st.pending_since = None;
                            return;
                        }
                    } else if st.wal_capped {
                        // Returned to primary screen after hitting the 2 MiB alt-screen cap:
                        // do not append a discontinuous WAL frame; trigger primary compaction.
                        st.pending_bytes.clear();
                        st.pending_last_seq = 0;
                        st.pending_since = None;
                        st.needs_compaction = true;
                        returned_from_capped_alt = true;
                    }

                    if !returned_from_capped_alt {
                        if st.pending_bytes.is_empty() {
                            st.pending_since = Some(Instant::now());
                        }
                        st.pending_bytes.extend_from_slice(&data);
                        st.pending_last_seq = seq;
                        st.raw_bytes_since_ckpt =
                            st.raw_bytes_since_ckpt.saturating_add(data.len());

                        if st.pending_bytes.len() >= self.thresholds.coalesce_max_bytes {
                            should_flush = true;
                        }
                        if !is_alt_screen
                            && (st.raw_bytes_since_ckpt >= self.thresholds.compact_raw_bytes
                                || st.wal_bytes >= self.thresholds.compact_wal_bytes
                                || st.needs_compaction)
                        {
                            should_compact = true;
                        }
                    }
                }

                if returned_from_capped_alt {
                    self.try_compact_tab(&tab_id, false);
                    return;
                }

                if should_flush {
                    self.flush_tab_pending(&tab_id);
                    if let Some(st) = self.tabs.get(&tab_id)
                        && !st.in_alt_screen
                        && (st.wal_bytes >= self.thresholds.compact_wal_bytes
                            || st.raw_bytes_since_ckpt >= self.thresholds.compact_raw_bytes
                            || st.needs_compaction)
                    {
                        should_compact = true;
                    }
                }

                if should_compact {
                    self.try_compact_tab(&tab_id, false);
                }
            }
            HistoryDataEvent::Resize {
                tab_id,
                seq,
                cols,
                rows,
            } => {
                if !is_safe_tab_id(&tab_id) {
                    return;
                }
                let should_compact = {
                    let st = self.tabs.entry(tab_id.clone()).or_default();
                    if seq <= st.last_ckpt_seq {
                        return;
                    }
                    if st.in_alt_screen && st.wal_capped {
                        return;
                    }
                    if st.needs_baseline_on_write {
                        st.needs_baseline_on_write = false;
                        st.needs_compaction = true;
                    }
                    !st.in_alt_screen && st.needs_compaction
                };

                // Flush buffered PTY output BEFORE writing the Resize frame so byte/resize
                // ordering is preserved identically on replay.
                self.flush_tab_pending(&tab_id);

                if let Some(st) = self.tabs.get(&tab_id)
                    && st.in_alt_screen
                    && st.wal_capped
                {
                    return;
                }

                match encode_resize_wal_frame_with_cipher(
                    seq,
                    cols,
                    rows,
                    self.write_cipher.as_deref(),
                ) {
                    Ok(frame_bytes) => {
                        self.append_wal_frame_bytes(&tab_id, &frame_bytes);
                    }
                    Err(e) => {
                        tracing::warn!(tab_id = %tab_id, error = %e, "failed to encode resize WAL frame");
                    }
                }

                if should_compact {
                    self.try_compact_tab(&tab_id, false);
                }
            }
        }
    }

    fn process_overflow_tabs(&mut self) {
        if !self.enabled {
            self.overflow_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            return;
        }
        let overflowed: Vec<TabId> = {
            let mut set = self
                .overflow_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            set.drain().collect()
        };
        for tid in overflowed {
            if !is_safe_tab_id(&tid) {
                continue;
            }
            self.tabs.entry(tid.clone()).or_default().needs_compaction = true;
            self.try_compact_tab(&tid, false);
        }
    }

    fn flush_due_batches(&mut self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        let due_tabs: Vec<TabId> = self
            .tabs
            .iter()
            .filter_map(|(tid, st)| {
                if !st.pending_bytes.is_empty()
                    && st
                        .pending_since
                        .is_some_and(|t| now.duration_since(t) >= self.thresholds.coalesce_interval)
                {
                    Some(tid.clone())
                } else {
                    None
                }
            })
            .collect();

        for tid in due_tabs {
            self.flush_tab_pending(&tid);
            let should_compact = self.tabs.get(&tid).is_some_and(|st| {
                !st.in_alt_screen
                    && (st.wal_bytes >= self.thresholds.compact_wal_bytes
                        || st.raw_bytes_since_ckpt >= self.thresholds.compact_raw_bytes
                        || st.needs_compaction)
            });
            if should_compact {
                self.try_compact_tab(&tid, false);
            }
        }
    }

    fn retry_pending_compactions(&mut self) {
        if !self.enabled {
            return;
        }
        let candidates: Vec<TabId> = self
            .tabs
            .iter()
            .filter_map(|(tid, st)| {
                if !st.in_alt_screen
                    && (st.needs_compaction
                        || st.wal_capped
                        || st.wal_bytes >= self.thresholds.compact_wal_bytes
                        || st.raw_bytes_since_ckpt >= self.thresholds.compact_raw_bytes)
                {
                    Some(tid.clone())
                } else {
                    None
                }
            })
            .collect();
        for tid in candidates {
            self.try_compact_tab(&tid, false);
        }
    }

    fn flush_due_state_save(&mut self) {
        let Some(since) = self.state_save_dirty_since else {
            return;
        };
        if since.elapsed() >= self.thresholds.coalesce_interval {
            self.state_save_dirty_since = None;
            if let Some(ref save_fn) = self.state_save_fn {
                save_fn();
            }
        }
    }

    fn flush_tab_pending(&mut self, tab_id: &str) {
        if !self.enabled || !is_safe_tab_id(tab_id) {
            return;
        }
        let (pending, seq) = {
            let Some(st) = self.tabs.get_mut(tab_id) else {
                return;
            };
            if st.pending_bytes.is_empty() {
                st.pending_since = None;
                return;
            }
            if st.in_alt_screen && st.wal_capped {
                st.pending_bytes.clear();
                st.pending_last_seq = 0;
                st.pending_since = None;
                return;
            }
            let bytes = std::mem::take(&mut st.pending_bytes);
            let seq = st.pending_last_seq;
            st.pending_last_seq = 0;
            st.pending_since = None;
            (bytes, seq)
        };

        for chunk in pending.chunks(MAX_SINGLE_WAL_RAW_CHUNK) {
            if let Some(st) = self.tabs.get(tab_id)
                && st.in_alt_screen
                && st.wal_bytes >= self.thresholds.alt_screen_wal_max_bytes
            {
                if let Some(st_mut) = self.tabs.get_mut(tab_id) {
                    st_mut.wal_capped = true;
                }
                break;
            }
            match encode_pty_output_wal_frame_with_cipher(
                seq,
                chunk,
                self.write_cipher.as_deref(),
            ) {
                Ok(frame_bytes) => {
                    self.append_wal_frame_bytes(tab_id, &frame_bytes);
                }
                Err(e) => {
                    tracing::warn!(tab_id = %tab_id, error = %e, "failed to encode PTY output WAL frame");
                }
            }
        }
    }

    fn append_wal_frame_bytes(&mut self, tab_id: &str, frame_bytes: &[u8]) {
        let Some(st) = self.tabs.get_mut(tab_id) else {
            return;
        };

        // Ensure WAL file handle is open and initialize `wal_bytes` from existing file length.
        if st.wal_file.is_none() {
            let tab_dir = self.history_dir.join(tab_id);
            if let Err(e) = fs::create_dir_all(&tab_dir) {
                tracing::warn!(tab_id = %tab_id, error = %e, "failed to create tab history dir");
                return;
            }
            let wal_path = tab_dir.join("screen.wal");
            match OpenOptions::new().create(true).append(true).open(&wal_path) {
                Ok(file) => {
                    set_private_history_permissions(&wal_path);
                    st.wal_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
                    st.wal_file = Some(file);
                }
                Err(e) => {
                    tracing::warn!(
                        tab_id = %tab_id,
                        path = %wal_path.display(),
                        error = %e,
                        "failed to open screen.wal for append"
                    );
                    return;
                }
            }
        }

        if st.in_alt_screen && st.wal_bytes >= self.thresholds.alt_screen_wal_max_bytes {
            st.wal_capped = true;
            return;
        }

        if let Some(ref mut file) = st.wal_file {
            if let Err(e) = file.write_all(frame_bytes).and_then(|()| file.flush()) {
                tracing::warn!(tab_id = %tab_id, error = %e, "failed to append frame to screen.wal");
                st.wal_file = None;
                return;
            }
            st.wal_bytes = st.wal_bytes.saturating_add(frame_bytes.len() as u64);
            if st.in_alt_screen && st.wal_bytes >= self.thresholds.alt_screen_wal_max_bytes {
                st.wal_capped = true;
            }
        }
    }

    /// Resets each live tab's in-memory WAL state (`last_ckpt_seq = 0`, `needs_compaction = true`)
    /// and atomically replaces on-disk `screen.ckpt.zlib` & truncates `screen.wal` ONLY after
    /// `try_compact_tab` succeeds with `CaptureOutcome::Captured`.
    ///
    /// Never removes existing files before capture succeeds, so dormant or unhydrated tabs
    /// (`CaptureOutcome::PreserveExisting`) and transient capture failures leave on-disk history intact.
    fn rebaseline_live_tabs(&mut self, live_tab_ids: Vec<TabId>) {
        let mut tab_ids: HashSet<TabId> = live_tab_ids
            .into_iter()
            .filter(|tid| is_safe_tab_id(tid))
            .collect();
        for tid in self.tabs.keys() {
            if is_safe_tab_id(tid) {
                tab_ids.insert(tid.clone());
            }
        }

        for tid in tab_ids {
            {
                let st = self.tabs.entry(tid.clone()).or_default();
                st.wal_file = None;
                st.wal_bytes = 0;
                st.raw_bytes_since_ckpt = 0;
                st.pending_bytes.clear();
                st.pending_last_seq = 0;
                st.pending_since = None;
                st.last_ckpt_seq = 0;
                st.wal_capped = false;
                st.needs_baseline_on_write = false;
                st.needs_compaction = true;
            }

            self.try_compact_tab(&tid, false);
        }
    }

    /// Compacts live tabs created or hydrated normally while leaving dormant or unhydrated tabs
    /// (`CaptureOutcome::PreserveExisting`) completely untouched on disk.
    fn compact_live_tabs_preserving_existing(&mut self, live_tab_ids: Vec<TabId>) {
        let mut tab_ids: HashSet<TabId> = live_tab_ids
            .into_iter()
            .filter(|tid| is_safe_tab_id(tid))
            .collect();
        for tid in self.tabs.keys() {
            if is_safe_tab_id(tid) {
                tab_ids.insert(tid.clone());
            }
        }
        for tid in tab_ids {
            self.try_compact_tab(&tid, false);
        }
    }

    /// Migrates all live and dormant tabs from plaintext to encrypted scrollback when
    /// `history.encrypt_scrollback` flips `false -> true` while `history.enabled == true`.
    ///
    /// Live ground-state primary tabs are compacted directly into fresh encrypted checkpoints;
    /// dormant (`PreserveExisting`), `AltScreen`, and `NotGround` tabs have their open WAL
    /// handle closed first and are atomically re-encrypted in place via
    /// [`reencrypt_tab_history_files`] (leaving `shell_history` untouched).
    fn reencrypt_live_tabs(&mut self, live_tab_ids: Vec<TabId>) {
        let Some(cipher) = self.write_cipher.clone() else {
            return;
        };
        let mut tab_ids: HashSet<TabId> = live_tab_ids
            .into_iter()
            .filter(|tid| is_safe_tab_id(tid))
            .collect();
        for tid in self.tabs.keys() {
            if is_safe_tab_id(tid) {
                tab_ids.insert(tid.clone());
            }
        }

        for tid in tab_ids {
            if self.try_compact_tab(&tid, false) {
                continue;
            }
            // Close open WAL handle BEFORE atomic rename/rewrite (prevents Windows sharing errors).
            if let Some(st) = self.tabs.get_mut(&tid) {
                st.wal_file = None;
            }
            let tab_dir = self.history_dir.join(&tid);
            if !tab_dir.exists() {
                continue;
            }
            match reencrypt_tab_history_files(&tab_dir, &cipher) {
                Ok(rewritten) => {
                    if rewritten {
                        let ckpt_path = tab_dir.join("screen.ckpt.zlib");
                        if ckpt_path.exists() {
                            set_private_history_permissions(&ckpt_path);
                        }
                        let wal_path = tab_dir.join("screen.wal");
                        if wal_path.exists() {
                            set_private_history_permissions(&wal_path);
                            if let Ok(meta) = fs::metadata(&wal_path)
                                && let Some(st) = self.tabs.get_mut(&tid)
                            {
                                st.wal_bytes = meta.len();
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        tab_id = %tid,
                        error = %e,
                        "failed to re-encrypt tab history files in place; deferring to compaction"
                    );
                    self.tabs.entry(tid).or_default().needs_compaction = true;
                }
            }
        }
    }

    /// Flushes the tab's pending coalesced WAL batch BEFORE invoking the snapshot capture
    /// callback (so no WAL frame ever straddles `ckpt.last_seq`), then atomically writes
    /// `screen.ckpt.zlib` and truncates `screen.wal`.
    fn try_compact_tab(&mut self, tab_id: &str, allow_alt_screen: bool) -> bool {
        if !self.enabled || !is_safe_tab_id(tab_id) {
            return false;
        }

        // CRITICAL boundary safety: ALWAYS flush pending coalesced WAL batch BEFORE capturing
        // `last_seq` under `TabInner` lock.
        self.flush_tab_pending(tab_id);

        match (self.capture_fn)(tab_id, self.screen_max_lines, allow_alt_screen) {
            CaptureOutcome::Captured(ckpt) => {
                let tab_dir = self.history_dir.join(tab_id);
                let ckpt_path = tab_dir.join("screen.ckpt.zlib");
                let wal_path = tab_dir.join("screen.wal");

                // Avoid creating empty directories for never-used tabs that have no history.
                if ckpt.last_seq == 0
                    && ckpt.replay.is_empty()
                    && !ckpt_path.exists()
                    && !wal_path.exists()
                {
                    if let Some(st) = self.tabs.get_mut(tab_id) {
                        st.needs_compaction = false;
                        st.needs_baseline_on_write = false;
                        st.wal_capped = false;
                    }
                    return true;
                }

                let header = CheckpointHeader {
                    cols: ckpt.cols,
                    rows: ckpt.rows,
                    max_lines: ckpt.max_lines,
                    last_seq: ckpt.last_seq,
                };
                if let Err(e) = write_checkpoint_atomic_with_cipher(
                    &ckpt_path,
                    &header,
                    &ckpt.replay,
                    self.write_cipher.as_deref(),
                ) {
                    tracing::warn!(
                        tab_id = %tab_id,
                        path = %ckpt_path.display(),
                        error = %e,
                        "failed to write screen.ckpt.zlib"
                    );
                    return false;
                }
                set_private_history_permissions(&ckpt_path);

                // Close open WAL handle BEFORE truncating so Windows never hits sharing errors.
                let st = self.tabs.entry(tab_id.to_string()).or_default();
                st.wal_file = None;
                if wal_path.exists() {
                    match OpenOptions::new().write(true).truncate(true).open(&wal_path) {
                        Ok(f) => {
                            let _ = f.sync_all();
                        }
                        Err(e) => {
                            tracing::warn!(
                                tab_id = %tab_id,
                                path = %wal_path.display(),
                                error = %e,
                                "failed to truncate screen.wal after checkpoint"
                            );
                        }
                    }
                }

                st.last_ckpt_seq = st.last_ckpt_seq.max(ckpt.last_seq);
                st.wal_bytes = 0;
                st.raw_bytes_since_ckpt = 0;
                st.wal_capped = false;
                st.needs_compaction = false;
                st.needs_baseline_on_write = false;
                true
            }
            CaptureOutcome::PreserveExisting => false,
            CaptureOutcome::AltScreen => {
                let st = self.tabs.entry(tab_id.to_string()).or_default();
                st.in_alt_screen = true;
                if st.wal_bytes >= self.thresholds.alt_screen_wal_max_bytes {
                    st.wal_capped = true;
                }
                false
            }
            CaptureOutcome::NotGround => {
                let st = self.tabs.entry(tab_id.to_string()).or_default();
                st.needs_compaction = true;
                false
            }
            CaptureOutcome::MissingOrClosed => {
                self.tabs.remove(tab_id);
                false
            }
            CaptureOutcome::Error => false,
        }
    }
}

fn sweep_orphan_dirs_on_disk(history_dir: &Path, valid_tab_ids: &HashSet<String>) -> usize {
    let Ok(entries) = fs::read_dir(history_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_safe_tab_id(&name) || valid_tab_ids.contains(&name) {
            continue;
        }
        if fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn clear_all_tab_dirs_on_disk(
    history_dir: &Path,
    valid_tab_ids: &HashSet<String>,
) -> io::Result<()> {
    let entries = match fs::read_dir(history_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut first_err: Option<io::Error> = None;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Only remove tab subdirectories (preserving `state.json`, `window.json`, and any
        // non-tab files/directories).
        if !is_safe_tab_id(&name) && !valid_tab_ids.contains(&name) {
            continue;
        }
        if let Err(e) = fs::remove_dir_all(entry.path())
            && e.kind() != io::ErrorKind::NotFound
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn set_private_history_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dorat_core::history_format::{
        WalFrameKind, decode_pty_output_wal_payload, decode_resize_wal_payload,
        is_checkpoint_bytes_encrypted, read_checkpoint_file, read_checkpoint_file_with_cipher,
        read_wal_frames_and_repair, read_wal_frames_and_repair_with_cipher,
        write_checkpoint_atomic,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let mut rnd = [0u8; 4];
            let _ = getrandom::fill(&mut rnd);
            let p = std::env::temp_dir().join(format!(
                "dorat-hist-unit-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
                std::process::id(),
                rnd[0],
                rnd[1],
                rnd[2],
                rnd[3]
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn history_writer_coalesces_and_orders_resize_frames() {
        let dir = TempDir::new("coalesce");
        let tab_id = "550e8400-e29b-41d4-a716-446655440001";
        let capture: CaptureCallback = Arc::new(|_, _, _| CaptureOutcome::MissingOrClosed);
        let hw = HistoryWriter::spawn_with_thresholds(
            dir.0.clone(),
            HistoryWriteMode::Plaintext,
            5000,
            HistoryThresholds {
                coalesce_interval: Duration::from_millis(20),
                coalesce_max_bytes: 32 * 1024,
                compact_wal_bytes: 1024 * 1024,
                compact_raw_bytes: 4 * 1024 * 1024,
                alt_screen_wal_max_bytes: 2 * 1024 * 1024,
            },
            capture,
            None,
        );

        hw.record_output(tab_id, 1, Bytes::from_static(b"hello "), false);
        hw.record_output(tab_id, 2, Bytes::from_static(b"world"), false);
        hw.record_resize(tab_id, 3, 120, 40);
        hw.record_output(tab_id, 4, Bytes::from_static(b"after-resize"), false);
        hw.flush().await;

        let wal_path = dir.0.join(tab_id).join("screen.wal");
        let (frames, repaired) = read_wal_frames_and_repair(&wal_path).unwrap();
        assert!(!repaired);
        assert_eq!(frames.len(), 3, "expected coalesced output + resize + post-resize output");
        assert_eq!(frames[0].seq, 2);
        assert_eq!(frames[0].kind, WalFrameKind::PtyOutputZlib);
        assert_eq!(
            decode_pty_output_wal_payload(&frames[0].payload).unwrap(),
            b"hello world"
        );
        assert_eq!(frames[1].seq, 3);
        assert_eq!(frames[1].kind, WalFrameKind::Resize);
        assert_eq!(decode_resize_wal_payload(&frames[1].payload).unwrap(), (120, 40));
        assert_eq!(frames[2].seq, 4);
        assert_eq!(
            decode_pty_output_wal_payload(&frames[2].payload).unwrap(),
            b"after-resize"
        );

        hw.stop_without_compacting();
    }

    #[tokio::test]
    async fn history_writer_compaction_boundary_never_straddles_last_seq() {
        let dir = TempDir::new("boundary");
        let tab_id = "550e8400-e29b-41d4-a716-446655440002";
        let capture: CaptureCallback = Arc::new(|_, max_lines, _| {
            // Simulate capture observing seq=3 already applied in Terminal.
            CaptureOutcome::Captured(CapturedCheckpoint {
                last_seq: 3,
                cols: 80,
                rows: 25,
                max_lines: max_lines as u32,
                replay: b"seq1-seq2-seq3".to_vec(),
            })
        });
        let hw = HistoryWriter::spawn_with_thresholds(
            dir.0.clone(),
            HistoryWriteMode::Plaintext,
            5000,
            HistoryThresholds {
                coalesce_interval: Duration::from_millis(50),
                coalesce_max_bytes: 32 * 1024,
                compact_wal_bytes: 256 * 1024,
                compact_raw_bytes: 16,
                alt_screen_wal_max_bytes: 2 * 1024 * 1024,
            },
            capture,
            None,
        );

        // Triggers compaction (raw >= 16), which captures up through seq=3.
        hw.record_output(tab_id, 1, Bytes::from_static(b"0123456789"), false);
        hw.record_output(tab_id, 2, Bytes::from_static(b"abcdefghij"), false);
        // Simulate seq=3 arriving on the channel after capture already included it!
        hw.record_output(tab_id, 3, Bytes::from_static(b"ALREADY_IN_CKPT"), false);
        // Subsequent seq=4 must be the ONLY output written to WAL.
        hw.record_output(tab_id, 4, Bytes::from_static(b"ONLY_AFTER"), false);
        hw.flush().await;

        let (hdr, replay) = read_checkpoint_file(&dir.0.join(tab_id).join("screen.ckpt.zlib")).unwrap();
        assert_eq!(hdr.last_seq, 3);
        assert_eq!(replay, b"seq1-seq2-seq3");

        let (frames, _) = read_wal_frames_and_repair(&dir.0.join(tab_id).join("screen.wal")).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].seq, 4);
        assert_eq!(
            decode_pty_output_wal_payload(&frames[0].payload).unwrap(),
            b"ONLY_AFTER"
        );

        hw.stop_without_compacting();
    }

    #[tokio::test]
    async fn history_writer_alt_screen_wal_cap_and_clear_preserves_state_and_window_json() {
        let dir = TempDir::new("altcap-clear");
        let tab_id = "550e8400-e29b-41d4-a716-446655440003";
        fs::write(dir.0.join("state.json"), b"{\"version\":2}").unwrap();
        fs::write(dir.0.join("window.json"), b"{\"width\":800}").unwrap();

        let capture: CaptureCallback = Arc::new(|_, _, _| CaptureOutcome::AltScreen);
        let hw = HistoryWriter::spawn_with_thresholds(
            dir.0.clone(),
            HistoryWriteMode::Plaintext,
            5000,
            HistoryThresholds {
                coalesce_interval: Duration::from_millis(10),
                coalesce_max_bytes: 64,
                compact_wal_bytes: 128,
                compact_raw_bytes: 128,
                alt_screen_wal_max_bytes: 256,
            },
            capture,
            None,
        );

        // Push incompressible-ish data while in alt-screen to exceed the 256B cap.
        for seq in 1..=20u64 {
            let chunk: Vec<u8> = (0..128u8)
                .map(|i| i.wrapping_mul(31).wrapping_add(seq as u8))
                .collect();
            hw.record_output(tab_id, seq, Bytes::from(chunk), true);
        }
        hw.flush().await;

        let wal_len = fs::metadata(dir.0.join(tab_id).join("screen.wal"))
            .unwrap()
            .len();
        assert!(
            wal_len < 1024,
            "alt-screen WAL cap must prevent unbounded growth; got {wal_len} bytes"
        );

        // Flush and clear all must close open handles, remove tab dirs, and keep state.json + window.json.
        let mut valid = HashSet::new();
        valid.insert(tab_id.to_string());
        hw.flush_and_clear_all(valid).await.unwrap();

        assert!(!dir.0.join(tab_id).exists(), "tab dir must be removed");
        assert!(dir.0.join("state.json").exists(), "state.json must be preserved");
        assert!(dir.0.join("window.json").exists(), "window.json must be preserved");

        hw.stop_without_compacting();
    }

    #[tokio::test]
    async fn history_writer_rebaselines_on_enable_and_first_write_after_clear() {
        let dir = TempDir::new("rebaseline");
        let tab_id = "550e8400-e29b-41d4-a716-446655440004";
        let tab_dir = dir.0.join(tab_id);
        fs::create_dir_all(&tab_dir).unwrap();

        // Seed a stale high-seq checkpoint + shell_history while disabled.
        let stale_hdr = CheckpointHeader {
            cols: 80,
            rows: 25,
            max_lines: 5000,
            last_seq: 999,
        };
        write_checkpoint_atomic(&tab_dir.join("screen.ckpt.zlib"), &stale_hdr, b"STALE_999")
            .unwrap();
        fs::write(tab_dir.join("shell_history"), b"echo keep-shell-history\n").unwrap();

        let seq_state = Arc::new(AtomicUsize::new(1));
        let seq_cb = Arc::clone(&seq_state);
        let capture: CaptureCallback = Arc::new(move |_, max_lines, _| {
            let cur = seq_cb.load(Ordering::Acquire) as u64;
            CaptureOutcome::Captured(CapturedCheckpoint {
                last_seq: cur,
                cols: 80,
                rows: 25,
                max_lines: max_lines as u32,
                replay: format!("FRESH_BASELINE_SEQ_{cur}").into_bytes(),
            })
        });

        let hw = HistoryWriter::spawn_with_thresholds(
            dir.0.clone(),
            HistoryWriteMode::Disabled,
            5000,
            HistoryThresholds {
                coalesce_interval: Duration::from_millis(20),
                coalesce_max_bytes: 32 * 1024,
                compact_wal_bytes: 1024 * 1024,
                compact_raw_bytes: 4 * 1024 * 1024,
                alt_screen_wal_max_bytes: 2 * 1024 * 1024,
            },
            capture,
            None,
        );

        // Flip false -> true: stale seq=999 ckpt must be replaced with fresh baseline seq=1,
        // while preserving shell_history.
        hw.update_config(HistoryWriteMode::Plaintext, 5000, vec![tab_id.to_string()]);
        hw.flush().await;

        let (hdr1, replay1) = read_checkpoint_file(&tab_dir.join("screen.ckpt.zlib")).unwrap();
        assert_eq!(hdr1.last_seq, 1);
        assert_eq!(replay1, b"FRESH_BASELINE_SEQ_1");
        assert!(tab_dir.join("shell_history").exists());

        // ClearHistoryCache deletes tab dir and does NOT recreate it while idle.
        let mut valid = HashSet::new();
        valid.insert(tab_id.to_string());
        hw.flush_and_clear_all(valid).await.unwrap();
        assert!(!tab_dir.exists(), "tab dir must stay deleted right after clear");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!tab_dir.exists(), "idle tick must not recreate cleared tab dir");

        // First new output after clear triggers a fresh baseline checkpoint.
        seq_state.store(2, Ordering::Release);
        hw.record_output(tab_id, 2, Bytes::from_static(b"AFTER_CLEAR"), false);
        hw.flush().await;

        let (hdr2, replay2) = read_checkpoint_file(&tab_dir.join("screen.ckpt.zlib")).unwrap();
        assert_eq!(hdr2.last_seq, 2);
        assert_eq!(replay2, b"FRESH_BASELINE_SEQ_2");

        hw.stop_without_compacting();
    }

    #[tokio::test]
    async fn history_writer_encrypts_wal_and_checkpoints_and_reencrypts_on_toggle() {
        let dir = TempDir::new("encrypt-toggle");
        let live_id = "550e8400-e29b-41d4-a716-446655440011";
        let dormant_id = "550e8400-e29b-41d4-a716-446655440012";
        let dormant_dir = dir.0.join(dormant_id);
        fs::create_dir_all(&dormant_dir).unwrap();

        // Seed plaintext dormant checkpoint + shell_history.
        let dormant_hdr = CheckpointHeader {
            cols: 80,
            rows: 25,
            max_lines: 5000,
            last_seq: 5,
        };
        let dormant_marker = b"DORMANT_SECRET_MARKER_7711";
        write_checkpoint_atomic(
            &dormant_dir.join("screen.ckpt.zlib"),
            &dormant_hdr,
            dormant_marker,
        )
        .unwrap();
        let shell_hist_bytes = b"echo keep-plain-shell-history\n";
        fs::write(dormant_dir.join("shell_history"), shell_hist_bytes).unwrap();

        let live_id_owned = live_id.to_string();
        let capture: CaptureCallback = Arc::new(move |tid, max_lines, _| {
            if tid == live_id_owned {
                CaptureOutcome::Captured(CapturedCheckpoint {
                    last_seq: 10,
                    cols: 80,
                    rows: 25,
                    max_lines: max_lines as u32,
                    replay: b"LIVE_SECRET_MARKER_9922".to_vec(),
                })
            } else {
                CaptureOutcome::PreserveExisting
            }
        });

        let hw = HistoryWriter::spawn_with_thresholds(
            dir.0.clone(),
            HistoryWriteMode::Plaintext,
            5000,
            HistoryThresholds {
                coalesce_interval: Duration::from_millis(20),
                coalesce_max_bytes: 32 * 1024,
                compact_wal_bytes: 1024 * 1024,
                compact_raw_bytes: 4 * 1024 * 1024,
                alt_screen_wal_max_bytes: 2 * 1024 * 1024,
            },
            capture,
            None,
        );

        hw.record_output(live_id, 1, Bytes::from_static(b"PLAIN_WAL_1"), false);
        hw.flush().await;

        let mut raw_key = [0x42u8; 32];
        let cipher = Arc::new(HistoryCipher::from_raw_key(&mut raw_key).unwrap());

        // Toggle encryption ON: live tab compacts encrypted, dormant tab re-encrypts in place,
        // and shell_history stays untouched.
        hw.update_config(
            HistoryWriteMode::Encrypted(Arc::clone(&cipher)),
            5000,
            vec![live_id.to_string(), dormant_id.to_string()],
        );
        hw.flush().await;

        let live_ckpt_bytes = fs::read(dir.0.join(live_id).join("screen.ckpt.zlib")).unwrap();
        assert!(is_checkpoint_bytes_encrypted(&live_ckpt_bytes));
        assert!(
            !live_ckpt_bytes
                .windows(b"LIVE_SECRET_MARKER_9922".len())
                .any(|w| w == b"LIVE_SECRET_MARKER_9922")
        );
        let (_, live_replay) = read_checkpoint_file_with_cipher(
            &dir.0.join(live_id).join("screen.ckpt.zlib"),
            Some(&cipher),
        )
        .unwrap();
        assert_eq!(live_replay, b"LIVE_SECRET_MARKER_9922");

        let dormant_ckpt_bytes = fs::read(dormant_dir.join("screen.ckpt.zlib")).unwrap();
        assert!(is_checkpoint_bytes_encrypted(&dormant_ckpt_bytes));
        assert!(
            !dormant_ckpt_bytes
                .windows(dormant_marker.len())
                .any(|w| w == dormant_marker)
        );
        let (_, dormant_replay) = read_checkpoint_file_with_cipher(
            &dormant_dir.join("screen.ckpt.zlib"),
            Some(&cipher),
        )
        .unwrap();
        assert_eq!(dormant_replay, dormant_marker);
        assert_eq!(
            fs::read(dormant_dir.join("shell_history")).unwrap(),
            shell_hist_bytes
        );

        // Write an encrypted WAL frame, then toggle encryption OFF and write a plaintext WAL frame.
        hw.record_output(live_id, 11, Bytes::from_static(b"ENC_WAL_FRAME_11"), false);
        hw.flush().await;
        hw.update_config(HistoryWriteMode::Plaintext, 5000, vec![live_id.to_string()]);
        hw.record_output(live_id, 12, Bytes::from_static(b"PLAIN_WAL_FRAME_12"), false);
        hw.flush().await;

        // Mixed encrypted + plaintext WAL frames decode seamlessly when cipher is supplied.
        let (frames, repaired) = read_wal_frames_and_repair_with_cipher(
            &dir.0.join(live_id).join("screen.wal"),
            Some(&cipher),
        )
        .unwrap();
        assert!(!repaired);
        assert_eq!(frames.len(), 2);
        assert_eq!(
            decode_pty_output_wal_payload(&frames[0].payload).unwrap(),
            b"ENC_WAL_FRAME_11"
        );
        assert_eq!(
            decode_pty_output_wal_payload(&frames[1].payload).unwrap(),
            b"PLAIN_WAL_FRAME_12"
        );

        hw.stop_without_compacting();
    }
}
