//! Background-threaded `ClientRuntime` bridging async `ClientTransport` + `dorat_vt`
//! processing with thread-safe, non-blocking GUI main-thread access.

mod attachments;
mod config_watcher;
mod transport;

#[cfg(test)]
#[path = "tests.rs"]
mod runtime_command_tests;

pub use self::transport::{coalesce_outbound_frames, partition_outbound_for_send};

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dorat_core::config::{Config, ConfigWriteError, update_config_in_place_batch};
use dorat_core::fixed_url::build_livecodes_fixed_url;
use dorat_core::i18n::{Language, StrKey, t};
use dorat_core::keybindings::KeyMods;
use dorat_core::power::PowerTier;
use dorat_core::protocol::{ClientControl, ClientKind, ProtocolError, WireFrame};
use dorat_core::remote_store::{
    clear_remembered_remote_url, load_or_create_fixed_url_identity, load_remembered_remote_url,
    save_remembered_remote_url,
};
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::workspace::{TabId, WorkspaceId};
use dorat_vt::{KeyInput, Mods, VtError};
use thiserror::Error;
use tokio::sync::{Notify, mpsc, watch};

use crate::chrome::{PlatformChrome, ViewportGeometry};
use crate::render_scene::{SceneFrame, UiFontMetrics};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::transport::{Endpoint, TransportError};
use crate::view_input::{
    AttachmentPayload, ClipboardPayload, FixedUrlResult, KeyDownInput, KeyOutcome, MacosOptionMeta,
    PointerButtonEvent, PointerDirective, PointerScrollEvent, RuntimeOp, WindowCommand,
};

use attachments::run_attachment_worker_loop;
use config_watcher::{run_config_watcher_loop, start_config_watcher};
use self::transport::run_transport_loop;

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
    RequestPaste { escaped: bool },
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
    NextWindow,
    ToggleFullscreen,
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
            Self::RequestPaste { escaped } => f
                .debug_struct("RequestPaste")
                .field("escaped", escaped)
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
            Self::NextWindow => f.write_str("NextWindow"),
            Self::ToggleFullscreen => f.write_str("ToggleFullscreen"),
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

    /// Executes a unified [`WindowCommand`] through `WindowSessionView` and `run_view_mutation`.
    pub fn execute(&self, cmd: WindowCommand) {
        self.run_view_mutation(|view| ((), view.execute(cmd)));
    }

    /// Handles a logical-point pointer button press under one lock.
    pub fn pointer_down(&self, ev: PointerButtonEvent) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_down(ev))
    }

    /// Handles a logical-point pointer move/drag under one lock.
    pub fn pointer_move(&self, x_pt: f32, y_pt: f32, mods: Mods) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_move(x_pt, y_pt, mods))
    }

    /// Handles a logical-point pointer button release under one lock.
    pub fn pointer_up(&self, ev: PointerButtonEvent) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_up(ev))
    }

    /// Handles modal, smooth, and discrete terminal wheel scrolling under one lock.
    pub fn pointer_scroll(&self, ev: PointerScrollEvent) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_scroll(ev))
    }

    /// Clears hover highlights and URL hand cursor when the pointer exits the window.
    pub fn pointer_leave(&self) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_leave())
    }

    /// Cancels active drags, `+` long-press, and terminal mouse capture (releasing selection drag).
    pub fn pointer_cancel(&self) -> PointerDirective {
        self.run_view_mutation(|view| view.pointer_cancel())
    }

    /// Executes an OS menu command under the single-lock focus priority gate.
    pub fn execute_menu_command(&self, cmd: WindowCommand) {
        self.run_view_mutation(|view| ((), view.execute_menu_command(cmd)));
    }

    /// Single-lock key dispatch combining shortcut recording, text-field capture, modal/menu
    /// routing, configured keybindings, and optional raw PTY key encoding.
    pub fn handle_key_down(&self, input: KeyDownInput) -> KeyOutcome {
        self.run_view_mutation(|view| view.handle_key_down(input))
    }

    /// Single-lock key release dispatch honoring suppressed keys and focus layers.
    pub fn handle_key_up(&self, key_input: KeyInput) {
        self.run_view_mutation(|view| ((), view.handle_key_up(key_input)));
    }

    /// Single-lock macOS Option key dispatch forwarding Option-as-Alt metadata to
    /// `WindowSessionView::handle_key_down`.
    pub fn handle_key_down_with_option_meta(
        &self,
        mut input: KeyDownInput,
        opt_left: bool,
        opt_right: bool,
        opt_key_input: Option<KeyInput>,
    ) -> KeyOutcome {
        input.option_meta = opt_key_input.map(|key_input| MacosOptionMeta {
            left: opt_left,
            right: opt_right,
            key_input,
        });
        self.run_view_mutation(|view| view.handle_key_down(input))
    }

    /// Routes committed text / IME result text (`insertText:`, `WM_CHAR`, `GCS_RESULTSTR`).
    /// Returns `true` when consumed by an active text field or open modal (never leaking to PTY).
    pub fn handle_text_commit(&self, text: &str) -> bool {
        self.run_view_mutation(|view| (view.handle_text_commit(text), ViewEffects::default()))
    }

    /// Atomically routes committed text to focused UI text input, falling back to encoding
    /// `fallback_key` to the active terminal session under the same `view` lock.
    pub fn handle_text_commit_or_send_key(&self, text: &str, fallback_key: KeyInput) -> bool {
        self.run_view_mutation(|view| {
            if view.handle_text_commit(text) {
                return (true, ViewEffects::default());
            }
            if view.is_blocking_terminal_input() {
                return (false, ViewEffects::default());
            }
            let outbound = view.encode_key(fallback_key).into_iter().collect();
            (
                false,
                ViewEffects {
                    outbound,
                    ..Default::default()
                },
            )
        })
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

    /// Routes clipboard paste and OS drag-drop payloads under one lock, enqueueing async
    /// attachment I/O/uploads only when targeting the active terminal session.
    pub fn handle_clipboard_paste(&self, payload: ClipboardPayload, escaped: bool) {
        if let Some((tab_id, conn_gen, att)) =
            self.run_view_mutation(|view| view.handle_clipboard_paste(payload, escaped))
        {
            let _ = self.attachment_tx.send(AttachmentJob {
                tab_id,
                conn_gen,
                payload: att,
            });
        }
    }

    /// Returns the selected text from either the focused UI text field (never exposing
    /// masked passwords) or the active terminal selection when no modal is open.
    pub fn handle_copy_request(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.handle_copy_request()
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

    pub fn send_key(&self, input: KeyInput) {
        self.run_view_mutation(|view| {
            if view.is_blocking_terminal_input() {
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

    pub fn copy_selection(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.copy_selection()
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

    // --- Track 3: Non-Blocking Attachment Dir Override ---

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
        self.execute(WindowCommand::RenameTab {
            tab_id: tab_id.as_ref().to_string(),
            custom_title,
        });
    }

    pub fn move_tab_to_workspace(&self, tab_id: TabId, target_workspace_id: WorkspaceId) {
        self.execute(WindowCommand::MoveTabToWorkspace {
            tab_id,
            target_workspace_id,
        });
    }

    pub fn rename_workspace(&self, workspace_id: impl AsRef<str>, name: Option<String>) {
        self.execute(WindowCommand::RenameWorkspace {
            workspace_id: workspace_id.as_ref().to_string(),
            name,
        });
    }

    pub fn create_workspace(&self, name: Option<String>) {
        match name {
            None => self.execute(WindowCommand::CreateWorkspace),
            Some(name) => self.execute(WindowCommand::CreateNamedWorkspace(name)),
        }
    }

    /// Requests a graceful shutdown of the local background `dorat server`.
    /// No-op for remote clients.
    pub fn request_shutdown_server(&self) {
        self.run_view_mutation(|_| {
            (
                (),
                ViewEffects {
                    runtime_ops: vec![RuntimeOp::ShutdownServer],
                    ..ViewEffects::default()
                },
            )
        });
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
                    let eff = view.complete_config_commit(*commit, res);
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
            RuntimeOp::ReloadConfig => {
                let (dark_appearance, extra_theme_dirs) = {
                    let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                    (view.dark_appearance, view.extra_theme_dirs().to_vec())
                };
                let res = match std::fs::read_to_string(config_path) {
                    Ok(text) => {
                        let (new_cfg, warnings) = dorat_core::config::parse_config_lenient(&text);
                        match warnings
                            .iter()
                            .find(|w| w.key == "<syntax>" || w.key == "<file>")
                            .map(|w| w.message.clone())
                        {
                            Some(msg) => Err(msg),
                            None => dorat_core::theme::try_resolve_theme_spec(
                                &new_cfg.theme,
                                dark_appearance,
                                &extra_theme_dirs,
                            )
                            .map(|theme| {
                                let available =
                                    dorat_core::theme::list_available_themes(&extra_theme_dirs);
                                (new_cfg, theme, available)
                            }),
                        }
                    }
                    Err(e) => Err(format!("failed to read config file: {e}")),
                };
                let (eff, d) = shared.with_view_mut(|view| {
                    let before = view.dirty_gen();
                    let eff = view.apply_reload_config_resolved(res, Instant::now());
                    (eff, view.dirty_gen() != before)
                });
                dirtied |= d;
                for frame in eff.outbound {
                    let _ = outbound_tx.send(frame);
                }
                all_actions.extend(eff.actions);
            }
        }
    }
    dirtied
}
