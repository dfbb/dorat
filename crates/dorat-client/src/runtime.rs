//! Background-threaded `ClientRuntime` bridging async `ClientTransport` + `dorat_vt`
//! processing with thread-safe, non-blocking GUI main-thread access.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::attachment::{
    AttachmentStore, MAX_ATTACHMENT_BATCH_BYTES, MAX_ATTACHMENT_BYTES, MAX_CLIPBOARD_RAW_BYTES,
    MAX_DROP_BATCH_FILES, decode_dib_to_rgba, detect_image_format, encode_rgba_to_png,
    escape_path_for_flavor, join_escaped_paths_for_flavor,
};
use dorat_core::config::{
    Config, ConfigWriteError, load_config_lenient, update_config_in_place_batch,
};
use dorat_core::fixed_url::build_livecodes_fixed_url;
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods};
use dorat_core::power::PowerTier;
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_WIRE_BATCH_FRAMES, ProtocolError, WireFrame,
};
use dorat_core::remote_store::{
    clear_remembered_remote_url, load_or_create_fixed_url_identity, load_remembered_remote_url,
    save_remembered_remote_url,
};
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::workspace::{TabId, WorkspaceId};
use dorat_vt::{KeyInput, MouseInput, VtError};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;
use tokio::sync::{Notify, mpsc, watch};

use crate::chrome::{HitTarget, PlatformChrome, ViewportGeometry};
use crate::modals::RemoteStopReason;
use crate::render_scene::{SceneFrame, UiFontMetrics};
use crate::session_view::{ClientViewError, ViewEffects, WindowSessionView};
use crate::transport::{
    ClientTransport, Endpoint, ReconnectPolicy, TransportError, TransportReceiver,
};
use crate::view_input::{FixedUrlResult, KeyDownInput, KeyOutcome, RuntimeOp, WindowCommand};
const CONFIG_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_DIRECT_THEME_FILE_WATCHES: usize = 64;
const REMOTE_RTT_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Maximum wall-clock time allowed for initial remote connection (dial + handshake + first snapshot).
pub const REMOTE_INITIAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const OUTBOUND_COALESCE_MAX_BYTES: usize = 16 * 1024;

/// Snapshot of a workspace row rendered in native OS menus (e.g., macOS Workspace menu).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMenuEntry {
    pub id: WorkspaceId,
    pub title: String,
    pub icon_index: u8,
    pub is_active: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq)]
pub enum ClientAction {
    Redraw,
    OpenNewWindow,
    CopyClipboard(String),
    Notify {
        tab_id: TabId,
        title: String,
        subtitle: Option<String>,
        body: String,
        slot_id: Option<String>,
    },
    WithdrawNotifications(Vec<String>),
    Bell,
    OpenConfigFile(PathBuf),
    CloseWindow,
    QuitGuiOnly,
    QuitAllDone,
    ConfigChanged(Config),
    OpenExternalUrl(String),
    OpenLocalPath(PathBuf),
    RequestFontList,
    RequestAllFontList,
    SetFontPreview(Option<String>),
    SetUiFontPreview(Option<String>),
    SetCursorHand(bool),
    MinimizeWindow,
    SwitchToLocalMode,
    SwitchToRemoteMode {
        url: NormalizedRemoteUrl,
        password: String,
    },
    ParkRemoteTransport,
    RebuildNativeMenus,
}

/// Custom `Debug` redacts `CopyClipboard` payloads and `SwitchToRemoteMode.password` so copied
/// remote tokens or `#token=` URLs never leak into logs or panic traces.
impl fmt::Debug for ClientAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Redraw => f.write_str("Redraw"),
            Self::OpenNewWindow => f.write_str("OpenNewWindow"),
            Self::CopyClipboard(_) => f
                .debug_tuple("CopyClipboard")
                .field(&"[REDACTED]")
                .finish(),
            Self::Notify {
                tab_id,
                title,
                subtitle,
                body,
                slot_id,
            } => f
                .debug_struct("Notify")
                .field("tab_id", tab_id)
                .field("title", title)
                .field("subtitle", subtitle)
                .field("body", body)
                .field("slot_id", slot_id)
                .finish(),
            Self::WithdrawNotifications(slots) => {
                f.debug_tuple("WithdrawNotifications").field(slots).finish()
            }
            Self::Bell => f.write_str("Bell"),
            Self::OpenConfigFile(path) => f.debug_tuple("OpenConfigFile").field(path).finish(),
            Self::CloseWindow => f.write_str("CloseWindow"),
            Self::QuitGuiOnly => f.write_str("QuitGuiOnly"),
            Self::QuitAllDone => f.write_str("QuitAllDone"),
            Self::ConfigChanged(cfg) => f.debug_tuple("ConfigChanged").field(cfg).finish(),
            Self::OpenExternalUrl(url) => f.debug_tuple("OpenExternalUrl").field(url).finish(),
            Self::OpenLocalPath(path) => f.debug_tuple("OpenLocalPath").field(path).finish(),
            Self::RequestFontList => f.write_str("RequestFontList"),
            Self::RequestAllFontList => f.write_str("RequestAllFontList"),
            Self::SetFontPreview(opt) => f.debug_tuple("SetFontPreview").field(opt).finish(),
            Self::SetUiFontPreview(opt) => f.debug_tuple("SetUiFontPreview").field(opt).finish(),
            Self::SetCursorHand(hand) => f.debug_tuple("SetCursorHand").field(hand).finish(),
            Self::MinimizeWindow => f.write_str("MinimizeWindow"),
            Self::SwitchToLocalMode => f.write_str("SwitchToLocalMode"),
            Self::SwitchToRemoteMode { url, .. } => f
                .debug_struct("SwitchToRemoteMode")
                .field("url", url)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::ParkRemoteTransport => f.write_str("ParkRemoteTransport"),
            Self::RebuildNativeMenus => f.write_str("RebuildNativeMenus"),
        }
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("protocol version mismatch: expected {expected}, server reported {actual}")]
    ProtocolVersionMismatch { expected: u32, actual: u32 },
    #[error("vt error: {0}")]
    Vt(#[from] VtError),
    #[error("config write error: {0}")]
    ConfigWrite(#[from] ConfigWriteError),
    #[error("failed to spawn client runtime thread: {0}")]
    RuntimeSpawn(String),
    #[error("client runtime is disconnected")]
    Disconnected,
}

/// Render parameters key identifying the exact viewport, DPI, cell metrics, IME preedit,
/// local configuration generation, and visible tab status animation frame signature for
/// two-phase `prepare_scene` deduplication.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RenderKey {
    pub platform: PlatformChrome,
    pub win_w_bits: u32,
    pub win_h_bits: u32,
    pub dpi_scale_bits: u32,
    pub cell_w_bits: u32,
    pub cell_h_bits: u32,
    pub ui_cell_w_q: u32,
    pub ui_cell_h_q: u32,
    pub ui_font_metrics_hash: u64,
    pub preedit: Option<String>,
    pub config_gen: u64,
    pub status_anim_sig: u64,
    pub scroll_offset_q: i32,
}

#[inline]
fn quantize_ui_metric(val: f32) -> u32 {
    if val.is_finite() && val > 0.0 {
        (val.clamp(0.0, 1000.0) * 100.0).round() as u32
    } else {
        0
    }
}

#[inline]
fn quantize_scroll_offset(val: f32) -> i32 {
    if val.is_finite() {
        (val * 4.0).round() as i32
    } else {
        0
    }
}

impl RenderKey {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        ui_cell_w: f32,
        ui_cell_h: f32,
        ui_font_metrics_hash: u64,
        preedit: Option<&str>,
        config_gen: u64,
        status_anim_sig: u64,
        scroll_offset_px: f32,
    ) -> Self {
        Self {
            platform,
            win_w_bits: win_w.to_bits(),
            win_h_bits: win_h.to_bits(),
            dpi_scale_bits: dpi_scale.to_bits(),
            cell_w_bits: cell_w.to_bits(),
            cell_h_bits: cell_h.to_bits(),
            ui_cell_w_q: quantize_ui_metric(ui_cell_w),
            ui_cell_h_q: quantize_ui_metric(ui_cell_h),
            ui_font_metrics_hash,
            preedit: preedit.filter(|s| !s.is_empty()).map(str::to_string),
            config_gen,
            status_anim_sig,
            scroll_offset_q: quantize_scroll_offset(scroll_offset_px),
        }
    }
}

/// Non-destructive prepared scene returned by `ClientRuntime::prepare_scene`.
///
/// Callers advance their local `submitted_gen = prepared.dirty_gen` and
/// `submitted_key = Some(prepared.key)` ONLY after the GPU backend successfully submits/presents.
#[derive(Debug, Clone)]
pub struct PreparedScene {
    pub dirty_gen: u64,
    pub key: RenderKey,
    pub scene: SceneFrame,
}

enum TransportCommand {
    CancelRemote,
    SwitchToLocal { endpoint: Endpoint },
    SwitchToRemote { endpoint: Endpoint },
    ParkRemote,
    RetryRemote,
}

/// Non-disconnecting background jobs for file drag-drop and clipboard image/DIB paste (P0-1).
/// Each job binds `tab_id` and `conn_gen` at UI event capture time (Audit P1-04 / P2-04) so
/// switching tabs or reconnecting while a prior job is busy can never deliver to the wrong target.
struct AttachmentJob {
    tab_id: TabId,
    conn_gen: u64,
    payload: AttachmentPayload,
}

enum AttachmentPayload {
    DroppedFiles { paths: Vec<PathBuf> },
    PastedImage {
        raw_image_bytes: Vec<u8>,
        filename_hint: String,
    },
    PastedDib { dib_bytes: Vec<u8> },
}

struct RuntimeShared {
    view: Mutex<WindowSessionView>,
    dirty_gen: AtomicU64,
    is_remote: AtomicBool,
    actions: Mutex<Vec<ClientAction>>,
    shutting_down_server: AtomicBool,
    rtt_poll_notify: Notify,
    waker: Arc<dyn Fn() + Send + Sync>,
}

impl RuntimeShared {
    fn with_view_mut<R>(&self, f: impl FnOnce(&mut WindowSessionView) -> R) -> R {
        let (res, pending) = {
            let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
            let poll_before = view.needs_remote_rtt_poll();
            let echo_before = view.local_echo_expiry_deadline().is_some();
            let res = f(&mut view);
            let pending = view.drain_pending_actions();
            self.dirty_gen.store(view.dirty_gen(), Ordering::SeqCst);
            if view.needs_remote_rtt_poll() != poll_before
                || view.local_echo_expiry_deadline().is_some() != echo_before
            {
                self.rtt_poll_notify.notify_one();
            }
            (res, pending)
        };
        if !pending.is_empty() {
            self.push_actions(pending);
        }
        res
    }

    fn push_action(&self, action: ClientAction) {
        let mut actions = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        if action == ClientAction::Redraw && actions.last() == Some(&ClientAction::Redraw) {
            return;
        }
        actions.push(action);
    }

    fn push_actions(&self, new_actions: Vec<ClientAction>) {
        if new_actions.is_empty() {
            return;
        }
        let mut actions = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        for action in new_actions {
            if action == ClientAction::Redraw && actions.last() == Some(&ClientAction::Redraw) {
                continue;
            }
            actions.push(action);
        }
    }

    fn wake(&self) {
        (self.waker)();
    }
}

pub struct ClientRuntime {
    shared: Arc<RuntimeShared>,
    config_path: PathBuf,
    state_dir: PathBuf,
    attachment_dir_override: Arc<Mutex<Option<PathBuf>>>,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    cmd_tx: mpsc::UnboundedSender<TransportCommand>,
    attachment_tx: mpsc::UnboundedSender<AttachmentJob>,
    shutdown_tx: watch::Sender<bool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl ClientRuntime {
    /// Spawns a dedicated background thread running tokio, `ClientTransport`, `vt_write`,
    /// and `SnapshotRestore` decoding, calling `waker()` whenever the GUI needs to redraw
    /// or drain `ClientAction`s.
    pub fn spawn(
        endpoint: Endpoint,
        client_kind: ClientKind,
        config_path: PathBuf,
        local_config: Config,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, ClientError> {
        let state_dir = match &endpoint {
            Endpoint::Local { state_dir } => state_dir.clone(),
            Endpoint::Remote { .. } => dorat_core::state_dir(),
        };
        Self::spawn_with_state_dir(
            endpoint,
            client_kind,
            config_path,
            state_dir,
            local_config,
            waker,
        )
    }

    /// Spawns a `ClientRuntime` with an explicit `state_dir` for encrypted remembered remote
    /// login storage (`remote_login.enc`).
    pub fn spawn_with_state_dir(
        endpoint: Endpoint,
        client_kind: ClientKind,
        config_path: PathBuf,
        state_dir: PathBuf,
        local_config: Config,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, ClientError> {
        let is_remote = !client_kind.is_local();
        let initial_remote_login_mode = client_kind == ClientKind::RemoteDesktop;
        let remote_label = if endpoint.is_remote() || is_remote {
            Some(endpoint.display_label())
        } else {
            None
        };
        let initial_theme_spec = local_config.theme.clone();
        let view = WindowSessionView::new(client_kind, local_config, true, remote_label)
            .with_config_path(&config_path)
            .with_state_dir(state_dir.clone());
        let initial_dirty_gen = view.dirty_gen();
        let shared = Arc::new(RuntimeShared {
            view: Mutex::new(view),
            dirty_gen: AtomicU64::new(initial_dirty_gen),
            is_remote: AtomicBool::new(is_remote),
            actions: Mutex::new(Vec::new()),
            shutting_down_server: AtomicBool::new(false),
            rtt_poll_notify: Notify::new(),
            waker,
        });

        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (attachment_tx, attachment_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let attachment_dir_override = Arc::new(Mutex::new(None));

        // Register filesystem watches synchronously before returning so external edits
        // immediately after `ClientRuntime::spawn` are never missed.
        let config_watcher = start_config_watcher(&config_path, &initial_theme_spec);

        let bg_shared = Arc::clone(&shared);
        let bg_outbound_tx = outbound_tx.clone();
        let bg_config_path = config_path.clone();
        let bg_state_dir = state_dir.clone();
        let bg_cmd_tx = cmd_tx.clone();
        let bg_attach_dir = Arc::clone(&attachment_dir_override);
        let handle = std::thread::Builder::new()
            .name("dorat-client-rt".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to create client tokio runtime");
                        return;
                    }
                };
                rt.block_on(async move {
                    let watcher_handle = config_watcher.map(|cw| {
                        let watcher_shared = Arc::clone(&bg_shared);
                        let watcher_shutdown = shutdown_rx.clone();
                        tokio::spawn(run_config_watcher_loop(
                            cw,
                            watcher_shared,
                            watcher_shutdown,
                        ))
                    });
                    let attachment_handle = {
                        let att_shared = Arc::clone(&bg_shared);
                        let att_outbound = bg_outbound_tx.clone();
                        let att_shutdown = shutdown_rx.clone();
                        tokio::spawn(run_attachment_worker_loop(
                            attachment_rx,
                            att_shared,
                            att_outbound,
                            bg_attach_dir,
                            att_shutdown,
                        ))
                    };
                    run_transport_loop(
                        endpoint,
                        initial_remote_login_mode,
                        bg_shared,
                        bg_config_path,
                        bg_state_dir,
                        bg_outbound_tx,
                        bg_cmd_tx,
                        outbound_rx,
                        cmd_rx,
                        shutdown_rx,
                    )
                    .await;
                    attachment_handle.abort();
                    let _ = attachment_handle.await;
                    if let Some(h) = watcher_handle {
                        h.abort();
                        let _ = h.await;
                    }
                });
            })
            .map_err(|e| ClientError::RuntimeSpawn(e.to_string()))?;

        Ok(Self {
            shared,
            config_path,
            state_dir,
            attachment_dir_override,
            outbound_tx,
            cmd_tx,
            attachment_tx,
            shutdown_tx,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Returns the current monotonic visual dirty generation (`>= 1`, lock-free `SeqCst`).
    pub fn dirty_gen(&self) -> u64 {
        self.shared.dirty_gen.load(Ordering::SeqCst)
    }

    /// Returns the window view's monotonic animation epoch.
    pub fn anim_epoch(&self) -> Instant {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.anim_epoch()
    }

    /// Returns the demand-only animation interval (ms) for currently visible tabs in the
    /// active workspace (`Some(125)`, `Some(250)`, or `None` when no visible tab animates).
    pub fn active_animation_interval_ms(&self) -> Option<u64> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.active_animation_interval_ms()
    }

    /// Returns milliseconds remaining until the next status animation frame boundary at `now`,
    /// or `None` when no visible tab in the active workspace is animating.
    pub fn next_animation_delay_ms_at(&self, now: Instant) -> Option<u64> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.next_animation_delay_ms_at(now)
    }

    pub fn next_animation_delay_ms(&self) -> Option<u64> {
        self.next_animation_delay_ms_at(Instant::now())
    }

    /// Returns milliseconds remaining until the next modal countdown tick (e.g. `ConfirmQuit`),
    /// independent of tab status animations so occluded/minimized windows still advance quit timers.
    pub fn next_modal_timer_delay_ms_at(&self, now: Instant) -> Option<u64> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.next_modal_timer_delay_ms_at(now)
    }

    pub fn next_modal_timer_delay_ms(&self) -> Option<u64> {
        self.next_modal_timer_delay_ms_at(Instant::now())
    }

    /// Builds a `RenderKey` capturing the current `config_gen` and visible status animation
    /// signature alongside viewport/font/IME inputs.
    #[allow(clippy::too_many_arguments)]
    pub fn make_render_key(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
    ) -> RenderKey {
        self.make_render_key_at(
            platform,
            win_w,
            win_h,
            dpi_scale,
            cell_w,
            cell_h,
            preedit,
            Instant::now(),
        )
    }

    /// Idempotently advances modal/long-press timers and smooth-scroll easing at `now`.
    /// Called at BOTH `make_render_key_at` and `prepare_scene_at` entry (P0-2) so fast-path
    /// `has_pending_render` checks never freeze `+` long-press or discrete-wheel smooth scroll.
    fn advance_frame_timers_at(&self, now: Instant) -> bool {
        let (actions, smooth_changed) = self.shared.with_view_mut(|view| {
            let eff = view.tick_modal_timers_at(now);
            let smooth = view.tick_smooth_scroll_at(now);
            (eff.actions, smooth)
        });
        let has_actions = !actions.is_empty();
        if has_actions {
            self.shared.push_actions(actions);
            self.shared.wake();
        }
        has_actions || smooth_changed
    }

    /// Builds a `RenderKey` at an explicit monotonic timestamp `now` so callers can share a
    /// single timestamp across `make_render_key_at` and `prepare_scene_at`.
    #[allow(clippy::too_many_arguments)]
    pub fn make_render_key_at(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
        now: Instant,
    ) -> RenderKey {
        let _ = self.advance_frame_timers_at(now);
        let (config_gen, status_anim_sig, ui_cell_w, ui_cell_h, ui_metrics_hash, scroll_offset_px) = {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            (
                view.config_gen(),
                view.status_anim_signature_at(now),
                view.ui_cell_w,
                view.ui_cell_h,
                view.ui_font_metrics.metrics_hash(),
                view.active_scroll_offset_px(),
            )
        };
        RenderKey::new(
            platform,
            win_w,
            win_h,
            dpi_scale,
            cell_w,
            cell_h,
            ui_cell_w,
            ui_cell_h,
            ui_metrics_hash,
            preedit,
            config_gen,
            status_anim_sig,
            scroll_offset_px,
        )
    }

    /// Lock-free check whether state or render parameters differ from the last presented frame.
    pub fn has_pending_render(
        &self,
        submitted_gen: u64,
        submitted_key: Option<&RenderKey>,
        key: &RenderKey,
    ) -> bool {
        self.dirty_gen() != submitted_gen || submitted_key != Some(key)
    }

    /// Returns the safety deadline if DEC Mode 2026 Synchronized Output is currently holding
    /// non-forced frames on the active tab at `now`, or `None` when not held.
    pub fn sync_hold_deadline_at(&self, now: Instant) -> Option<Instant> {
        let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.sync_hold_deadline_at(now)
    }

    /// Returns the safety deadline if DEC Mode 2026 Synchronized Output is currently holding
    /// non-forced frames on the active tab, or `None` when not held.
    pub fn sync_hold_deadline(&self) -> Option<Instant> {
        self.sync_hold_deadline_at(Instant::now())
    }

    /// Non-destructively prepares a `SceneFrame` if state (`dirty_gen`) or `RenderKey` changed
    /// since `(submitted_gen, submitted_key)`, or if `force == true`.
    ///
    /// Never clears `dirty_gen`: if the GPU backend fails or defers presentation, calling
    /// `prepare_scene` again with the unchanged `submitted_gen` returns the full up-to-date frame.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_scene(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
        submitted_gen: u64,
        submitted_key: Option<&RenderKey>,
        force: bool,
    ) -> Option<PreparedScene> {
        self.prepare_scene_at(
            platform,
            win_w,
            win_h,
            dpi_scale,
            cell_w,
            cell_h,
            preedit,
            submitted_gen,
            submitted_key,
            force,
            Instant::now(),
        )
    }

    /// Timestamp-pinned variant of [`Self::prepare_scene`] that evaluates sync-hold,
    /// `RenderKey::status_anim_sig`, and `build_scene_at` against the exact same `now` sample.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_scene_at(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
        submitted_gen: u64,
        submitted_key: Option<&RenderKey>,
        force: bool,
        now: Instant,
    ) -> Option<PreparedScene> {
        let _ = self.advance_frame_timers_at(now);
        let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        if !force && view.is_sync_output_held(now) {
            return None;
        }
        let key = RenderKey::new(
            platform,
            win_w,
            win_h,
            dpi_scale,
            cell_w,
            cell_h,
            view.ui_cell_w,
            view.ui_cell_h,
            view.ui_font_metrics.metrics_hash(),
            preedit,
            view.config_gen(),
            view.status_anim_signature_at(now),
            view.active_scroll_offset_px(),
        );
        let current_dirty_gen = view.dirty_gen();
        if !force && current_dirty_gen == submitted_gen && submitted_key == Some(&key) {
            return None;
        }
        match view.build_scene_at_scaled(
            platform, win_w, win_h, dpi_scale, cell_w, cell_h, preedit, now,
        ) {
            Ok(scene) => Some(PreparedScene {
                dirty_gen: current_dirty_gen,
                key,
                scene,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "failed to prepare scene frame");
                None
            }
        }
    }

    /// Updates the hovered UI chrome / popover target, bumping `dirty_gen` and waking GUI
    /// ONLY when the hovered target actually changes.
    pub fn set_hovered_target(&self, target: Option<HitTarget>) {
        self.run_view_mutation(|view| {
            let _ = view.set_hovered_target(target);
            ((), ViewEffects::default())
        });
    }

    /// Drains all pending `ClientAction`s queued for the native GUI shell.
    pub fn poll_actions(&self) -> Vec<ClientAction> {
        let _ = self.tick_modal_timers_at(Instant::now());
        let mut actions = self.shared.actions.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *actions)
    }

    /// Advances active modal timers (e.g. 5-second quit countdown) against `now`.
    /// Returns `true` if any action (such as auto-quit) was emitted.
    pub fn tick_modal_timers_at(&self, now: Instant) -> bool {
        self.run_view_mutation(|view| {
            let eff = view.tick_modal_timers_at(now);
            (!eff.actions.is_empty(), eff)
        })
    }

    /// Single mutation chokepoint upholding the off-lock I/O invariant:
    /// 1. Lock once, invoke the `WindowSessionView` interface, unlock.
    /// 2. Send `outbound` wire frames.
    /// 3. Run `runtime_ops` off-lock, re-locking once per reconciliation hook and merging effects.
    /// 4. Push accumulated `actions` to the Window Shell and wake it last.
    fn run_view_mutation<R>(
        &self,
        f: impl FnOnce(&mut WindowSessionView) -> (R, ViewEffects),
    ) -> R {
        let (ret, mut effects, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            let (r, eff) = f(view);
            (r, eff, view.dirty_gen() != before)
        });
        self.enqueue_outbound(std::mem::take(&mut effects.outbound));
        let mut all_actions = std::mem::take(&mut effects.actions);
        let ops_dirtied = run_runtime_ops(
            &self.shared,
            &self.config_path,
            &self.state_dir,
            &self.outbound_tx,
            &self.cmd_tx,
            std::mem::take(&mut effects.runtime_ops),
            &mut all_actions,
        );
        let had_actions = !all_actions.is_empty();
        if had_actions {
            self.shared.push_actions(all_actions);
        }
        if dirtied || ops_dirtied {
            self.shared.push_action(ClientAction::Redraw);
        }
        if dirtied || ops_dirtied || had_actions {
            self.shared.wake();
        }
        ret
    }

    /// Handles a clicked chrome, popover, modal, context-menu, or inline-rename `HitTarget`.
    pub fn handle_hit_target(&self, target: HitTarget) {
        self.run_view_mutation(|view| ((), view.handle_hit_target(target)));
    }

    /// Executes a unified [`WindowCommand`] through `WindowSessionView` and `run_view_mutation`.
    pub fn execute(&self, cmd: WindowCommand) {
        self.run_view_mutation(|view| ((), view.execute(cmd)));
    }

    /// Single-lock key dispatch combining shortcut recording, text-field capture, modal/menu
    /// routing, configured keybindings, and optional raw PTY key encoding.
    pub fn handle_key_down(&self, input: KeyDownInput) -> KeyOutcome {
        self.run_view_mutation(|view| view.handle_key_down(input))
    }

    pub fn is_capturing_text_input(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.is_capturing_text_input()
    }

    /// Returns `true` when any foreground modal, inline tab rename, or context menu is open.
    pub fn has_open_modal(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.is_capturing_input_modal()
    }

    /// Returns `true` when the Settings shortcut recorder is actively waiting for a chord.
    pub fn is_recording_shortcut(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.is_recording_shortcut()
    }

    /// Queries the active `KeybindingsConfig` for `(mods, key)`.
    pub fn match_keybinding(&self, mods: KeyMods, key: KeyCode) -> Option<KeyActionId> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.local_config.keybindings.match_binding(mods, key)
    }

    /// Routes committed text / IME result text (`insertText:`, `WM_CHAR`, `GCS_RESULTSTR`).
    /// Returns `true` when consumed by an active text field or open modal (never leaking to PTY).
    pub fn handle_text_commit(&self, text: &str) -> bool {
        self.run_view_mutation(|view| (view.handle_text_commit(text), ViewEffects::default()))
    }

    /// Routes IME composition preedit text (`setMarkedText:`, `GCS_COMPSTR`).
    /// Returns `true` when consumed by an active text field or open modal (never leaking to PTY).
    pub fn handle_text_preedit(&self, preedit: &str) -> bool {
        self.run_view_mutation(|view| (view.handle_text_preedit(preedit), ViewEffects::default()))
    }

    /// Clears active IME preedit (`unmarkText:`, `WM_IME_ENDCOMPOSITION`) without mutating text.
    /// Returns `true` when handled by an active text field or open modal.
    pub fn clear_text_preedit(&self) -> bool {
        self.run_view_mutation(|view| (view.clear_text_preedit(), ViewEffects::default()))
    }

    /// Routes pasted clipboard text (`Cmd/Ctrl+V`, `pasteClipboard:`).
    /// Returns `true` when consumed by a focused text field or open modal (guaranteeing
    /// password/modal pastes NEVER leak bytes into the background PTY).
    pub fn handle_paste_text(&self, text: &str) -> bool {
        self.run_view_mutation(|view| (view.handle_paste_text(text), ViewEffects::default()))
    }

    /// Returns the selected text from either the focused UI text field (never exposing
    /// masked passwords) or the active terminal selection when no modal is open.
    pub fn handle_copy_request(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.handle_copy_request()
    }

    /// Unified keyboard dispatcher for shortcut recording, inline tab rename, open modals,
    /// context menu navigation, popover dismissal, and all 24 configurable keybindings.
    ///
    /// Returns `true` when the key event was consumed by UI or a global shortcut (do NOT
    /// forward to terminal PTY); returns `false` when it should proceed to terminal encoding.
    pub fn handle_key_event(&self, mods: KeyMods, key: KeyCode, is_macos: bool) -> bool {
        let outcome = self.handle_key_down(KeyDownInput {
            mods,
            key,
            is_macos,
            has_marked_text: false,
            key_input: None,
        });
        !matches!(outcome, KeyOutcome::PassThrough | KeyOutcome::TextInput)
    }

    /// Routes mouse-wheel / trackpad scroll deltas (`delta_y_pt > 0` scrolls down) to open
    /// scrollable modals BEFORE terminal hit-testing. Returns `true` when consumed by a modal.
    pub fn handle_modal_scroll(&self, x_pt: f32, y_pt: f32, delta_y_pt: f32) -> bool {
        self.run_view_mutation(|view| {
            (
                view.handle_modal_scroll(x_pt, y_pt, delta_y_pt),
                ViewEffects::default(),
            )
        })
    }

    /// Resets hovered URL underline and hand cursor (e.g., on `mouseExited:` / `WM_MOUSELEAVE`).
    pub fn clear_url_hover(&self) {
        self.run_view_mutation(|view| {
            (
                (),
                ViewEffects {
                    actions: view.clear_url_hover(),
                    ..Default::default()
                },
            )
        });
    }

    /// Updates the enumerated system monospace fonts list (used by terminal `FontBrowser`).
    pub fn set_available_fonts(&self, fonts: Vec<String>) {
        self.run_view_mutation(|view| {
            view.set_available_fonts(fonts);
            ((), ViewEffects::default())
        });
    }

    /// Updates the enumerated full system font list (used by UI `FontBrowser`).
    pub fn set_available_all_fonts(&self, fonts: Vec<String>) {
        self.run_view_mutation(|view| {
            view.set_available_all_fonts(fonts);
            ((), ViewEffects::default())
        });
    }

    /// Updates the measured logical UI font cell metrics (`ui_cell_w`, `ui_cell_h` in pt)
    /// reported by the active GUI renderer's UI font atlas.
    pub fn set_ui_font_metrics(&self, ui_cell_w: f32, ui_cell_h: f32) {
        self.run_view_mutation(|view| {
            let _ = view.set_ui_font_metrics(ui_cell_w, ui_cell_h);
            ((), ViewEffects::default())
        });
    }

    /// Updates the full measured per-character logical advance table for the active UI font.
    pub fn set_ui_font_metrics_table(&self, metrics: UiFontMetrics) {
        self.run_view_mutation(|view| {
            let _ = view.set_ui_font_metrics_table(metrics);
            ((), ViewEffects::default())
        });
    }

    /// Re-evaluates stationary URL hover highlight & hand cursor when modifiers change.
    pub fn on_modifiers_changed(&self, mods: KeyMods) {
        self.run_view_mutation(|view| {
            (
                (),
                ViewEffects {
                    actions: view.on_modifiers_changed(mods),
                    ..Default::default()
                },
            )
        });
    }

    /// Enters inline double-click rename mode for `tab_id` inside its topbar tab pill.
    pub fn begin_inline_tab_rename(&self, tab_id: &str) {
        self.run_view_mutation(|view| {
            let _ = view.begin_inline_tab_rename(tab_id);
            ((), ViewEffects::default())
        });
    }

    /// Opens the self-drawn tab right-click context menu (`New`, `Rename`, `Move to` -> Workspaces).
    pub fn open_tab_context_menu(&self, tab_id: &str, x: f32, y: f32) -> bool {
        self.run_view_mutation(|view| {
            (
                view.open_tab_context_menu(tab_id, x, y),
                ViewEffects::default(),
            )
        })
    }

    pub fn send_key(&self, input: KeyInput) {
        self.run_view_mutation(|view| {
            if view.is_capturing_input_modal() {
                return ((), ViewEffects::default());
            }
            let outbound = view.encode_key(input).into_iter().collect();
            (
                (),
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        });
    }

    /// Encodes and sends a mouse event if terminal mouse reporting consumes it,
    /// while collecting & forwarding all `ViewEffects.actions` (`SetCursorHand`,
    /// `OpenExternalUrl`, `Redraw`, etc.) and waking the GUI event loop.
    pub fn send_mouse(&self, input: MouseInput, view_px: (f32, f32), cell_px: (f32, f32)) -> bool {
        self.run_view_mutation(|view| {
            let effects = view.encode_mouse_with_effects(input, view_px, cell_px);
            let sent = !self.outbound_tx.is_closed()
                && effects
                    .outbound
                    .iter()
                    .any(|f| matches!(f, WireFrame::PtyInput { .. }));
            (sent, effects)
        })
    }

    pub fn send_paste(&self, text: &str) {
        self.run_view_mutation(|view| {
            if view.is_capturing_input_modal() {
                return ((), ViewEffects::default());
            }
            let outbound = view.encode_paste(text).into_iter().collect();
            (
                (),
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        });
    }

    pub fn copy_selection(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.copy_selection()
    }

    pub fn on_scroll(&self, delta_lines: isize) {
        self.run_view_mutation(|view| {
            let _ = view.on_scroll(delta_lines);
            ((), ViewEffects::default())
        });
    }

    pub fn set_viewport_geometry(&self, geometry: ViewportGeometry) {
        self.run_view_mutation(|view| {
            view.set_viewport_geometry(geometry);
            ((), ViewEffects::default())
        });
    }

    pub fn on_focus_change(&self, focused: bool, view_px: (f32, f32), cell_px: (f32, f32)) {
        self.run_view_mutation(|view| {
            let outbound = view.on_focus_change(focused, view_px, cell_px);
            (
                (),
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        });
    }

    pub fn on_window_resize(&self, view_px: (f32, f32), cell_px: (f32, f32)) {
        self.run_view_mutation(|view| {
            let outbound = view.on_window_resize(view_px, cell_px);
            (
                (),
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        });
    }

    pub fn set_appearance(&self, dark: bool) {
        self.run_view_mutation(|view| {
            let outbound = view.set_appearance(dark);
            (
                (),
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        });
    }

    pub fn update_local_config(&self, config: Config) {
        self.run_view_mutation(|view| {
            view.update_local_config(config.clone());
            (
                (),
                ViewEffects {
                    actions: vec![ClientAction::ConfigChanged(config)],
                    ..Default::default()
                },
            )
        });
    }

    pub fn closed_tab_count(&self) -> usize {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.closed_tab_count
    }

    // --- Track 1: `+` Long-Press & SSH Popover Public API ---

    pub fn begin_new_tab_press(&self) -> bool {
        self.run_view_mutation(|view| {
            let started = view.begin_new_tab_press_at(Instant::now());
            (
                started,
                ViewEffects {
                    actions: vec![ClientAction::Redraw],
                    ..Default::default()
                },
            )
        })
    }

    pub fn update_new_tab_press_hover(&self, hit: Option<HitTarget>) -> bool {
        self.run_view_mutation(|view| {
            let changed = view.update_new_tab_press_hover(hit);
            (
                changed,
                ViewEffects {
                    actions: if changed {
                        vec![ClientAction::Redraw]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
            )
        })
    }

    pub fn end_new_tab_press(&self, release_hit: HitTarget) -> bool {
        self.run_view_mutation(|view| view.end_new_tab_press(release_hit))
    }

    pub fn cancel_new_tab_press(&self) -> bool {
        self.run_view_mutation(|view| {
            let cancelled = view.cancel_new_tab_press();
            (
                cancelled,
                ViewEffects {
                    actions: if cancelled {
                        vec![ClientAction::Redraw]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
            )
        })
    }

    pub fn has_active_new_tab_press(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.new_tab_press.is_some()
    }

    // --- Track 3: Non-Blocking Attachment Drop & Clipboard Image Paste API ---

    fn capture_attachment_target(&self) -> Option<(TabId, u64)> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.is_capturing_input_modal() {
            return None;
        }
        let tab_id = view.viewed_tab_id.clone()?;
        Some((tab_id, view.connection_gen()))
    }

    pub fn handle_dropped_files(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let Some((tab_id, conn_gen)) = self.capture_attachment_target() else {
            return;
        };
        let _ = self.attachment_tx.send(AttachmentJob {
            tab_id,
            conn_gen,
            payload: AttachmentPayload::DroppedFiles { paths },
        });
    }

    pub fn handle_pasted_image(&self, raw_image_bytes: Vec<u8>, filename_hint: &str) {
        if raw_image_bytes.is_empty() {
            return;
        }
        let Some((tab_id, conn_gen)) = self.capture_attachment_target() else {
            return;
        };
        let _ = self.attachment_tx.send(AttachmentJob {
            tab_id,
            conn_gen,
            payload: AttachmentPayload::PastedImage {
                raw_image_bytes,
                filename_hint: filename_hint.to_string(),
            },
        });
    }

    pub fn handle_pasted_dib(&self, dib_bytes: Vec<u8>) {
        if dib_bytes.is_empty() {
            return;
        }
        let Some((tab_id, conn_gen)) = self.capture_attachment_target() else {
            return;
        };
        let _ = self.attachment_tx.send(AttachmentJob {
            tab_id,
            conn_gen,
            payload: AttachmentPayload::PastedDib { dib_bytes },
        });
    }

    /// Overrides the local attachment save directory (intended for isolated integration tests
    /// so tests never touch host `/tmp/dorat-paste`).
    pub fn set_attachment_dir_override(&self, dir: Option<PathBuf>) {
        let mut guard = self
            .attachment_dir_override
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = dir;
    }

    // --- Track 6: Power Tier & Smooth Scroll Public API ---

    pub fn set_power_tier(&self, tier: PowerTier) {
        self.run_view_mutation(|view| {
            let _ = view.set_power_tier(tier);
            ((), ViewEffects::default())
        });
    }

    pub fn power_tier(&self) -> PowerTier {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.power_tier()
    }

    pub fn is_active_mouse_or_alt_screen(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.is_active_mouse_or_alt_screen()
    }

    pub fn tab_has_exit_banner(&self, tab_id: &str) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.tab_has_exit_banner(tab_id)
    }

    pub fn active_tab_has_exit_banner(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.active_tab_has_exit_banner()
    }

    pub fn workspace_target_tab_has_exit_banner(&self, ws_id: &str) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.workspace_target_tab_has_exit_banner(ws_id)
    }

    pub fn on_scroll_px(&self, delta_px: f32, cell_h_px: f32) -> bool {
        self.run_view_mutation(|view| {
            let changed = view.on_scroll_px(delta_px, cell_h_px);
            (
                changed,
                ViewEffects {
                    actions: if changed {
                        vec![ClientAction::Redraw]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
            )
        })
    }

    pub fn on_scroll_wheel_smooth(&self, delta_px: f32, cell_h_px: f32) -> bool {
        self.run_view_mutation(|view| {
            let changed = view.on_scroll_wheel_smooth(delta_px, cell_h_px, Instant::now());
            (
                changed,
                ViewEffects {
                    actions: if changed {
                        vec![ClientAction::Redraw]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
            )
        })
    }

    pub fn select_tab_index(&self, index: usize) {
        self.execute(WindowCommand::SelectTabIndex(index));
    }

    pub fn active_workspace_id(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.viewed_workspace_id.clone()
    }

    pub fn active_workspace_icon_index(&self) -> Option<u8> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.active_workspace_icon_index()
    }

    /// Snapshot of all current workspaces (title, icon index, active flag) for native menus.
    pub fn workspace_menu_entries(&self) -> Vec<WorkspaceMenuEntry> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        let lang = view.resolved_language();
        let active_id = view.viewed_workspace_id.as_deref();
        view.workspaces
            .iter()
            .map(|ws| {
                let title = ws
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| t(lang, StrKey::CommonUnnamed))
                    .to_string();
                WorkspaceMenuEntry {
                    id: ws.id.clone(),
                    title,
                    icon_index: dorat_core::icons::resolve_workspace_icon(&ws.icon).index,
                    is_active: active_id == Some(ws.id.as_str()),
                }
            })
            .collect()
    }

    pub fn rename_tab(&self, tab_id: impl AsRef<str>, custom_title: Option<String>) {
        let normalized = custom_title.and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        });
        if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
            tab_id: tab_id.as_ref().to_string(),
            custom_title: normalized,
        }) {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn reorder_tab(&self, workspace_id: WorkspaceId, tab_id: TabId, new_index: usize) {
        if let Ok(f) = WireFrame::client_control(&ClientControl::ReorderTab {
            workspace_id,
            tab_id,
            new_index,
        }) {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn move_tab_to_workspace(&self, tab_id: TabId, target_workspace_id: WorkspaceId) {
        if let Ok(f) = WireFrame::client_control(&ClientControl::MoveTabToWorkspace {
            tab_id,
            target_workspace_id,
        }) {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn rename_workspace(&self, workspace_id: impl AsRef<str>, name: Option<String>) {
        let normalized = name.and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        });
        if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
            workspace_id: workspace_id.as_ref().to_string(),
            name: Some(normalized),
            color: None,
            icon: None,
        }) {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn create_workspace(&self, name: Option<String>) {
        if name.is_none() {
            self.execute(WindowCommand::CreateWorkspace);
            return;
        }
        let mut outbound = Vec::new();
        {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let (cols, rows, cw, ch) = view.compute_grid_for_banner(false);
            let used_icons: Vec<&str> = view.workspaces.iter().map(|w| w.icon.as_str()).collect();
            let icon = dorat_core::icons::pick_random_workspace_icon_id(&used_icons).to_string();
            if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
                name,
                color: "#89b4fa".to_string(),
                icon,
                cwd: None,
                cols: Some(cols),
                rows: Some(rows),
                cell_w_px: Some(cw),
                cell_h_px: Some(ch),
                custom_title: None,
                initial_command: None,
            }) {
                outbound.push(f);
            }
        }
        self.enqueue_outbound(outbound);
    }

    /// Requests a graceful shutdown of the local background `dorat server`.
    /// No-op for remote clients.
    pub fn request_shutdown_server(&self) {
        if self.is_remote() {
            return;
        }
        self.shared
            .shutting_down_server
            .store(true, Ordering::SeqCst);
        if let Ok(f) = WireFrame::client_control(&ClientControl::ShutdownServer) {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn current_config(&self) -> Config {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.local_config.clone()
    }

    pub fn is_remote(&self) -> bool {
        self.shared.is_remote.load(Ordering::SeqCst)
    }

    /// Returns the currently resolved UI display language (`LanguagePreference` -> `Language`).
    pub fn resolved_language(&self) -> Language {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.resolved_language()
    }

    /// Switches an existing window runtime to the local IPC server endpoint.
    pub fn switch_to_local(&self, ipc_endpoint: Endpoint) {
        self.shared.is_remote.store(false, Ordering::SeqCst);
        self.shared.with_view_mut(|view| {
            view.reset_for_local_fallback();
        });
        let _ = self.cmd_tx.send(TransportCommand::SwitchToLocal {
            endpoint: ipc_endpoint,
        });
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    /// Switches an existing window runtime to a remote host WebSocket endpoint.
    pub fn switch_to_remote(&self, url: NormalizedRemoteUrl, password: String) {
        let host_display = url.display_host();
        self.shared.is_remote.store(true, Ordering::SeqCst);
        self.shared.with_view_mut(|view| {
            view.reset_for_remote_switch(host_display);
        });
        let _ = self.cmd_tx.send(TransportCommand::SwitchToRemote {
            endpoint: Endpoint::Remote { url, password },
        });
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    /// Parks the background transport loop so it stops reconnecting until the user chooses
    /// `[Switch to Local]` or `[Login to Remote]`.
    pub fn park_remote(&self) {
        let _ = self.cmd_tx.send(TransportCommand::ParkRemote);
    }

    /// Surfaces a connection/startup error directly in the foreground `RemoteConnectFailed`
    /// modal (e.g., when booting the local server fails after clicking `[Switch to Local]`).
    pub fn set_remote_connect_error(&self, summary: String, detail: String, retryable: bool) {
        self.run_view_mutation(|view| {
            view.set_explicit_connect_failed(summary, detail, retryable);
            ((), ViewEffects::default())
        });
    }

    pub fn is_connected(&self) -> bool {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.connected
    }

    /// Stops the background transport thread cleanly.
    pub fn close(&self) {
        let _ = self.shutdown_tx.send(true);
        let mut handle = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = handle.take() {
            let _ = h.join();
        }
    }

    fn enqueue_outbound(&self, frames: Vec<WireFrame>) {
        for f in frames {
            let _ = self.outbound_tx.send(f);
        }
    }
}

impl Drop for ClientRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

fn run_runtime_ops(
    shared: &Arc<RuntimeShared>,
    config_path: &Path,
    state_dir: &Path,
    outbound_tx: &mpsc::UnboundedSender<WireFrame>,
    cmd_tx: &mpsc::UnboundedSender<TransportCommand>,
    ops: Vec<RuntimeOp>,
    all_actions: &mut Vec<ClientAction>,
) -> bool {
    let mut dirtied = false;
    for op in ops {
        match op {
            RuntimeOp::CommitConfig(commit) => {
                let res = if commit.local_patches().is_empty() {
                    Ok(())
                } else {
                    update_config_in_place_batch(
                        config_path,
                        commit.base_config(),
                        commit.local_patches(),
                    )
                };
                let (eff, d) = shared.with_view_mut(|view| {
                    let before = view.dirty_gen();
                    let eff = view.complete_config_commit(commit, res);
                    (eff, view.dirty_gen() != before)
                });
                dirtied |= d;
                for frame in eff.outbound {
                    let _ = outbound_tx.send(frame);
                }
                all_actions.extend(eff.actions);
            }
            RuntimeOp::CopyFixedUrl { state_dir: dir } => {
                let res = match load_or_create_fixed_url_identity(&dir) {
                    Ok(identity) => FixedUrlResult::Ok(build_livecodes_fixed_url(&identity)),
                    Err(e) => FixedUrlResult::Err(e.to_string()),
                };
                let (eff, d) = shared.with_view_mut(|view| {
                    let before = view.dirty_gen();
                    let eff = view.apply_fixed_url_result(res);
                    (eff, view.dirty_gen() != before)
                });
                dirtied |= d;
                for frame in eff.outbound {
                    let _ = outbound_tx.send(frame);
                }
                all_actions.extend(eff.actions);
            }
            RuntimeOp::LoadRememberedRemoteUrl => {
                let saved = load_remembered_remote_url(state_dir).ok().flatten();
                let (eff, d) = shared.with_view_mut(|view| {
                    let before = view.dirty_gen();
                    let eff = view.apply_remembered_remote_url(saved);
                    (eff, view.dirty_gen() != before)
                });
                dirtied |= d;
                for frame in eff.outbound {
                    let _ = outbound_tx.send(frame);
                }
                all_actions.extend(eff.actions);
            }
            RuntimeOp::SaveRememberedRemoteUrl { mut raw_url } => {
                if let Err(err) = save_remembered_remote_url(state_dir, &raw_url) {
                    tracing::warn!(error = %err, "failed to save remembered remote login");
                }
                // Best-effort zeroize after off-lock persistence.
                unsafe {
                    for b in raw_url.as_bytes_mut() {
                        std::ptr::write_volatile(b, 0);
                    }
                }
                std::sync::atomic::compiler_fence(Ordering::SeqCst);
            }
            RuntimeOp::ClearRememberedRemoteUrl => {
                if let Err(err) = clear_remembered_remote_url(state_dir) {
                    tracing::warn!(error = %err, "failed to clear remembered remote login");
                }
            }
            RuntimeOp::CancelRemote => {
                let _ = cmd_tx.send(TransportCommand::CancelRemote);
            }
            RuntimeOp::RetryRemote => {
                let _ = cmd_tx.send(TransportCommand::RetryRemote);
            }
            RuntimeOp::ShutdownServer => {
                if !shared.is_remote.load(Ordering::SeqCst) {
                    shared.shutting_down_server.store(true, Ordering::SeqCst);
                    if let Ok(f) = WireFrame::client_control(&ClientControl::ShutdownServer) {
                        let _ = outbound_tx.send(f);
                    }
                }
            }
        }
    }
    dirtied
}

/// Coalesces consecutive queued `WireFrame::PtyInput` frames for the same `tab_id` up to
/// 16 KiB per frame while preserving strict FIFO ordering relative to control frames and
/// respecting `MAX_WIRE_BATCH_FRAMES`.
pub fn coalesce_outbound_frames(
    first: WireFrame,
    rx: &mut mpsc::UnboundedReceiver<WireFrame>,
) -> Vec<WireFrame> {
    let mut frames = Vec::with_capacity(8);
    let mut pending_input: Option<(TabId, Vec<u8>)> = None;

    let push_frame = |frame: WireFrame,
                      frames: &mut Vec<WireFrame>,
                      pending_input: &mut Option<(TabId, Vec<u8>)>| {
        match frame {
            WireFrame::PtyInput { tab_id, data } => {
                if let Some((cur_id, cur_buf)) = pending_input.as_mut()
                    && *cur_id == tab_id
                    && cur_buf.len().saturating_add(data.len()) <= OUTBOUND_COALESCE_MAX_BYTES
                {
                    cur_buf.extend_from_slice(&data);
                    return;
                }
                if let Some((prev_id, prev_buf)) = pending_input.take() {
                    frames.push(WireFrame::PtyInput {
                        tab_id: prev_id,
                        data: Bytes::from(prev_buf),
                    });
                }
                if data.len() >= OUTBOUND_COALESCE_MAX_BYTES {
                    frames.push(WireFrame::PtyInput { tab_id, data });
                } else {
                    *pending_input = Some((tab_id, data.to_vec()));
                }
            }
            other => {
                if let Some((prev_id, prev_buf)) = pending_input.take() {
                    frames.push(WireFrame::PtyInput {
                        tab_id: prev_id,
                        data: Bytes::from(prev_buf),
                    });
                }
                frames.push(other);
            }
        }
    };

    push_frame(first, &mut frames, &mut pending_input);
    while frames.len() + usize::from(pending_input.is_some()) < MAX_WIRE_BATCH_FRAMES {
        match rx.try_recv() {
            Ok(next) => push_frame(next, &mut frames, &mut pending_input),
            Err(_) => break,
        }
    }
    if let Some((prev_id, prev_buf)) = pending_input.take() {
        frames.push(WireFrame::PtyInput {
            tab_id: prev_id,
            data: Bytes::from(prev_buf),
        });
    }
    frames
}

/// Partitions coalesced outbound frames so every [`WireFrame::AttachmentUpload`] is isolated as
/// a standalone single-frame slice `(true, &[frame])` sent with `allow_compression = false` and
/// zero batching, while surrounding frames stay grouped as `(false, slice)`.
pub fn partition_outbound_for_send(frames: &[WireFrame]) -> Vec<(bool, &[WireFrame])> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < frames.len() {
        if matches!(frames[i], WireFrame::AttachmentUpload { .. }) {
            if start < i {
                out.push((false, &frames[start..i]));
            }
            out.push((true, &frames[i..=i]));
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < frames.len() {
        out.push((false, &frames[start..]));
    }
    out
}

fn format_attachment_size_limit(limit_bytes: usize) -> String {
    if limit_bytes >= 1024 * 1024 && limit_bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", limit_bytes / (1024 * 1024))
    } else if limit_bytes >= 1024 {
        format!("{} KiB", limit_bytes / 1024)
    } else {
        format!("{limit_bytes} B")
    }
}

async fn run_attachment_worker_loop(
    mut attachment_rx: mpsc::UnboundedReceiver<AttachmentJob>,
    shared: Arc<RuntimeShared>,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    attachment_dir_override: Arc<Mutex<Option<PathBuf>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let job = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            maybe = attachment_rx.recv() => match maybe {
                Some(j) => j,
                None => return,
            },
        };

        let AttachmentJob {
            tab_id,
            conn_gen,
            payload,
        } = job;

        let (still_valid, is_remote, max_attachment_bytes, lang, shell_flavor) = {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let ok = view.connection_gen() == conn_gen
                && view.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                && !view.is_capturing_input_modal();
            (
                ok,
                view.is_remote,
                view.max_attachment_bytes,
                view.resolved_language(),
                view.shell_flavor_for_tab(&tab_id),
            )
        };
        if !still_valid {
            continue;
        }

        let dir_override = attachment_dir_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let show_err = |shared: &Arc<RuntimeShared>, msg: String| {
            let actions = shared.with_view_mut(|view| {
                if view.connection_gen() != conn_gen
                    || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                {
                    return Vec::new();
                }
                let mut eff = ViewEffects::default();
                view.show_attachment_error(msg, &mut eff);
                eff.actions
            });
            if !actions.is_empty() {
                shared.push_actions(actions);
                shared.push_action(ClientAction::Redraw);
                shared.wake();
            }
        };

        if !is_remote {
            // LOCAL MODE: drop escapes local paths directly; image/DIB paste saves to AttachmentStore.
            match payload {
                AttachmentPayload::DroppedFiles { paths } => {
                    let strs: Vec<String> = paths
                        .into_iter()
                        .take(MAX_DROP_BATCH_FILES)
                        .map(|p| p.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if strs.is_empty() {
                        continue;
                    }
                    let joined = match join_escaped_paths_for_flavor(&strs, shell_flavor) {
                        Ok(s) => s,
                        Err(_) => {
                            show_err(
                                &shared,
                                t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                            );
                            continue;
                        }
                    };
                    let frame = shared.with_view_mut(|view| {
                        if view.connection_gen() != conn_gen {
                            return None;
                        }
                        view.encode_paste_for_tab(&tab_id, &joined)
                    });
                    if let Some(f) = frame {
                        let _ = outbound_tx.send(f);
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                AttachmentPayload::PastedImage {
                    raw_image_bytes,
                    filename_hint: _,
                } => {
                    if raw_image_bytes.len() > MAX_ATTACHMENT_BYTES {
                        let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                        show_err(
                            &shared,
                            tf(lang, StrKey::AttachmentTooLarge, &[("limit", limit.as_str())]),
                        );
                        continue;
                    }
                    if detect_image_format(&raw_image_bytes).is_none() {
                        show_err(
                            &shared,
                            t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                        );
                        continue;
                    }
                    let save_res = tokio::task::spawn_blocking(move || {
                        let store = match dir_override {
                            Some(dir) => AttachmentStore::new(dir),
                            None => AttachmentStore::with_default_dir(),
                        }
                        .map_err(|e| e.to_string())?;
                        store
                            .save_validated_image(&raw_image_bytes)
                            .map_err(|e| e.to_string())
                    })
                    .await;
                    match save_res {
                        Ok(Ok(saved)) => {
                            let escaped = match escape_path_for_flavor(
                                &saved.path.to_string_lossy(),
                                shell_flavor,
                            ) {
                                Ok(s) => s,
                                Err(_) => {
                                    show_err(
                                        &shared,
                                        t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                                    );
                                    continue;
                                }
                            };
                            let frame = shared.with_view_mut(|view| {
                                if view.connection_gen() != conn_gen {
                                    return None;
                                }
                                view.encode_paste_for_tab(&tab_id, &escaped)
                            });
                            if let Some(f) = frame {
                                let _ = outbound_tx.send(f);
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            }
                        }
                        Ok(Err(reason)) => {
                            show_err(
                                &shared,
                                tf(
                                    lang,
                                    StrKey::AttachmentLocalSaveFailed,
                                    &[("reason", reason.as_str())],
                                ),
                            );
                        }
                        Err(e) => {
                            let reason = e.to_string();
                            show_err(
                                &shared,
                                tf(
                                    lang,
                                    StrKey::AttachmentLocalSaveFailed,
                                    &[("reason", reason.as_str())],
                                ),
                            );
                        }
                    }
                }
                AttachmentPayload::PastedDib { dib_bytes } => {
                    if dib_bytes.len() > MAX_CLIPBOARD_RAW_BYTES {
                        let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                        show_err(
                            &shared,
                            tf(lang, StrKey::AttachmentTooLarge, &[("limit", limit.as_str())]),
                        );
                        continue;
                    }
                    let save_res = tokio::task::spawn_blocking(move || -> Result<PathBuf, (bool, String)> {
                        let (w, h, rgba) = decode_dib_to_rgba(&dib_bytes)
                            .map_err(|e| (true, e.to_string()))?;
                        let png = encode_rgba_to_png(w, h, &rgba)
                            .map_err(|e| (true, e.to_string()))?;
                        if png.len() > MAX_ATTACHMENT_BYTES {
                            return Err((false, "too_large".to_string()));
                        }
                        let store = match dir_override {
                            Some(dir) => AttachmentStore::new(dir),
                            None => AttachmentStore::with_default_dir(),
                        }
                        .map_err(|e| (false, e.to_string()))?;
                        store
                            .save_validated_image(&png)
                            .map(|s| s.path)
                            .map_err(|e| (false, e.to_string()))
                    })
                    .await;
                    match save_res {
                        Ok(Ok(path)) => {
                            let escaped = match escape_path_for_flavor(
                                &path.to_string_lossy(),
                                shell_flavor,
                            ) {
                                Ok(s) => s,
                                Err(_) => {
                                    show_err(
                                        &shared,
                                        t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                                    );
                                    continue;
                                }
                            };
                            let frame = shared.with_view_mut(|view| {
                                if view.connection_gen() != conn_gen {
                                    return None;
                                }
                                view.encode_paste_for_tab(&tab_id, &escaped)
                            });
                            if let Some(f) = frame {
                                let _ = outbound_tx.send(f);
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            }
                        }
                        Ok(Err((is_decode, reason))) => {
                            if is_decode {
                                show_err(
                                    &shared,
                                    t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                                );
                            } else if reason == "too_large" {
                                let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                                show_err(
                                    &shared,
                                    tf(
                                        lang,
                                        StrKey::AttachmentTooLarge,
                                        &[("limit", limit.as_str())],
                                    ),
                                );
                            } else {
                                show_err(
                                    &shared,
                                    tf(
                                        lang,
                                        StrKey::AttachmentLocalSaveFailed,
                                        &[("reason", reason.as_str())],
                                    ),
                                );
                            }
                        }
                        Err(_) => {
                            show_err(
                                &shared,
                                t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                            );
                        }
                    }
                }
            }
            continue;
        }

        // REMOTE MODE: strictly verify server capability and upload images via 0x07.
        // NEVER fall back to inserting local file paths into remote PTY!
        let Some(limit) = max_attachment_bytes.filter(|&n| n > 0) else {
            show_err(
                &shared,
                t(lang, StrKey::AttachmentServerUnsupported).to_string(),
            );
            continue;
        };
        let effective_limit = limit.min(MAX_ATTACHMENT_BYTES);

        match payload {
            AttachmentPayload::DroppedFiles { paths } => {
                let capped: Vec<PathBuf> = paths.into_iter().take(MAX_DROP_BATCH_FILES).collect();
                let read_res = tokio::task::spawn_blocking(move || {
                    let mut valid: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut batch_bytes: usize = 0;
                    let mut first_err: Option<(&'static str, String)> = None;
                    for path in capped {
                        let meta = match std::fs::metadata(&path) {
                            Ok(m) => m,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(("io", e.to_string()));
                                }
                                continue;
                            }
                        };
                        if !meta.is_file() {
                            if first_err.is_none() {
                                first_err = Some(("unsupported", String::new()));
                            }
                            continue;
                        }
                        if meta.len() > effective_limit as u64 {
                            if first_err.is_none() {
                                first_err = Some(("too_large", String::new()));
                            }
                            continue;
                        }
                        let bytes = match std::fs::read(&path) {
                            Ok(b) => b,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(("io", e.to_string()));
                                }
                                continue;
                            }
                        };
                        if bytes.len() > effective_limit {
                            if first_err.is_none() {
                                first_err = Some(("too_large", String::new()));
                            }
                            continue;
                        }
                        let Some(fmt) = detect_image_format(&bytes) else {
                            if first_err.is_none() {
                                first_err = Some(("unsupported", String::new()));
                            }
                            continue;
                        };
                        // Audit P2-02: cap cumulative batch size within server paste dir budget
                        // so earlier uploaded files in the same batch are never pruned before paste.
                        if batch_bytes.saturating_add(bytes.len()) > MAX_ATTACHMENT_BATCH_BYTES {
                            if first_err.is_none() {
                                first_err = Some(("batch_too_large", String::new()));
                            }
                            continue;
                        }
                        let hint = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("image.{}", fmt.extension()));
                        batch_bytes = batch_bytes.saturating_add(bytes.len());
                        valid.push((hint, bytes));
                    }
                    (valid, first_err)
                })
                .await;

                let Ok((valid, first_err)) = read_res else {
                    continue;
                };
                let formatted_err = first_err.map(|(kind, detail)| match kind {
                    "too_large" => {
                        let lim = format_attachment_size_limit(effective_limit);
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())])
                    }
                    "batch_too_large" => {
                        let lim = format_attachment_size_limit(MAX_ATTACHMENT_BATCH_BYTES);
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())])
                    }
                    "unsupported" => t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                    _ => tf(
                        lang,
                        StrKey::AttachmentUploadFailed,
                        &[("reason", detail.as_str())],
                    ),
                });
                if valid.is_empty() {
                    if let Some(msg) = formatted_err {
                        show_err(&shared, msg);
                    }
                    continue;
                }
                // Audit P2-03 + P2-04: verify connection generation & target tab after blocking
                // file reads, and attach `formatted_err` to the batch so successful paths paste
                // FIRST before any notice modal opens.
                let maybe_req_ids = shared.with_view_mut(|view| {
                    if view.connection_gen() != conn_gen
                        || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                        || view.is_capturing_input_modal()
                    {
                        return None;
                    }
                    let (_batch_id, req_ids) = view.register_attachment_batch_with_error(
                        tab_id.clone(),
                        valid.len(),
                        formatted_err,
                    );
                    Some(req_ids)
                });
                if let Some(req_ids) = maybe_req_ids {
                    for (req_id, (hint, bytes)) in req_ids.into_iter().zip(valid) {
                        let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                            request_id: req_id,
                            tab_id: tab_id.clone(),
                            filename_hint: hint,
                            data: Bytes::from(bytes),
                        });
                    }
                }
            }
            AttachmentPayload::PastedImage {
                raw_image_bytes,
                filename_hint,
            } => {
                if raw_image_bytes.len() > effective_limit {
                    let lim = format_attachment_size_limit(effective_limit);
                    show_err(
                        &shared,
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                    );
                    continue;
                }
                let Some(fmt) = detect_image_format(&raw_image_bytes) else {
                    show_err(
                        &shared,
                        t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                    );
                    continue;
                };
                let hint = if filename_hint.trim().is_empty() {
                    format!("clipboard.{}", fmt.extension())
                } else {
                    filename_hint
                };
                let maybe_req_id = shared.with_view_mut(|view| {
                    if view.connection_gen() != conn_gen
                        || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                        || view.is_capturing_input_modal()
                    {
                        return None;
                    }
                    let (_batch_id, req_ids) = view.register_attachment_batch(tab_id.clone(), 1);
                    req_ids.into_iter().next()
                });
                if let Some(req_id) = maybe_req_id {
                    let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                        request_id: req_id,
                        tab_id,
                        filename_hint: hint,
                        data: Bytes::from(raw_image_bytes),
                    });
                }
            }
            AttachmentPayload::PastedDib { dib_bytes } => {
                if dib_bytes.len() > MAX_CLIPBOARD_RAW_BYTES {
                    let lim = format_attachment_size_limit(effective_limit);
                    show_err(
                        &shared,
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                    );
                    continue;
                }
                let enc_res = tokio::task::spawn_blocking(move || {
                    let (w, h, rgba) = decode_dib_to_rgba(&dib_bytes)?;
                    encode_rgba_to_png(w, h, &rgba)
                })
                .await;
                match enc_res {
                    Ok(Ok(png)) => {
                        if png.len() > effective_limit {
                            let lim = format_attachment_size_limit(effective_limit);
                            show_err(
                                &shared,
                                tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                            );
                            continue;
                        }
                        let maybe_req_id = shared.with_view_mut(|view| {
                            if view.connection_gen() != conn_gen
                                || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                                || view.is_capturing_input_modal()
                            {
                                return None;
                            }
                            let (_batch_id, req_ids) =
                                view.register_attachment_batch(tab_id.clone(), 1);
                            req_ids.into_iter().next()
                        });
                        if let Some(req_id) = maybe_req_id {
                            let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                                request_id: req_id,
                                tab_id,
                                filename_hint: "clipboard.png".to_string(),
                                data: Bytes::from(png),
                            });
                        }
                    }
                    _ => {
                        show_err(
                            &shared,
                            t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                        );
                    }
                }
            }
        }
    }
}

async fn recv_next_batch(
    mut rx: TransportReceiver,
) -> (TransportReceiver, Result<Vec<WireFrame>, TransportError>) {
    let res = rx.recv_batch().await;
    (rx, res)
}

fn classify_remote_connect_error(err: &TransportError, lang: Language) -> (String, String, bool) {
    match err {
        TransportError::HttpStatus { status, detail } => match *status {
            401 => (
                t(lang, StrKey::RemoteErrAuth401).to_string(),
                detail.clone(),
                false,
            ),
            403 => (
                t(lang, StrKey::RemoteErrForbidden403).to_string(),
                detail.clone(),
                false,
            ),
            404 => (
                t(lang, StrKey::RemoteErrNotFound404).to_string(),
                detail.clone(),
                false,
            ),
            429 => (
                t(lang, StrKey::RemoteErrRateLimited429).to_string(),
                detail.clone(),
                false,
            ),
            code => {
                let code_str = code.to_string();
                (
                    tf(
                        lang,
                        StrKey::RemoteErrHttpStatus,
                        &[("status", code_str.as_str())],
                    ),
                    detail.clone(),
                    code >= 500,
                )
            }
        },
        other => {
            let detail = other.to_string();
            (
                tf(
                    lang,
                    StrKey::RemoteErrConnectionFailed,
                    &[("detail", detail.as_str())],
                ),
                String::new(),
                true,
            )
        }
    }
}

fn fail_remote_timeout(shared: &Arc<RuntimeShared>) {
    let secs_str = REMOTE_INITIAL_CONNECT_TIMEOUT.as_secs().to_string();
    shared.with_view_mut(|view| {
        let lang = view.resolved_language();
        let summary = tf(
            lang,
            StrKey::RemoteErrTimeout,
            &[("secs", secs_str.as_str())],
        );
        view.set_remote_connect_failed(summary, String::new(), true);
    });
    shared.push_action(ClientAction::Redraw);
    shared.wake();
}

fn apply_transport_cmd(
    cmd: TransportCommand,
    endpoint: &mut Endpoint,
    parked: &mut bool,
    remote_login_mode: &mut bool,
    initial_deadline: &mut Option<tokio::time::Instant>,
    attempt: &mut u32,
) {
    match cmd {
        TransportCommand::CancelRemote | TransportCommand::ParkRemote => {
            *parked = true;
            *initial_deadline = None;
        }
        TransportCommand::SwitchToLocal { endpoint: new_ep } => {
            *endpoint = new_ep;
            *parked = false;
            *remote_login_mode = false;
            *initial_deadline = None;
            *attempt = 0;
        }
        TransportCommand::SwitchToRemote { endpoint: new_ep } => {
            *endpoint = new_ep;
            *parked = false;
            *remote_login_mode = true;
            *initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
            *attempt = 0;
        }
        TransportCommand::RetryRemote => {
            *parked = false;
            *remote_login_mode = true;
            *initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
            *attempt = 0;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_transport_loop(
    mut endpoint: Endpoint,
    initial_remote_login_mode: bool,
    shared: Arc<RuntimeShared>,
    config_path: PathBuf,
    state_dir: PathBuf,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    cmd_tx: mpsc::UnboundedSender<TransportCommand>,
    mut outbound_rx: mpsc::UnboundedReceiver<WireFrame>,
    mut cmd_rx: mpsc::UnboundedReceiver<TransportCommand>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut parked = false;
    let mut remote_login_mode = initial_remote_login_mode;
    let mut initial_deadline: Option<tokio::time::Instant> = if remote_login_mode {
        Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT)
    } else {
        None
    };
    let mut attempt: u32 = 0;
    let mut ping_nonce: u64 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            apply_transport_cmd(
                cmd,
                &mut endpoint,
                &mut parked,
                &mut remote_login_mode,
                &mut initial_deadline,
                &mut attempt,
            );
        }

        if parked {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                        }
                        None => break,
                    }
                }
            }
            continue;
        }

        let policy = if endpoint.is_remote() {
            ReconnectPolicy::default()
        } else {
            ReconnectPolicy {
                initial_delay: Duration::from_millis(25),
                max_delay: Duration::from_secs(2),
                max_attempts: None,
            }
        };

        let initial_phase = remote_login_mode && {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            !view.initial_remote_login_completed()
        };
        if initial_phase && initial_deadline.is_none() {
            initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
        }

        enum DialOutcome {
            Connected(ClientTransport),
            Failed(TransportError),
            TimedOut,
            Cmd(Option<TransportCommand>),
            Shutdown,
            ShutdownSpurious,
        }

        let stage_shared = Arc::clone(&shared);
        let dial_outcome = {
            let dial_fut = ClientTransport::connect_with_stage(&endpoint, move |stage| {
                if initial_phase {
                    let dirtied = stage_shared.with_view_mut(|view| {
                        let before = view.dirty_gen();
                        view.set_remote_connect_stage(stage);
                        view.dirty_gen() != before
                    });
                    if dirtied {
                        stage_shared.push_action(ClientAction::Redraw);
                        stage_shared.wake();
                    }
                }
            });
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        DialOutcome::Shutdown
                    } else {
                        DialOutcome::ShutdownSpurious
                    }
                }
                cmd = cmd_rx.recv() => DialOutcome::Cmd(cmd),
                _ = async {
                    match initial_deadline.filter(|_| initial_phase) {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => DialOutcome::TimedOut,
                res = dial_fut => match res {
                    Ok(t) => DialOutcome::Connected(t),
                    Err(e) => DialOutcome::Failed(e),
                },
            }
        };

        let transport = match dial_outcome {
            DialOutcome::Shutdown => break,
            DialOutcome::ShutdownSpurious => continue,
            DialOutcome::Cmd(Some(cmd)) => {
                apply_transport_cmd(
                    cmd,
                    &mut endpoint,
                    &mut parked,
                    &mut remote_login_mode,
                    &mut initial_deadline,
                    &mut attempt,
                );
                continue;
            }
            DialOutcome::Cmd(None) => break,
            DialOutcome::TimedOut => {
                fail_remote_timeout(&shared);
                parked = true;
                initial_deadline = None;
                continue;
            }
            DialOutcome::Connected(t) => t,
            DialOutcome::Failed(e) => {
                tracing::debug!(endpoint = ?endpoint, error = %e, attempt, "client transport connect failed");
                if shared.shutting_down_server.load(Ordering::SeqCst) {
                    shared.push_action(ClientAction::QuitAllDone);
                    shared.wake();
                    break;
                }

                if remote_login_mode && initial_phase {
                    let lang = {
                        let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                        view.resolved_language()
                    };
                    let (summary, detail, retryable) = classify_remote_connect_error(&e, lang);
                    if !retryable {
                        shared.with_view_mut(|view| {
                            view.set_remote_connect_failed(summary, detail, false);
                        });
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                        parked = true;
                        initial_deadline = None;
                        continue;
                    }
                    if initial_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                        fail_remote_timeout(&shared);
                        parked = true;
                        initial_deadline = None;
                        continue;
                    }
                } else if remote_login_mode
                    && matches!(e, TransportError::HttpStatus { status: 401 | 403, .. })
                {
                    // Mid-session reconnect rejected because host password was revoked/changed.
                    let eff = shared.with_view_mut(|view| {
                        let mut eff = ViewEffects::default();
                        view.handle_remote_stopped(RemoteStopReason::CredentialsRevoked, &mut eff);
                        eff
                    });
                    if !eff.actions.is_empty() {
                        shared.push_actions(eff.actions);
                    }
                    shared.wake();
                    parked = true;
                    initial_deadline = None;
                    continue;
                }

                let delay = policy.delay_for_attempt(attempt);
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(cmd) => {
                                apply_transport_cmd(
                                    cmd,
                                    &mut endpoint,
                                    &mut parked,
                                    &mut remote_login_mode,
                                    &mut initial_deadline,
                                    &mut attempt,
                                );
                            }
                            None => break,
                        }
                    }
                    _ = async {
                        match initial_deadline.filter(|_| initial_phase) {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        fail_remote_timeout(&shared);
                        parked = true;
                        initial_deadline = None;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };

        let (mut tx, rx) = transport.split();

        // Drain any stale queued outbound frames from the previous dead connection before Hello.
        while outbound_rx.try_recv().is_ok() {}

        // Send Hello immediately on every connection / reconnect.
        let hello = {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.hello_frame()
        };
        if let Err(e) = tx.send(&hello).await {
            tracing::warn!(error = %e, attempt, "failed to send Hello frame");
            let delay = policy.delay_for_attempt(attempt);
            attempt = attempt.saturating_add(1);
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                        }
                        None => break,
                    }
                }
                _ = async {
                    match initial_deadline.filter(|_| initial_phase) {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => {
                    fail_remote_timeout(&shared);
                    parked = true;
                    initial_deadline = None;
                }
                _ = tokio::time::sleep(delay) => {}
            }
            continue;
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let _ = heartbeat.tick().await; // consume immediate first tick

        // Pin a single `recv_next_batch` future across `tokio::select!` iterations because
        // `TransportReceiver::recv_batch()` calls `read_ipc_frame` (`read_exact`), which is NOT
        // cancel-safe: other arms waking must never drop an in-progress frame read.
        let mut recv_fut = Box::pin(recv_next_batch(rx));
        let mut rtt_poll_deadline: Option<tokio::time::Instant> = None;
        let mut skip_disconnect_backoff = false;

        loop {
            let (sync_deadline, echo_deadline, needs_rtt_poll, still_initial_sync, allow_compression) = {
                let mut view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                (
                    view.sync_hold_deadline_at(Instant::now()),
                    view.local_echo_expiry_deadline(),
                    view.needs_remote_rtt_poll(),
                    !view.initial_remote_login_completed(),
                    view.is_remote,
                )
            };
            if needs_rtt_poll {
                if rtt_poll_deadline.is_none() {
                    rtt_poll_deadline =
                        Some(tokio::time::Instant::now() + REMOTE_RTT_POLL_INTERVAL);
                }
            } else {
                rtt_poll_deadline = None;
            }
            let sync_timeout = if remote_login_mode && still_initial_sync {
                initial_deadline
            } else {
                initial_deadline = None;
                None
            };

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        let _ = tx.close().await;
                        return;
                    }
                }
                cmd = cmd_rx.recv() => {
                    let _ = tx.close().await;
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                            skip_disconnect_backoff = true;
                            break;
                        }
                        None => return,
                    }
                }
                _ = shared.rtt_poll_notify.notified() => {
                    // Re-evaluate deadlines at the top of the next iteration without dropping `recv_fut`.
                }
                _ = async {
                    match sync_timeout {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => {
                    fail_remote_timeout(&shared);
                    parked = true;
                    initial_deadline = None;
                    skip_disconnect_backoff = true;
                    let _ = tx.close().await;
                    break;
                }
                _ = async {
                    match rtt_poll_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let still_needed = {
                        let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                        view.needs_remote_rtt_poll()
                    };
                    if still_needed {
                        rtt_poll_deadline =
                            Some(tokio::time::Instant::now() + REMOTE_RTT_POLL_INTERVAL);
                        if let Ok(q) = WireFrame::client_control(&ClientControl::QueryServerStatus)
                            && tx.send(&q).await.is_err()
                        {
                            break;
                        }
                    } else {
                        rtt_poll_deadline = None;
                    }
                }
                _ = async {
                    match sync_deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    let expired = shared.with_view_mut(|view| {
                        view.expire_sync_hold_if_due(Instant::now())
                    });
                    if expired {
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                _ = async {
                    match echo_deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    let expired = shared.with_view_mut(|view| {
                        view.expire_local_echo_if_due(Instant::now())
                    });
                    if expired {
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                (rx, inbound) = &mut recv_fut => {
                    match inbound {
                        Ok(frames) if !frames.is_empty() => {
                            recv_fut = Box::pin(recv_next_batch(rx));
                            attempt = 0;
                            let (
                                combined_outbound,
                                mut combined_actions,
                                combined_ops,
                                dirtied,
                                proto_mismatch,
                            ) = shared.with_view_mut(|view| {
                                let before = view.dirty_gen();
                                let mut out = Vec::new();
                                let mut acts = Vec::new();
                                let mut ops = Vec::new();
                                let mut mismatch = None;
                                for frame in frames {
                                    match view.handle_server_frame(frame) {
                                        Ok(effects) => {
                                            out.extend(effects.outbound);
                                            acts.extend(effects.actions);
                                            ops.extend(effects.runtime_ops);
                                        }
                                        Err(ClientViewError::ProtocolVersionMismatch {
                                            expected,
                                            actual,
                                        }) => {
                                            mismatch = Some((expected, actual));
                                            break;
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                error = %e,
                                                "failed to handle server frame"
                                            );
                                        }
                                    }
                                }
                                shared.is_remote.store(view.is_remote, Ordering::SeqCst);
                                (out, acts, ops, view.dirty_gen() != before, mismatch)
                            });

                            if let Some((expected, actual)) = proto_mismatch {
                                tracing::error!(
                                    expected,
                                    actual,
                                    "server protocol version mismatch; disconnecting"
                                );
                                let exp_s = expected.to_string();
                                let act_s = actual.to_string();
                                shared.with_view_mut(|view| {
                                    let lang = view.resolved_language();
                                    view.status_message = Some(tf(
                                        lang,
                                        StrKey::RuntimeProtocolMismatchShort,
                                        &[("client", exp_s.as_str()), ("server", act_s.as_str())],
                                    ));
                                    view.on_disconnected();
                                    if remote_login_mode {
                                        let summary = tf(
                                            lang,
                                            StrKey::RemoteErrProtocolMismatch,
                                            &[
                                                ("client", exp_s.as_str()),
                                                ("server", act_s.as_str()),
                                            ],
                                        );
                                        view.set_remote_connect_failed(
                                            summary,
                                            String::new(),
                                            false,
                                        );
                                    }
                                });
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                                parked = true;
                                initial_deadline = None;
                                skip_disconnect_backoff = true;
                                let _ = tx.close().await;
                                break;
                            }

                            let park_requested = combined_actions
                                .iter()
                                .any(|a| matches!(a, ClientAction::ParkRemoteTransport));
                            for out in combined_outbound {
                                let _ = outbound_tx.send(out);
                            }
                            let ops_dirtied = run_runtime_ops(
                                &shared,
                                &config_path,
                                &state_dir,
                                &outbound_tx,
                                &cmd_tx,
                                combined_ops,
                                &mut combined_actions,
                            );
                            let had_actions = !combined_actions.is_empty();
                            if had_actions {
                                shared.push_actions(combined_actions);
                            }
                            if dirtied || ops_dirtied || had_actions {
                                shared.wake();
                            }
                            if park_requested {
                                parked = true;
                                initial_deadline = None;
                                skip_disconnect_backoff = true;
                                let _ = tx.close().await;
                                break;
                            }
                        }
                        Ok(_) => {
                            // Clean EOF / WS Close(None)
                            break;
                        }
                        Err(TransportError::RemoteClosed { code: Some(1008), reason })
                            if remote_login_mode =>
                        {
                            if still_initial_sync {
                                shared.with_view_mut(|view| {
                                    let lang = view.resolved_language();
                                    view.set_remote_connect_failed(
                                        t(lang, StrKey::RemoteErrAuth401).to_string(),
                                        reason,
                                        false,
                                    );
                                });
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            } else {
                                let eff = shared.with_view_mut(|view| {
                                    let mut eff = ViewEffects::default();
                                    view.handle_remote_stopped(
                                        RemoteStopReason::CredentialsRevoked,
                                        &mut eff,
                                    );
                                    eff
                                });
                                if !eff.actions.is_empty() {
                                    shared.push_actions(eff.actions);
                                }
                                shared.wake();
                            }
                            parked = true;
                            initial_deadline = None;
                            skip_disconnect_backoff = true;
                            let _ = tx.close().await;
                            break;
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "transport recv error");
                            break;
                        }
                    }
                }
                outbound = outbound_rx.recv() => {
                    match outbound {
                        Some(first) => {
                            let batch = coalesce_outbound_frames(first, &mut outbound_rx);
                            let mut send_err = None;
                            for (is_attachment, slice) in partition_outbound_for_send(&batch) {
                                let res = if is_attachment {
                                    // Track 3 / P0-1: AttachmentUpload is NEVER batched and NEVER compressed.
                                    tx.send(&slice[0]).await
                                } else {
                                    tx.send_batch(slice, allow_compression).await
                                };
                                if let Err(e) = res {
                                    send_err = Some(e);
                                    break;
                                }
                            }
                            if let Some(e) = send_err {
                                tracing::debug!(error = %e, "transport send error");
                                break;
                            }
                        }
                        None => {
                            let _ = tx.close().await;
                            return;
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    ping_nonce = ping_nonce.wrapping_add(1);
                    if let Ok(ping) = WireFrame::client_control(&ClientControl::Ping { nonce: ping_nonce })
                        && tx.send(&ping).await.is_err()
                    {
                        break;
                    }
                }
            }
        }

        if !parked && !skip_disconnect_backoff {
            shared.with_view_mut(|view| view.on_disconnected());
        }

        if shared.shutting_down_server.load(Ordering::SeqCst) {
            shared.push_action(ClientAction::QuitAllDone);
            shared.wake();
            break;
        }

        if parked || skip_disconnect_backoff {
            continue;
        }

        shared.push_action(ClientAction::Redraw);
        shared.wake();

        let delay = policy.delay_for_attempt(attempt);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        apply_transport_cmd(
                            cmd,
                            &mut endpoint,
                            &mut parked,
                            &mut remote_login_mode,
                            &mut initial_deadline,
                            &mut attempt,
                        );
                    }
                    None => break,
                }
            }
            _ = async {
                match initial_deadline.filter(|_| initial_phase) {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending().await,
                }
            } => {
                fail_remote_timeout(&shared);
                parked = true;
                initial_deadline = None;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

struct ConfigWatcherState {
    config_path: PathBuf,
    config_themes_dir: PathBuf,
    extra_theme_dirs: Vec<PathBuf>,
    abs_theme_paths: Arc<Mutex<Vec<PathBuf>>>,
    watcher: RecommendedWatcher,
    watched_dirs: HashSet<PathBuf>,
    watched_files: HashSet<PathBuf>,
    rx: mpsc::UnboundedReceiver<()>,
}

fn start_config_watcher(config_path: &Path, initial_theme_spec: &str) -> Option<ConfigWatcherState> {
    let watch_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if let Err(e) = std::fs::create_dir_all(&watch_dir) {
        tracing::debug!(
            error = %e,
            dir = %watch_dir.display(),
            "could not ensure client config dir for watcher"
        );
        return None;
    }

    let config_themes_dir = watch_dir.join("themes");
    let extra_theme_dirs = collect_theme_watch_dirs(&config_themes_dir);
    let target_file_name = config_path.file_name().map(|n| n.to_os_string());
    let watch_dir_match = watch_dir.clone();
    let watch_dir_canon = std::fs::canonicalize(&watch_dir).ok();

    let mut theme_dir_matches = Vec::new();
    for dir in &extra_theme_dirs {
        theme_dir_matches.push(dir.clone());
        if let Ok(canon) = std::fs::canonicalize(dir)
            && !theme_dir_matches.contains(&canon)
        {
            theme_dir_matches.push(canon);
        }
    }
    if let Some(ref canon_parent) = watch_dir_canon {
        let canon_themes = canon_parent.join("themes");
        if !theme_dir_matches.contains(&canon_themes) {
            theme_dir_matches.push(canon_themes);
        }
    }

    let initial_abs = extract_absolute_theme_paths(initial_theme_spec);
    let abs_theme_paths = Arc::new(Mutex::new(initial_abs.clone()));
    let abs_for_cb = Arc::clone(&abs_theme_paths);
    let (tx, rx) = mpsc::unbounded_channel::<()>();

    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<Event>| {
        let Ok(event) = res else {
            return;
        };
        let relevant = event.paths.is_empty()
            || event.paths.iter().any(|p| {
                p == &watch_dir_match
                    || watch_dir_canon.as_ref().is_some_and(|c| p == c)
                    || target_file_name
                        .as_ref()
                        .is_some_and(|fname| p.file_name().is_some_and(|n| n == fname))
                    || theme_dir_matches
                        .iter()
                        .any(|d| p == d || p.starts_with(d))
                    || abs_for_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|ap| {
                            p == ap
                                || p.file_name().is_some_and(|n| ap.file_name() == Some(n))
                                || ap.parent().is_some_and(|par| p == par)
                        })
            });
        if relevant {
            let _ = tx.send(());
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, "failed to create client config/theme file watcher");
            return None;
        }
    };

    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        tracing::warn!(
            error = %e,
            dir = %watch_dir.display(),
            "failed to watch client config directory"
        );
        return None;
    }

    let mut watched_dirs = HashSet::new();
    watched_dirs.insert(watch_dir);
    let mut watched_files = HashSet::new();
    sync_watcher_targets(
        &mut watcher,
        config_path,
        &config_themes_dir,
        &extra_theme_dirs,
        &initial_abs,
        &mut watched_dirs,
        &mut watched_files,
    );

    Some(ConfigWatcherState {
        config_path: config_path.to_path_buf(),
        config_themes_dir,
        extra_theme_dirs,
        abs_theme_paths,
        watcher,
        watched_dirs,
        watched_files,
        rx,
    })
}

async fn run_config_watcher_loop(
    mut cw: ConfigWatcherState,
    shared: Arc<RuntimeShared>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe = cw.rx.recv() => {
                if maybe.is_none() {
                    break;
                }
                // 200ms trailing debounce to coalesce editor write+rename bursts.
                loop {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(CONFIG_RELOAD_DEBOUNCE) => break,
                        more = cw.rx.recv() => {
                            if more.is_none() {
                                return;
                            }
                        }
                    }
                }

                let active_theme_spec = reload_client_config_and_themes(&cw.config_path, &shared);
                let abs_paths = active_theme_spec
                    .as_deref()
                    .map(extract_absolute_theme_paths)
                    .unwrap_or_else(|| {
                        cw.abs_theme_paths
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                    });
                *cw.abs_theme_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = abs_paths.clone();
                sync_watcher_targets(
                    &mut cw.watcher,
                    &cw.config_path,
                    &cw.config_themes_dir,
                    &cw.extra_theme_dirs,
                    &abs_paths,
                    &mut cw.watched_dirs,
                    &mut cw.watched_files,
                );
            }
        }
    }
}

fn reload_client_config_and_themes(
    config_path: &Path,
    shared: &Arc<RuntimeShared>,
) -> Option<String> {
    let (new_cfg, warnings) = load_config_lenient(config_path);
    let has_fatal_parse_error = warnings
        .iter()
        .any(|w| w.key == "<syntax>" || w.key == "<file>");
    for w in &warnings {
        if w.key == "<syntax>" {
            tracing::warn!("client config.toml has TOML syntax error");
        } else {
            tracing::warn!(key = %w.key, message = %w.message, "client config reload warning");
        }
    }
    if has_fatal_parse_error {
        tracing::warn!("skipping client hot-reload while config.toml has syntax/read errors");
        return None;
    }

    let theme_spec = new_cfg.theme.clone();
    let (changed, rebuild_menus) = shared.with_view_mut(|view| {
        let old_lang = view.local_config.language;
        let old_kb = view.local_config.keybindings.clone();
        let did_change = view.reload_local_config(new_cfg.clone());
        if did_change {
            let save_fail_prefix = t(view.resolved_language(), StrKey::RuntimeConfigSaveFailed)
                .split('{')
                .next()
                .unwrap_or("Config save failed:");
            if view.status_message.as_deref().is_some_and(|m| {
                m.starts_with(save_fail_prefix) || m.starts_with("Config save failed:")
            }) {
                view.status_message = None;
            }
        }
        let need_menus = did_change && (new_cfg.language != old_lang || new_cfg.keybindings != old_kb);
        (did_change, need_menus)
    });

    if changed {
        shared.push_action(ClientAction::ConfigChanged(new_cfg));
        if rebuild_menus {
            shared.push_action(ClientAction::RebuildNativeMenus);
        }
        shared.push_action(ClientAction::Redraw);
        shared.wake();
    }

    Some(theme_spec)
}

fn collect_theme_watch_dirs(config_themes_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };

    push_unique(config_themes_dir.to_path_buf());
    push_unique(dorat_core::config_dir().join("themes"));

    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed).join("ghostty").join("themes"));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            push_unique(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("ghostty")
                    .join("themes"),
            );
            #[cfg(target_os = "macos")]
            {
                push_unique(
                    PathBuf::from(trimmed)
                        .join("Library")
                        .join("Application Support")
                        .join("com.mitchellh.ghostty")
                        .join("themes"),
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            push_unique(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("ghostty")
                    .join("themes"),
            );
        }
    }

    dirs
}

fn extract_absolute_theme_paths(spec: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        let candidate = if trimmed
            .as_bytes()
            .get(..6)
            .is_some_and(|h| h.eq_ignore_ascii_case(b"light:"))
        {
            trimmed[6..].trim()
        } else if trimmed
            .as_bytes()
            .get(..5)
            .is_some_and(|h| h.eq_ignore_ascii_case(b"dark:"))
        {
            trimmed[5..].trim()
        } else {
            trimmed
        };
        if !candidate.is_empty() {
            let p = PathBuf::from(candidate);
            if p.is_absolute() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn sync_watcher_targets(
    watcher: &mut RecommendedWatcher,
    config_path: &Path,
    config_themes_dir: &Path,
    extra_theme_dirs: &[PathBuf],
    abs_theme_paths: &[PathBuf],
    watched_dirs: &mut HashSet<PathBuf>,
    watched_files: &mut HashSet<PathBuf>,
) {
    // Re-attach direct watch on config.toml (handles atomic rename to a new inode on kqueue).
    if config_path.exists() {
        let _ = watcher.unwatch(config_path);
        let _ = watcher.watch(config_path, RecursiveMode::NonRecursive);
    }

    for dir in extra_theme_dirs {
        if dir.is_dir() && !watched_dirs.contains(dir) && watcher.watch(dir, RecursiveMode::NonRecursive).is_ok() {
            watched_dirs.insert(dir.clone());
        }
    }

    let mut desired_files = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(config_themes_dir) {
        for entry in entries.flatten().take(MAX_DIRECT_THEME_FILE_WATCHES) {
            let p = entry.path();
            if p.is_file() {
                desired_files.insert(p);
            }
        }
    }
    for abs_path in abs_theme_paths {
        if let Some(parent) = abs_path.parent()
            && parent.is_dir()
            && !watched_dirs.contains(parent)
            && watcher.watch(parent, RecursiveMode::NonRecursive).is_ok()
        {
            watched_dirs.insert(parent.to_path_buf());
        }
        if abs_path.is_file() {
            desired_files.insert(abs_path.clone());
        }
    }

    watched_files.retain(|old| {
        if !desired_files.contains(old) {
            let _ = watcher.unwatch(old);
            false
        } else {
            true
        }
    });
    for file in desired_files {
        let _ = watcher.unwatch(&file);
        if watcher.watch(&file, RecursiveMode::NonRecursive).is_ok() {
            watched_files.insert(file);
        }
    }
}

#[cfg(test)]
mod theme_path_tests {
    use super::extract_absolute_theme_paths;
    use std::path::PathBuf;

    #[test]
    fn extract_absolute_theme_paths_handles_multibyte_utf8_safely() {
        #[cfg(windows)]
        let (spec, expected) = (
            r"暗黑主题,light:C:\tmp\中文主题,dark:默认主题",
            PathBuf::from(r"C:\tmp\中文主题"),
        );
        #[cfg(not(windows))]
        let (spec, expected) = (
            "暗黑主题,light:/tmp/中文主题,dark:默认主题",
            PathBuf::from("/tmp/中文主题"),
        );
        let paths = extract_absolute_theme_paths(spec);
        assert_eq!(paths, vec![expected]);
    }
}

#[cfg(test)]
mod runtime_command_tests {
    use super::*;
    use crate::ActiveModal;
    use std::sync::atomic::AtomicUsize;

    fn make_test_runtime() -> (
        ClientRuntime,
        mpsc::UnboundedReceiver<WireFrame>,
        Arc<AtomicUsize>,
    ) {
        let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), false, None);
        view.viewed_tab_id = Some("tab-1".to_string());
        let dirty_gen = AtomicU64::new(view.dirty_gen());
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let shared = Arc::new(RuntimeShared {
            view: Mutex::new(view),
            dirty_gen,
            is_remote: AtomicBool::new(false),
            actions: Mutex::new(Vec::new()),
            shutting_down_server: AtomicBool::new(false),
            rtt_poll_notify: Notify::new(),
            waker: Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        });
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (attachment_tx, _attachment_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let rt = ClientRuntime {
            shared,
            config_path: PathBuf::from("/tmp/dorat-test-config.toml"),
            state_dir: PathBuf::from("/tmp/dorat-test-state"),
            attachment_dir_override: Arc::new(Mutex::new(None)),
            outbound_tx,
            cmd_tx,
            attachment_tx,
            shutdown_tx,
            thread: Mutex::new(None),
        };
        (rt, outbound_rx, wakes)
    }

    #[test]
    fn runtime_commands_route_through_run_view_mutation() {
        let (rt, mut outbound_rx, wakes) = make_test_runtime();

        // ResetTerminal command emits ResetTerminal, marks dirty, pushes Redraw, and wakes.
        let gen_before = rt.dirty_gen();
        rt.execute(WindowCommand::ResetTerminal);
        let frame = outbound_rx.try_recv().expect("ResetTerminal frame");
        assert!(matches!(
            frame.parse_client_control(),
            Ok(Some(ClientControl::ResetTerminal { ref tab_id })) if tab_id == "tab-1"
        ));
        assert!(
            rt.dirty_gen() > gen_before,
            "execute(WindowCommand::ResetTerminal) must mark view dirty"
        );
        let actions = rt.poll_actions();
        assert!(
            actions.iter().any(|a| matches!(a, ClientAction::Redraw)),
            "execute(WindowCommand::ResetTerminal) must enqueue ClientAction::Redraw"
        );
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        // OpenSettings emits QueryServerStatus via eff.outbound, opens modal, redraws, wakes.
        wakes.store(0, Ordering::SeqCst);
        rt.execute(WindowCommand::OpenSettings(None));
        let frame = outbound_rx.try_recv().expect("QueryServerStatus frame");
        assert!(matches!(
            frame.parse_client_control(),
            Ok(Some(ClientControl::QueryServerStatus))
        ));
        assert!(rt.has_open_modal());
        assert!(rt.poll_actions().iter().any(|a| matches!(a, ClientAction::Redraw)));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        // QuitGui and QuitStopServer route through execute.
        rt.execute(WindowCommand::QuitGui);
        assert!(matches!(
            *rt.shared.view.lock().unwrap().overlays.modal(),
            ActiveModal::ConfirmQuit { .. }
        ));
        rt.execute(WindowCommand::QuitStopServer);
        assert!(matches!(
            *rt.shared.view.lock().unwrap().overlays.modal(),
            ActiveModal::ConfirmQuitStopServer
        ));
        // Remote QuitStopServer flows through WindowCommand::QuitStopServer -> QuitGuiOnly.
        {
            let mut view = rt.shared.view.lock().unwrap();
            view.is_remote = true;
        }
        let _ = rt.poll_actions();
        rt.execute(WindowCommand::QuitStopServer);
        assert!(
            rt.poll_actions()
                .iter()
                .any(|a| matches!(a, ClientAction::QuitGuiOnly)),
            "WindowCommand::QuitStopServer must emit QuitGuiOnly for remote sessions"
        );
    }
}
