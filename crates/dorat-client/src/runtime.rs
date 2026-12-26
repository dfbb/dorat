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
    Config, ConfigPatch, ConfigWriteError, DEFAULT_FONT_SIZE, DEFAULT_MINIMUM_CONTRAST,
    DEFAULT_UI_FONT_SIZE, MAX_FONT_SIZE, MAX_HISTORY_SCREEN_MAX_LINES,
    MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_MINIMUM_CONTRAST, MAX_OPACITY, MAX_SCROLLBACK_MAX_BYTES,
    MAX_UI_FONT_SIZE, MIN_FONT_SIZE, MIN_MINIMUM_CONTRAST, MIN_OPACITY, MIN_UI_FONT_SIZE,
    SshHostValidationError, load_config_lenient, update_config_in_place_batch,
    validate_and_normalize_ssh_host,
};
use dorat_core::fixed_url::build_livecodes_fixed_url;
use dorat_core::grid::compute_desktop_target_grid;
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::icons::pick_random_workspace_icon_id;
use dorat_core::keybindings::{KeyActionId, KeyBinding, KeyCode, KeyMods, KeybindingsConfig};
use dorat_core::power::PowerTier;
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_WIRE_BATCH_FRAMES, ProtocolError, RemoteHostConfigPatch,
    RemoteTunnelState, WireFrame,
};
use dorat_core::remote_store::load_or_create_fixed_url_identity;
use dorat_core::security::{
    MIN_REMOTE_PASSWORD_LEN, NormalizedRemoteUrl, SecurityError, format_remote_url_with_token,
    generate_remote_password, parse_remote_host_with_token,
};
use dorat_core::workspace::{TabId, WorkspaceId, tab_close_guard_info};
use dorat_vt::{KeyInput, MouseInput, VtError};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;
use tokio::sync::{Notify, mpsc, watch};

use crate::chrome::{HitTarget, PlatformChrome, PopoverAction, PopoverKind};
use crate::content_processor::build_search_url;
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuKind, FontBrowserTarget, ModalAction,
    RemoteLoginReturn, RemoteStopReason, SettingsCategory, SettingsFieldId,
    format_tunnel_log_entry,
};
use crate::render_scene::{SceneFrame, UiFontMetrics};
use crate::session_view::{ClientViewError, ViewEffects, WindowSessionView};
use crate::text_field::TextFieldKeyResult;
use crate::transport::{
    ClientTransport, Endpoint, ReconnectPolicy, TransportError, TransportReceiver,
};

const WORKSPACE_COLOR_CYCLE: &[&str] = &[
    "#89b4fa", "#a6e3a1", "#f9e2af", "#f38ba8", "#cba6f7", "#94e2d5", "#fab387",
];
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
            .with_state_dir(state_dir);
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
                        bg_outbound_tx,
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
        let changed = self
            .shared
            .with_view_mut(|view| view.set_hovered_target(target));
        if changed {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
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
        let actions = self
            .shared
            .with_view_mut(|view| view.tick_modal_timers_at(now).actions);
        let has_actions = !actions.is_empty();
        if has_actions {
            self.shared.push_actions(actions);
            self.shared.wake();
        }
        has_actions
    }

    /// Handles a clicked chrome, popover, modal, context-menu, or inline-rename `HitTarget`.
    pub fn handle_hit_target(
        &self,
        target: HitTarget,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) {
        let mut outbound = Vec::new();
        let mut new_actions = Vec::new();
        let mut trigger_shutdown = false;

        let dirtied = self.shared.with_view_mut(|view| {
            let before_gen = view.dirty_gen();
            view.set_viewport_metrics(view_px, cell_px);

            // Clicking anywhere outside an active inline tab rename field cancels editing cleanly.
            if !matches!(target, HitTarget::InlineTabRenameField(_))
                && view.inline_tab_rename.is_some()
            {
                view.inline_tab_rename = None;
                view.mark_dirty();
            }

            match target {
                HitTarget::InlineTabRenameField(_) => {}
                HitTarget::ContextMenuBackdrop => {
                    if view.context_menu.take().is_some() {
                        view.mark_dirty();
                    }
                }
                HitTarget::ContextMenuItem(action) => {
                    if action == ContextMenuAction::TabMoveToSubmenu {
                        if let Some(menu) = &mut view.context_menu {
                            menu.submenu_open = true;
                            view.mark_dirty();
                        }
                    } else if let Some(menu) = view.context_menu.take() {
                        match action {
                            ContextMenuAction::Copy => {
                                if !menu.selected_text.is_empty() {
                                    new_actions.push(ClientAction::CopyClipboard(menu.selected_text));
                                }
                            }
                            ContextMenuAction::Search => {
                                if let Some(url) = build_search_url(
                                    &view.local_config.content.search_url_template,
                                    &menu.selected_text,
                                ) {
                                    new_actions.push(ClientAction::OpenExternalUrl(url));
                                } else {
                                    let lang = view.resolved_language();
                                    let mut eff = ViewEffects::default();
                                    view.replace_active_modal(
                                        ActiveModal::Notice {
                                            title: t(lang, StrKey::RuntimeInvalidSearchUrlTitle)
                                                .to_string(),
                                            message: t(lang, StrKey::RuntimeInvalidSearchUrlBody)
                                                .to_string(),
                                        },
                                        &mut eff,
                                    );
                                    new_actions.extend(eff.actions);
                                }
                            }
                            ContextMenuAction::TabNew => {
                                if let ContextMenuKind::Tab { tab_id, .. } = menu.kind {
                                    enqueue_create_tab_from_source(
                                        view,
                                        Some(tab_id),
                                        view_px,
                                        cell_px,
                                        None,
                                        None,
                                        &mut outbound,
                                    );
                                }
                            }
                            ContextMenuAction::TabRename => {
                                if let ContextMenuKind::Tab { tab_id, .. } = menu.kind {
                                    let _ = view.begin_inline_tab_rename(&tab_id);
                                }
                            }
                            ContextMenuAction::TabMoveToWorkspace(target_workspace_id) => {
                                if let ContextMenuKind::Tab {
                                    tab_id,
                                    source_workspace_id,
                                } = menu.kind
                                    && target_workspace_id != source_workspace_id
                                    && let Ok(f) =
                                        WireFrame::client_control(&ClientControl::MoveTabToWorkspace {
                                            tab_id,
                                            target_workspace_id,
                                        })
                                {
                                    outbound.push(f);
                                }
                            }
                            ContextMenuAction::TabMoveToSubmenu => {}
                        }
                        view.mark_dirty();
                    }
                }
                HitTarget::ModalBackdrop => {
                    self.dismiss_modal_if_allowed(view, false, &mut new_actions);
                }
                HitTarget::ModalSurface => {}
                HitTarget::ModalItem(modal_action) => {
                    self.apply_modal_action(
                        view,
                        modal_action,
                        view_px,
                        cell_px,
                        &mut outbound,
                        &mut new_actions,
                        &mut trigger_shutdown,
                    );
                }
                HitTarget::WorkspaceButton => {
                    view.context_menu = None;
                    view.active_popover = if view.active_popover == PopoverKind::Workspace {
                        PopoverKind::None
                    } else {
                        PopoverKind::Workspace
                    };
                    view.pending_delete_workspace = None;
                    view.icon_picker_workspace = None;
                    view.pending_stop_server_confirm = false;
                    view.mark_dirty();
                }
                HitTarget::SettingsButton => {
                    view.context_menu = None;
                    if matches!(view.active_modal, ActiveModal::Settings { .. }) {
                        let mut eff = ViewEffects::default();
                        view.replace_active_modal(ActiveModal::None, &mut eff);
                        new_actions.extend(eff.actions);
                    } else {
                        if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
                            outbound.push(f);
                        }
                        new_actions.extend(view.open_settings().actions);
                    }
                }
                HitTarget::Tab(tab_id) => {
                    view.active_popover = PopoverKind::None;
                    view.context_menu = None;
                    view.pending_delete_workspace = None;
                    view.icon_picker_workspace = None;
                    view.pending_stop_server_confirm = false;
                    outbound.extend(view.select_tab(tab_id, view_px, cell_px));
                }
                HitTarget::TabClose(tab_id) => {
                    view.active_popover = PopoverKind::None;
                    view.context_menu = None;
                    view.icon_picker_workspace = None;
                    self.request_close_tab(view, tab_id, &mut outbound, &mut new_actions);
                    view.mark_dirty();
                }
                HitTarget::EmptyStateNewTab => {
                    view.active_popover = PopoverKind::None;
                    view.context_menu = None;
                    view.icon_picker_workspace = None;
                    enqueue_create_tab(view, view_px, cell_px, &mut outbound);
                    view.mark_dirty();
                }
                HitTarget::NewTabButton => {
                    // Defensive fallback for callers that do not use begin/end_new_tab_press.
                    view.active_popover = PopoverKind::None;
                    view.context_menu = None;
                    view.icon_picker_workspace = None;
                    enqueue_create_tab(view, view_px, cell_px, &mut outbound);
                    view.mark_dirty();
                }
                HitTarget::ExitBannerRestart(tab_id) => {
                    if let Ok(f) = WireFrame::client_control(&ClientControl::RestartTab { tab_id }) {
                        outbound.push(f);
                    }
                    view.mark_dirty();
                }
                HitTarget::CaptionClose => {
                    new_actions.push(ClientAction::CloseWindow);
                }
                HitTarget::PopoverItem(action) => {
                    self.apply_popover_action(
                        view,
                        action,
                        view_px,
                        cell_px,
                        &mut outbound,
                        &mut new_actions,
                        &mut trigger_shutdown,
                    );
                }
                HitTarget::PopoverBackground => {}
                HitTarget::Terminal
                | HitTarget::WindowDrag
                | HitTarget::None
                | HitTarget::TrafficLights
                | HitTarget::CaptionMin
                | HitTarget::CaptionMax => {
                    if view.active_popover != PopoverKind::None {
                        view.active_popover = PopoverKind::None;
                        view.pending_delete_workspace = None;
                        view.icon_picker_workspace = None;
                        view.pending_stop_server_confirm = false;
                        view.mark_dirty();
                    }
                    if view.context_menu.take().is_some() {
                        view.mark_dirty();
                    }
                }
            }
            view.dirty_gen() != before_gen
        });

        if trigger_shutdown {
            self.request_shutdown_server();
        }
        self.enqueue_outbound(outbound);
        let had_actions = !new_actions.is_empty();
        if had_actions {
            self.shared.push_actions(new_actions);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
        }
        if dirtied || had_actions || trigger_shutdown {
            self.shared.wake();
        }
    }

    fn dismiss_modal_if_allowed(
        &self,
        view: &mut WindowSessionView,
        allow_dangerous_cancel: bool,
        actions: &mut Vec<ClientAction>,
    ) {
        match &view.active_modal {
            ActiveModal::None => return,
            ActiveModal::RemoteConnecting { .. }
            | ActiveModal::RemoteConnectFailed { .. }
            | ActiveModal::RemoteServerStopped { .. }
            | ActiveModal::RemoteLogin { .. } => return,
            ActiveModal::Settings { .. }
            | ActiveModal::ThemeBrowser { .. }
            | ActiveModal::FontBrowser { .. }
            | ActiveModal::ConfirmDeleteWorkspace { .. }
            | ActiveModal::ConfirmCloseTab { .. }
            | ActiveModal::ConfirmQuit { .. }
            | ActiveModal::ConfirmQuitStopServer
                if !allow_dangerous_cancel =>
            {
                return;
            }
            _ => {}
        }
        let mut eff = ViewEffects::default();
        view.replace_active_modal(ActiveModal::None, &mut eff);
        actions.extend(eff.actions);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_modal_action(
        &self,
        view: &mut WindowSessionView,
        action: ModalAction,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
        trigger_shutdown: &mut bool,
    ) {
        match action {
            ModalAction::Close | ModalAction::DismissNotice => {
                self.dismiss_modal_if_allowed(view, true, actions);
            }
            ModalAction::SelectSettingsCategory(cat) => {
                let mut switched_to_remote = false;
                if let ActiveModal::Settings {
                    category,
                    scroll_y,
                    recording_action,
                    pending_conflict,
                    fields,
                    confirm_clear_history,
                    confirm_stop_server,
                    ..
                } = &mut view.active_modal
                {
                    *category = cat;
                    *scroll_y = 0.0;
                    *recording_action = None;
                    *pending_conflict = None;
                    fields.focused = None;
                    *confirm_clear_history = false;
                    *confirm_stop_server = false;
                    switched_to_remote = cat == SettingsCategory::Remote;
                    view.mark_dirty();
                }
                if switched_to_remote
                    && !view.is_remote
                    && let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus)
                {
                    outbound.push(f);
                }
            }
            ModalAction::OpenThemeBrowser => {
                actions.extend(view.open_theme_browser().actions);
            }
            ModalAction::OpenFontBrowser => {
                actions.extend(view.open_font_browser().actions);
                actions.push(ClientAction::RequestFontList);
            }
            ModalAction::OpenUiFontBrowser => {
                let need_list = view.available_all_fonts.is_empty();
                actions.extend(view.open_ui_font_browser().actions);
                if need_list {
                    actions.push(ClientAction::RequestAllFontList);
                }
            }
            ModalAction::SetLanguage(pref) => {
                if self.persist_and_apply_config_patch(view, ConfigPatch::Language(pref), actions) {
                    let new_lang = view.resolved_language();
                    if let ActiveModal::Settings { fields, .. } = &mut view.active_modal {
                        fields.refresh_placeholders(new_lang);
                    }
                    actions.push(ClientAction::RebuildNativeMenus);
                }
            }
            ModalAction::FontSizeDecrease => {
                let next = (view.local_config.font_size - 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
            }
            ModalAction::FontSizeIncrease => {
                let next = (view.local_config.font_size + 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
            }
            ModalAction::FontSizeReset => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::FontSize(DEFAULT_FONT_SIZE),
                    actions,
                );
            }
            ModalAction::UiFontSizeDecrease => {
                let next = (view.local_config.ui_font_size - 1.0)
                    .clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::UiFontSize(next), actions);
            }
            ModalAction::UiFontSizeIncrease => {
                let next = (view.local_config.ui_font_size + 1.0)
                    .clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::UiFontSize(next), actions);
            }
            ModalAction::UiFontSizeReset => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::UiFontSize(DEFAULT_UI_FONT_SIZE),
                    actions,
                );
            }
            ModalAction::OpacityDecrease => {
                let raw = (view.local_config.opacity - 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.persist_and_apply_config_patch(view, ConfigPatch::Opacity(next), actions);
            }
            ModalAction::OpacityIncrease => {
                let raw = (view.local_config.opacity + 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.persist_and_apply_config_patch(view, ConfigPatch::Opacity(next), actions);
            }
            ModalAction::SetMinimumContrast(preset) => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::MinimumContrast(preset.value()),
                    actions,
                );
            }
            ModalAction::FocusSettingsField(id) => {
                if let ActiveModal::Settings {
                    fields,
                    recording_action,
                    ..
                } = &mut view.active_modal
                {
                    *recording_action = None;
                    fields.focused = Some(id);
                    view.mark_dirty();
                }
            }
            ModalAction::TogglePasswordReveal => {
                if let ActiveModal::Settings { fields, .. } = &mut view.active_modal {
                    fields.remote_password.toggle_reveal();
                    view.mark_dirty();
                }
            }
            ModalAction::ToggleHistoryEnabled => {
                let next = !view.effective_config().history.enabled;
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::HistoryEnabled(next),
                    outbound,
                    actions,
                );
            }
            ModalAction::RequestClearHistoryCache => {
                if let ActiveModal::Settings {
                    confirm_clear_history,
                    ..
                } = &mut view.active_modal
                {
                    *confirm_clear_history = true;
                    view.mark_dirty();
                }
            }
            ModalAction::ConfirmClearHistoryCache => {
                let lang = view.resolved_language();
                if let ActiveModal::Settings {
                    confirm_clear_history,
                    save_feedback,
                    ..
                } = &mut view.active_modal
                {
                    *confirm_clear_history = false;
                    *save_feedback =
                        Some(t(lang, StrKey::RuntimeHistoryClearRequested).to_string());
                }
                if let Ok(f) = WireFrame::client_control(&ClientControl::ClearHistoryCache) {
                    outbound.push(f);
                }
                view.mark_dirty();
            }
            ModalAction::CancelClearHistoryCache => {
                if let ActiveModal::Settings {
                    confirm_clear_history,
                    ..
                } = &mut view.active_modal
                {
                    *confirm_clear_history = false;
                    view.mark_dirty();
                }
            }
            ModalAction::StartRecordKeybinding(act) => {
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    fields,
                    ..
                } = &mut view.active_modal
                {
                    *recording_action = Some(act);
                    *pending_conflict = None;
                    fields.focused = None;
                    view.mark_dirty();
                }
            }
            ModalAction::CancelRecordKeybinding => {
                if let ActiveModal::Settings {
                    recording_action, ..
                } = &mut view.active_modal
                {
                    *recording_action = None;
                    view.mark_dirty();
                }
            }
            ModalAction::ResetKeybinding(act) => {
                let def = KeybindingsConfig::default_binding_for(act, view.is_macos);
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                } = &mut view.active_modal
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.persist_and_apply_config_patch(view, ConfigPatch::Keybinding(act, def), actions);
            }
            ModalAction::ResetAllKeybindings => {
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                } = &mut view.active_modal
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.persist_and_apply_config_patch(view, ConfigPatch::ResetAllKeybindings, actions);
            }
            ModalAction::ConfirmConflictReplace => {
                let conflict = if let ActiveModal::Settings {
                    pending_conflict, ..
                } = &mut view.active_modal
                {
                    pending_conflict.take()
                } else {
                    None
                };
                if let Some((target_act, conflict_act, binding)) = conflict {
                    self.persist_and_apply_config_patches(
                        view,
                        &[
                            ConfigPatch::Keybinding(conflict_act, None),
                            ConfigPatch::Keybinding(target_act, Some(binding)),
                        ],
                        actions,
                    );
                }
            }
            ModalAction::CancelConflict => {
                if let ActiveModal::Settings {
                    pending_conflict, ..
                } = &mut view.active_modal
                {
                    *pending_conflict = None;
                    view.mark_dirty();
                }
            }
            ModalAction::ToggleRemoteEnabled => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.local_config.remote.enabled {
                        self.persist_and_apply_config_patch(
                            view,
                            ConfigPatch::RemoteEnabled(false),
                            actions,
                        );
                    } else {
                        let pending_pw =
                            if let ActiveModal::Settings { fields, .. } = &view.active_modal {
                                fields.remote_password.text.clone()
                            } else {
                                view.local_config.remote.password.clone()
                            };
                        if pending_pw.is_empty() {
                            match generate_remote_password() {
                                Ok(new_pw) => {
                                    let patches = [
                                        ConfigPatch::RemotePassword(new_pw.clone()),
                                        ConfigPatch::RemoteEnabled(true),
                                    ];
                                    if self.persist_and_apply_config_patches(
                                        view, &patches, actions,
                                    ) {
                                        if let ActiveModal::Settings { fields, .. } =
                                            &mut view.active_modal
                                        {
                                            fields.remote_password.set_text(&new_pw);
                                        }
                                        set_settings_notice(
                                            view,
                                            t(lang, StrKey::RuntimeRemoteEnabledGeneratedPw),
                                        );
                                    }
                                }
                                Err(e) => {
                                    let err_str = e.to_string();
                                    set_settings_notice(
                                        view,
                                        tf(
                                            lang,
                                            StrKey::RuntimeFailedGeneratePassword,
                                            &[("detail", err_str.as_str())],
                                        ),
                                    );
                                }
                            }
                        } else if pending_pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                            let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                            if let ActiveModal::Settings { fields, .. } = &mut view.active_modal {
                                fields.remote_password.set_error(Some(tf(
                                    lang,
                                    StrKey::ValidationPasswordMinOnly,
                                    &[("min", min_str.as_str())],
                                )));
                            }
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeRemotePasswordTooShort,
                                    &[("min", min_str.as_str())],
                                ),
                            );
                        } else {
                            let mut patches = Vec::new();
                            if pending_pw != view.local_config.remote.password {
                                patches.push(ConfigPatch::RemotePassword(pending_pw));
                            }
                            patches.push(ConfigPatch::RemoteEnabled(true));
                            self.persist_and_apply_config_patches(view, &patches, actions);
                        }
                    }
                }
            }
            ModalAction::ToggleRemoteLocalEcho => {
                let next = !view.local_config.remote.local_echo;
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::RemoteLocalEcho(next),
                    actions,
                );
            }
            ModalAction::OpenRemoteLoginFromSettings => {
                actions.extend(
                    view.open_remote_login(RemoteLoginReturn::SettingsRemote, false)
                        .actions,
                );
            }
            ModalAction::LogoutFromRemoteHost | ModalAction::SwitchToLocal => {
                let _ = self.cmd_tx.send(TransportCommand::CancelRemote);
                actions.extend(view.begin_switch_to_local().actions);
                actions.push(ClientAction::SwitchToLocalMode);
            }
            ModalAction::QuitFromRemoteModal => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                actions.push(ClientAction::QuitGuiOnly);
            }
            ModalAction::RetryRemoteConnect => {
                actions.extend(view.begin_remote_retry().actions);
                let _ = self.cmd_tx.send(TransportCommand::RetryRemote);
            }
            ModalAction::EditRemoteLoginUrl => {
                actions.extend(
                    view.open_remote_login(RemoteLoginReturn::ConnectFailed, true)
                        .actions,
                );
            }
            ModalAction::OpenRemoteLoginFromStopped => {
                actions.extend(
                    view.open_remote_login(RemoteLoginReturn::RemoteServerStopped, false)
                        .actions,
                );
            }
            ModalAction::RemoteLoginFocusUrl => {
                view.mark_dirty();
            }
            ModalAction::ToggleRemoteLoginReveal => {
                if let ActiveModal::RemoteLogin { url_field, .. } = &mut view.active_modal {
                    url_field.toggle_reveal();
                    view.mark_dirty();
                }
            }
            ModalAction::ToggleRememberRemoteLogin => {
                if let ActiveModal::RemoteLogin { remember, .. } = &mut view.active_modal {
                    *remember = !*remember;
                    view.mark_dirty();
                }
            }
            ModalAction::CancelRemoteLogin => {
                let return_to = match &view.active_modal {
                    ActiveModal::RemoteLogin { return_to, .. } => Some(*return_to),
                    _ => None,
                };
                match return_to {
                    Some(RemoteLoginReturn::SettingsRemote) => {
                        actions.extend(
                            view.open_settings_category(SettingsCategory::Remote)
                                .actions,
                        );
                    }
                    Some(RemoteLoginReturn::RemoteServerStopped) => {
                        actions.extend(view.restore_remote_server_stopped().actions);
                    }
                    Some(RemoteLoginReturn::ConnectFailed) => {
                        actions.extend(view.restore_remote_connect_failed().actions);
                    }
                    None => {}
                }
            }
            ModalAction::SubmitRemoteLogin => {
                let lang = view.resolved_language();
                let submitted = if let ActiveModal::RemoteLogin {
                    url_field,
                    remember,
                    error_message,
                    return_to,
                } = &mut view.active_modal
                {
                    let raw = url_field.text.trim().to_string();
                    if raw.is_empty() {
                        *error_message = Some(t(lang, StrKey::RemoteLoginErrEmpty).to_string());
                        view.mark_dirty();
                        None
                    } else {
                        match parse_remote_host_with_token(&raw, false) {
                            Ok((url, Some(password))) if !password.is_empty() => {
                                *error_message = None;
                                Some((raw, url, password, *remember, *return_to))
                            }
                            Ok((_, _)) => {
                                *error_message =
                                    Some(t(lang, StrKey::RemoteLoginErrMissingToken).to_string());
                                view.mark_dirty();
                                None
                            }
                            Err(SecurityError::InsecureNonLoopbackHttp { .. }) => {
                                *error_message =
                                    Some(t(lang, StrKey::RemoteLoginErrInsecureHttp).to_string());
                                view.mark_dirty();
                                None
                            }
                            Err(err) => {
                                let detail = err.to_string();
                                *error_message = Some(tf(
                                    lang,
                                    StrKey::RemoteLoginErrInvalidUrl,
                                    &[("detail", detail.as_str())],
                                ));
                                view.mark_dirty();
                                None
                            }
                        }
                    }
                } else {
                    None
                };

                if let Some((raw_url, url, password, remember, return_to)) = submitted {
                    let host_display = url.display_host();
                    actions.extend(
                        view.set_pending_remote_login(raw_url, remember, return_to, host_display)
                            .actions,
                    );
                    actions.push(ClientAction::SwitchToRemoteMode { url, password });
                }
            }
            ModalAction::CopyPublicUrl => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    let public_url = match &view.remote_tunnel {
                        RemoteTunnelState::Connected { public_url, .. }
                            if !public_url.is_empty() =>
                        {
                            Some(public_url.clone())
                        }
                        RemoteTunnelState::Reconnecting {
                            public_url: Some(url),
                            ..
                        } if !url.is_empty() => Some(url.clone()),
                        _ => None,
                    };
                    let Some(public_url) = public_url else {
                        set_settings_notice(view, t(lang, StrKey::RuntimeTunnelUrlNotReady));
                        return;
                    };
                    let active_pw = view.local_config.remote.password.clone();
                    if active_pw.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return;
                    }
                    let has_unsaved_draft = matches!(
                        &view.active_modal,
                        ActiveModal::Settings { fields, .. }
                            if fields.remote_password.text != active_pw
                    );
                    let formatted = format_remote_url_with_token(&public_url, &active_pw);
                    actions.push(ClientAction::CopyClipboard(formatted));
                    if has_unsaved_draft {
                        set_settings_notice(
                            view,
                            t(lang, StrKey::RuntimeCopiedPublicUrlUnsaved),
                        );
                    } else {
                        set_settings_notice(view, t(lang, StrKey::RuntimeCopiedPublicUrl));
                    }
                }
            }
            ModalAction::CopyRemoteToken => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    let active_pw = view.local_config.remote.password.clone();
                    if active_pw.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return;
                    }
                    let has_unsaved_draft = matches!(
                        &view.active_modal,
                        ActiveModal::Settings { fields, .. }
                            if fields.remote_password.text != active_pw
                    );
                    actions.push(ClientAction::CopyClipboard(active_pw));
                    if has_unsaved_draft {
                        set_settings_notice(
                            view,
                            t(lang, StrKey::RuntimeCopiedTokenUnsaved),
                        );
                    } else {
                        set_settings_notice(view, t(lang, StrKey::RuntimeCopiedToken));
                    }
                }
            }
            ModalAction::CopyFixedUrl => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    let active_pw = view.local_config.remote.password.clone();
                    if active_pw.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return;
                    }
                    let state_dir = view.state_dir();
                    match load_or_create_fixed_url_identity(state_dir) {
                        Ok(identity) => {
                            let url = build_livecodes_fixed_url(&identity);
                            actions.push(ClientAction::CopyClipboard(url));
                            set_settings_notice(view, t(lang, StrKey::RuntimeCopiedFixedUrl));
                        }
                        Err(e) => {
                            let err_str = e.to_string();
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeFixedUrlError,
                                    &[("detail", err_str.as_str())],
                                ),
                            );
                        }
                    }
                }
            }
            ModalAction::RegenerateRemotePassword => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    match generate_remote_password() {
                        Ok(new_pw) => {
                            let patches = [ConfigPatch::RemotePassword(new_pw.clone())];
                            if self.persist_and_apply_config_patches(view, &patches, actions) {
                                if let ActiveModal::Settings { fields, .. } = &mut view.active_modal
                                {
                                    fields.remote_password.set_text(&new_pw);
                                }
                                set_settings_notice(
                                    view,
                                    t(lang, StrKey::RuntimeRegeneratedPassword),
                                );
                            }
                        }
                        Err(e) => {
                            let err_str = e.to_string();
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeFailedGeneratePassword,
                                    &[("detail", err_str.as_str())],
                                ),
                            );
                        }
                    }
                }
            }
            ModalAction::RetryRemoteTunnel => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if let Ok(f) = WireFrame::client_control(&ClientControl::RetryRemoteTunnel) {
                        outbound.push(f);
                    }
                    set_settings_notice(view, t(lang, StrKey::RuntimeRetryingTunnel));
                }
            }
            ModalAction::CopyTunnelLog => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.remote_tunnel_logs.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeNoTunnelLogs));
                    } else {
                        let formatted = view
                            .remote_tunnel_logs
                            .iter()
                            .map(format_tunnel_log_entry)
                            .collect::<Vec<_>>()
                            .join("\n");
                        let count_str = view.remote_tunnel_logs.len().to_string();
                        actions.push(ClientAction::CopyClipboard(formatted));
                        set_settings_notice(
                            view,
                            tf(
                                lang,
                                StrKey::RuntimeCopiedTunnelLogs,
                                &[("count", count_str.as_str())],
                            ),
                        );
                    }
                }
            }
            ModalAction::FitRemotePty => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                outbound.extend(view.manual_fit(view_px, cell_px));
            }
            ModalAction::OpenConfigFile => {
                actions.push(ClientAction::OpenConfigFile(self.config_path.clone()));
            }
            ModalAction::RequestStopServer => {
                if !view.is_remote
                    && let ActiveModal::Settings {
                        confirm_stop_server,
                        ..
                    } = &mut view.active_modal
                {
                    *confirm_stop_server = true;
                    view.mark_dirty();
                }
            }
            ModalAction::ConfirmStopServer => {
                if !view.is_remote {
                    let mut eff = ViewEffects::default();
                    view.replace_active_modal(ActiveModal::None, &mut eff);
                    actions.extend(eff.actions);
                    *trigger_shutdown = true;
                }
            }
            ModalAction::CancelStopServer => {
                if let ActiveModal::Settings {
                    confirm_stop_server,
                    ..
                } = &mut view.active_modal
                {
                    *confirm_stop_server = false;
                    view.mark_dirty();
                }
            }
            ModalAction::SetSearchTemplatePreset(tpl) => {
                if let ActiveModal::Settings { fields, .. } = &mut view.active_modal {
                    fields.content_search_url_template.set_text(&tpl);
                }
                self.persist_and_apply_config_patch(view, ConfigPatch::SearchUrlTemplate(tpl), actions);
            }
            ModalAction::SetUrlClickMode(mode) => {
                self.persist_and_apply_config_patch(view, ConfigPatch::UrlClickMode(mode), actions);
            }
            ModalAction::SaveSettings => {
                self.commit_settings_fields(view, outbound, actions);
            }
            ModalAction::ThemeBrowserFocusSearch => {
                if let ActiveModal::ThemeBrowser { search_focused, .. } = &mut view.active_modal {
                    *search_focused = true;
                    view.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSetFilter(f) => {
                if let ActiveModal::ThemeBrowser {
                    filter, scroll_y, ..
                } = &mut view.active_modal
                {
                    *filter = f;
                    *scroll_y = 0.0;
                    view.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserShowMore => {
                if let ActiveModal::ThemeBrowser { show_more, .. } = &mut view.active_modal {
                    *show_more = true;
                    view.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSelectPreview(name) => {
                let spec_opt = if let ActiveModal::ThemeBrowser {
                    preview_theme,
                    search_focused,
                    ..
                } = &mut view.active_modal
                {
                    *search_focused = false;
                    let chosen = name.trim().to_string();
                    *preview_theme = chosen.clone();
                    Some(chosen)
                } else {
                    None
                };
                if let Some(spec) = spec_opt {
                    view.preview_theme_spec(&spec);
                }
            }
            ModalAction::ThemeBrowserConfirm => {
                let chosen = if let ActiveModal::ThemeBrowser { preview_theme, .. } =
                    &view.active_modal
                {
                    Some(preview_theme.clone())
                } else {
                    None
                };
                view.active_modal = ActiveModal::None;
                if let Some(spec) = chosen {
                    self.persist_and_apply_config_patch(view, ConfigPatch::Theme(spec), actions);
                } else {
                    view.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserCancel => {
                self.dismiss_modal_if_allowed(view, true, actions);
            }
            ModalAction::FontBrowserFocusSearch => {
                if let ActiveModal::FontBrowser { search_focused, .. } = &mut view.active_modal {
                    *search_focused = true;
                    view.mark_dirty();
                }
            }
            ModalAction::FontBrowserSelectPreview(font_name) => {
                // Click-only live preview: emit SetFontPreview / SetUiFontPreview, NEVER ResizeTab!
                let target_opt = if let ActiveModal::FontBrowser {
                    target,
                    preview_font,
                    search_focused,
                    ..
                } = &mut view.active_modal
                {
                    *search_focused = false;
                    *preview_font = font_name.clone();
                    Some(*target)
                } else {
                    None
                };
                match target_opt {
                    Some(FontBrowserTarget::Terminal) => {
                        view.font_preview = Some(font_name.clone());
                        view.mark_dirty();
                        actions.push(ClientAction::SetFontPreview(Some(font_name)));
                    }
                    Some(FontBrowserTarget::Ui) => {
                        view.ui_font_preview = Some(font_name.clone());
                        view.mark_dirty();
                        actions.push(ClientAction::SetUiFontPreview(Some(font_name)));
                    }
                    None => {}
                }
            }
            ModalAction::FontBrowserConfirm => {
                let chosen = if let ActiveModal::FontBrowser {
                    target,
                    preview_font,
                    ..
                } = &view.active_modal
                {
                    Some((*target, preview_font.clone()))
                } else {
                    None
                };
                view.active_modal = ActiveModal::None;
                match chosen {
                    Some((FontBrowserTarget::Terminal, font)) => {
                        view.font_preview = None;
                        actions.push(ClientAction::SetFontPreview(None));
                        self.persist_and_apply_config_patch(
                            view,
                            ConfigPatch::FontFamily(font),
                            actions,
                        );
                    }
                    Some((FontBrowserTarget::Ui, font)) => {
                        view.ui_font_preview = None;
                        actions.push(ClientAction::SetUiFontPreview(None));
                        self.persist_and_apply_config_patch(
                            view,
                            ConfigPatch::UiFontFamily(font),
                            actions,
                        );
                    }
                    None => {
                        view.mark_dirty();
                    }
                }
            }
            ModalAction::FontBrowserCancel => {
                self.dismiss_modal_if_allowed(view, true, actions);
            }
            ModalAction::WorkspaceRenameFocusField => {}
            ModalAction::WorkspaceRenameConfirm => {
                let submitted = if let ActiveModal::WorkspaceRename {
                    workspace_id,
                    field,
                } = &view.active_modal
                {
                    let trimmed = field.text.trim();
                    let name = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                    Some((workspace_id.clone(), name))
                } else {
                    None
                };
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                if let Some((workspace_id, name)) = submitted
                    && let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                        workspace_id,
                        name: Some(name),
                        color: None,
                        icon: None,
                    })
                {
                    outbound.push(f);
                }
            }
            ModalAction::WorkspaceRenameCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::WorkspaceIconPickerSelect(ws_id, icon_id) => {
                outbound.extend(view.select_workspace_icon(ws_id, &icon_id));
            }
            ModalAction::WorkspaceIconPickerCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::DeleteWorkspaceConfirm(ws_id) => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                if let Ok(f) =
                    WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                {
                    outbound.push(f);
                }
            }
            ModalAction::DeleteWorkspaceCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::QuitKeepServerConfirm => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                actions.push(ClientAction::QuitGuiOnly);
            }
            ModalAction::QuitAndStopServerConfirm => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                if view.is_remote {
                    actions.push(ClientAction::QuitGuiOnly);
                } else {
                    *trigger_shutdown = true;
                }
            }
            ModalAction::QuitCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::QuitStopServerConfirm => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                if !view.is_remote {
                    *trigger_shutdown = true;
                }
            }
            ModalAction::QuitStopServerCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::ToggleHistoryEncryptScrollback => {
                let next = !view.effective_config().history.encrypt_scrollback;
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::HistoryEncryptScrollback(next),
                    outbound,
                    actions,
                );
            }
            // Track 1: SSH Quick Connect Settings CRUD
            ModalAction::SaveSshHost => {
                self.save_ssh_host_from_modal(view, outbound, actions);
            }
            ModalAction::CancelEditSshHost => {
                let lang = view.resolved_language();
                if let ActiveModal::Settings {
                    fields,
                    save_feedback,
                    ..
                } = &mut view.active_modal
                {
                    fields.reset_ssh_form(lang);
                    *save_feedback = None;
                    view.mark_dirty();
                }
            }
            ModalAction::EditSshHost(idx) => {
                if let Some(host) = view.effective_ssh_hosts().get(idx).cloned()
                    && let ActiveModal::Settings {
                        fields,
                        scroll_y,
                        save_feedback,
                        ..
                    } = &mut view.active_modal
                {
                    fields.ssh_host_title.set_text(&host.title);
                    fields.ssh_host_title.set_error(None);
                    fields.ssh_host_command.set_text(&host.command);
                    fields.ssh_host_command.set_error(None);
                    fields.editing_ssh_index = Some(idx);
                    fields.focused = Some(SettingsFieldId::SshHostTitle);
                    *scroll_y = 0.0;
                    *save_feedback = None;
                    view.mark_dirty();
                }
            }
            ModalAction::DeleteSshHost(idx) => {
                let lang = view.resolved_language();
                let current_hosts = view.effective_ssh_hosts();
                if idx < current_hosts.len() {
                    let mut next_hosts = current_hosts.to_vec();
                    next_hosts.remove(idx);
                    if self.persist_and_apply_config_patch_routed(
                        view,
                        ConfigPatch::SshHosts(next_hosts),
                        outbound,
                        actions,
                    ) {
                        if let ActiveModal::Settings { fields, .. } = &mut view.active_modal
                            && let Some(edit_idx) = fields.editing_ssh_index
                        {
                            if edit_idx == idx {
                                fields.reset_ssh_form(lang);
                            } else if edit_idx > idx {
                                fields.editing_ssh_index = Some(edit_idx - 1);
                            }
                        }
                        set_settings_notice(view, t(lang, StrKey::SettingsSshDeletedNotice));
                    }
                }
            }
            // Track 2: Notifications & Task Detection
            ModalAction::SetAgentNotificationPolicy(policy) => {
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::AgentNotificationPolicy(policy),
                    outbound,
                    actions,
                );
            }
            ModalAction::SetTaskNotificationPolicy(policy) => {
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::TaskNotificationPolicy(policy),
                    outbound,
                    actions,
                );
            }
            ModalAction::ToggleIncludePromptSummary => {
                let next = !view.effective_config().notifications.include_prompt_summary;
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::IncludePromptSummary(next),
                    outbound,
                    actions,
                );
            }
            ModalAction::ToggleTaskDetectionEnabled => {
                let next = !view.effective_config().tasks.enabled;
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::TaskDetectionEnabled(next),
                    outbound,
                    actions,
                );
            }
            ModalAction::ToggleTaskFamily(family) => {
                let next = !view.effective_config().tasks.is_family_enabled(family);
                self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::TaskFamilyEnabled(family, next),
                    outbound,
                    actions,
                );
            }
            // Track 4 + #23: Accidental Close Guard
            ModalAction::CloseTabConfirm(tab_id) => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
                if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
                    outbound.push(f);
                }
                view.mark_dirty();
            }
            ModalAction::CloseTabCancel => {
                let mut eff = ViewEffects::default();
                view.replace_active_modal(ActiveModal::None, &mut eff);
                actions.extend(eff.actions);
            }
            ModalAction::SetConfirmCloseTabMode(mode) => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::ConfirmCloseTab(mode),
                    actions,
                );
            }
            // Track 6: Power, Cursor & Smooth Scroll
            ModalAction::SetCursorStyle(style) => {
                self.persist_and_apply_config_patch(view, ConfigPatch::CursorStyle(style), actions);
            }
            ModalAction::SetCursorBlink(mode) => {
                self.persist_and_apply_config_patch(view, ConfigPatch::CursorBlink(mode), actions);
            }
            ModalAction::ToggleSmoothScroll => {
                let next = !view.local_config.smooth_scroll;
                self.persist_and_apply_config_patch(view, ConfigPatch::SmoothScroll(next), actions);
            }
            ModalAction::SetPowerSavingMode(mode) => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::PowerSavingMode(mode),
                    actions,
                );
            }
        }
    }

    fn request_close_tab(
        &self,
        view: &mut WindowSessionView,
        tab_id: TabId,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) {
        if let Some(meta) = view.tabs.get(&tab_id)
            && let Some(guard) = tab_close_guard_info(meta, view.local_config.confirm_close_tab)
        {
            let tab_title = meta.display_title().to_string();
            let mut eff = ViewEffects::default();
            view.replace_active_modal(
                ActiveModal::ConfirmCloseTab {
                    tab_id,
                    tab_title,
                    guard,
                },
                &mut eff,
            );
            actions.extend(eff.actions);
            return;
        }
        if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
            outbound.push(f);
        }
    }

    fn save_ssh_host_from_modal(
        &self,
        view: &mut WindowSessionView,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        let lang = view.resolved_language();
        let (title_raw, cmd_raw, edit_idx) =
            if let ActiveModal::Settings { fields, .. } = &view.active_modal {
                (
                    fields.ssh_host_title.text.clone(),
                    fields.ssh_host_command.text.clone(),
                    fields.editing_ssh_index,
                )
            } else {
                return false;
            };
        match validate_and_normalize_ssh_host(&title_raw, &cmd_raw) {
            Ok(host) => {
                let mut next_hosts = view.effective_ssh_hosts().to_vec();
                if let Some(idx) = edit_idx
                    && idx < next_hosts.len()
                {
                    next_hosts[idx] = host;
                } else {
                    next_hosts.push(host);
                }
                if self.persist_and_apply_config_patch_routed(
                    view,
                    ConfigPatch::SshHosts(next_hosts),
                    outbound,
                    actions,
                ) {
                    if let ActiveModal::Settings { fields, .. } = &mut view.active_modal {
                        fields.reset_ssh_form(lang);
                    }
                    set_settings_notice(view, t(lang, StrKey::SettingsSshSavedNotice));
                    true
                } else {
                    false
                }
            }
            Err(err) => {
                let msg = match err {
                    SshHostValidationError::Empty => t(lang, StrKey::SettingsSshValidationEmpty),
                    SshHostValidationError::InvalidChars => {
                        t(lang, StrKey::SettingsSshValidationInvalidChars)
                    }
                    SshHostValidationError::TooLong => {
                        t(lang, StrKey::SettingsSshValidationTooLong)
                    }
                };
                if let ActiveModal::Settings {
                    fields,
                    save_feedback,
                    ..
                } = &mut view.active_modal
                {
                    if title_raw.trim().is_empty() {
                        fields.ssh_host_title.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_title.set_error(None);
                    }
                    if cmd_raw.trim().is_empty() {
                        fields.ssh_host_command.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_command.set_error(None);
                    }
                    *save_feedback = Some(msg.to_string());
                }
                view.mark_dirty();
                false
            }
        }
    }

    fn commit_settings_fields(
        &self,
        view: &mut WindowSessionView,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) {
        let is_remote = view.is_remote;
        let lang = view.resolved_language();
        let current_cfg = view.effective_config();

        // When on Settings -> SSH, skip an all-empty SSH draft cleanly; otherwise validate
        // and include the SSH host update atomically alongside any other settings patches.
        let mut ssh_patch: Option<ConfigPatch> = None;
        let mut reset_ssh_after = false;
        if let ActiveModal::Settings {
            category: SettingsCategory::Ssh,
            fields,
            save_feedback,
            ..
        } = &mut view.active_modal
        {
            let title_non_empty = !fields.ssh_host_title.text.trim().is_empty();
            let cmd_non_empty = !fields.ssh_host_command.text.trim().is_empty();
            if title_non_empty || cmd_non_empty {
                match validate_and_normalize_ssh_host(
                    &fields.ssh_host_title.text,
                    &fields.ssh_host_command.text,
                ) {
                    Ok(host) => {
                        let mut next_hosts = current_cfg.ssh_hosts.clone();
                        if let Some(idx) = fields.editing_ssh_index
                            && idx < next_hosts.len()
                        {
                            next_hosts[idx] = host;
                        } else {
                            next_hosts.push(host);
                        }
                        fields.ssh_host_title.set_error(None);
                        fields.ssh_host_command.set_error(None);
                        ssh_patch = Some(ConfigPatch::SshHosts(next_hosts));
                        reset_ssh_after = true;
                    }
                    Err(err) => {
                        let msg = match err {
                            SshHostValidationError::Empty => {
                                t(lang, StrKey::SettingsSshValidationEmpty)
                            }
                            SshHostValidationError::InvalidChars => {
                                t(lang, StrKey::SettingsSshValidationInvalidChars)
                            }
                            SshHostValidationError::TooLong => {
                                t(lang, StrKey::SettingsSshValidationTooLong)
                            }
                        };
                        if !title_non_empty {
                            fields.ssh_host_title.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_title.set_error(None);
                        }
                        if !cmd_non_empty {
                            fields.ssh_host_command.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_command.set_error(None);
                        }
                        *save_feedback = Some(msg.to_string());
                        view.mark_dirty();
                        return;
                    }
                }
            } else {
                fields.ssh_host_title.set_error(None);
                fields.ssh_host_command.set_error(None);
            }
        }

        let validation = if let ActiveModal::Settings {
            fields,
            save_feedback,
            ..
        } = &mut view.active_modal
        {
            // When Remote Access is active and the user cleared the password field and clicked
            // Save, atomically generate a fresh 32-char password immediately so we avoid a
            // double-write race with the server and keep the focused input synchronized.
            let mut auto_pw_notice = false;
            if !is_remote && current_cfg.remote.enabled && fields.remote_password.text.is_empty() {
                match generate_remote_password() {
                    Ok(generated) => {
                        fields.remote_password.set_text(&generated);
                        auto_pw_notice = true;
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        *save_feedback = Some(tf(
                            lang,
                            StrKey::RuntimeFailedGeneratePassword,
                            &[("detail", detail.as_str())],
                        ));
                        view.mark_dirty();
                        return;
                    }
                }
            }
            match fields.validate_and_collect_patches(&current_cfg, is_remote) {
                Ok(mut patches) => {
                    if let Some(sp) = ssh_patch {
                        patches.push(sp);
                    }
                    *save_feedback = Some(if auto_pw_notice {
                        t(lang, StrKey::RuntimeSavedGeneratedPw).to_string()
                    } else if reset_ssh_after {
                        t(lang, StrKey::SettingsSshSavedNotice).to_string()
                    } else {
                        t(lang, StrKey::CommonSaved).to_string()
                    });
                    Ok(patches)
                }
                Err(err) => {
                    *save_feedback = Some(tf(
                        lang,
                        StrKey::CommonErrorWithDetail,
                        &[("detail", err.as_str())],
                    ));
                    Err(err)
                }
            }
        } else {
            return;
        };

        match validation {
            Ok(patches) => {
                if self.persist_and_apply_config_patches_routed(view, &patches, outbound, actions)
                    && reset_ssh_after
                    && let ActiveModal::Settings { fields, .. } = &mut view.active_modal
                {
                    fields.reset_ssh_form(lang);
                }
            }
            Err(_) => {
                view.mark_dirty();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_popover_action(
        &self,
        view: &mut WindowSessionView,
        action: PopoverAction,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
        trigger_shutdown: &mut bool,
    ) {
        match action {
            PopoverAction::SelectWorkspace(ws_id) => {
                outbound.extend(view.select_workspace(ws_id, view_px, cell_px));
            }
            PopoverAction::CreateWorkspace => {
                // Keep the workspace dropdown menu open so the newly created workspace appears in place.
                view.pending_delete_workspace = None;
                view.icon_picker_workspace = None;
                let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
                let used_icons: Vec<&str> =
                    view.workspaces.iter().map(|w| w.icon.as_str()).collect();
                let icon = pick_random_workspace_icon_id(&used_icons).to_string();
                if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
                    name: None,
                    color: WORKSPACE_COLOR_CYCLE[0].to_string(),
                    icon,
                    cwd: None,
                    cols: Some(target.cols),
                    rows: Some(target.rows),
                    cell_w_px: Some(cell_px.0.round().max(1.0) as u32),
                    cell_h_px: Some(cell_px.1.round().max(1.0) as u32),
                    custom_title: None,
                    initial_command: None,
                }) {
                    outbound.push(f);
                }
                view.mark_dirty();
            }
            PopoverAction::RenameWorkspace(ws_id) => {
                actions.extend(view.open_workspace_rename(ws_id).actions);
            }
            PopoverAction::CycleWorkspaceColor(ws_id) => {
                if let Some(ws) = view.workspaces.iter().find(|w| w.id == ws_id) {
                    let cur_idx = WORKSPACE_COLOR_CYCLE
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(&ws.color))
                        .unwrap_or(0);
                    let next_color =
                        WORKSPACE_COLOR_CYCLE[(cur_idx + 1) % WORKSPACE_COLOR_CYCLE.len()];
                    if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                        workspace_id: ws_id,
                        name: None,
                        color: Some(next_color.to_string()),
                        icon: None,
                    }) {
                        outbound.push(f);
                    }
                }
                view.mark_dirty();
            }
            PopoverAction::ToggleWorkspaceIconPicker(ws_id) => {
                actions.extend(view.open_workspace_icon_picker(ws_id).actions);
            }
            PopoverAction::SelectWorkspaceIcon(ws_id, icon_id) => {
                outbound.extend(view.select_workspace_icon(ws_id, &icon_id));
            }
            PopoverAction::DeleteWorkspaceRequest(ws_id) => {
                actions.extend(view.open_delete_workspace_prompt(ws_id).actions);
            }
            PopoverAction::DeleteWorkspaceConfirm(ws_id) => {
                view.pending_delete_workspace = None;
                view.icon_picker_workspace = None;
                view.active_popover = PopoverKind::None;
                if let Ok(f) =
                    WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                {
                    outbound.push(f);
                }
                view.mark_dirty();
            }
            PopoverAction::DeleteWorkspaceCancel => {
                view.pending_delete_workspace = None;
                view.mark_dirty();
            }
            PopoverAction::SelectTheme(name) => {
                self.persist_and_apply_config_patch(view, ConfigPatch::Theme(name), actions);
            }
            PopoverAction::PrevTheme => {
                if !view.available_themes.is_empty() {
                    let cur = view
                        .available_themes
                        .iter()
                        .position(|t| t == &view.resolved_theme.name)
                        .unwrap_or(0);
                    let next = if cur == 0 {
                        view.available_themes.len() - 1
                    } else {
                        cur - 1
                    };
                    let name = view.available_themes[next].clone();
                    self.persist_and_apply_config_patch(view, ConfigPatch::Theme(name), actions);
                }
            }
            PopoverAction::NextTheme => {
                if !view.available_themes.is_empty() {
                    let cur = view
                        .available_themes
                        .iter()
                        .position(|t| t == &view.resolved_theme.name)
                        .unwrap_or(0);
                    let next = (cur + 1) % view.available_themes.len();
                    let name = view.available_themes[next].clone();
                    self.persist_and_apply_config_patch(view, ConfigPatch::Theme(name), actions);
                }
            }
            PopoverAction::FontSizeDecrease => {
                let next = (view.local_config.font_size - 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
            }
            PopoverAction::FontSizeIncrease => {
                let next = (view.local_config.font_size + 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
            }
            PopoverAction::FontSizeReset => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::FontSize(DEFAULT_FONT_SIZE),
                    actions,
                );
            }
            PopoverAction::OpacityDecrease => {
                let raw = (view.local_config.opacity - 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.persist_and_apply_config_patch(view, ConfigPatch::Opacity(next), actions);
            }
            PopoverAction::OpacityIncrease => {
                let raw = (view.local_config.opacity + 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.persist_and_apply_config_patch(view, ConfigPatch::Opacity(next), actions);
            }
            PopoverAction::ToggleRemoteServer => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.local_config.remote.enabled {
                        self.persist_and_apply_config_patch(
                            view,
                            ConfigPatch::RemoteEnabled(false),
                            actions,
                        );
                    } else {
                        let current_pw = view.local_config.remote.password.clone();
                        if current_pw.is_empty() {
                            match generate_remote_password() {
                                Ok(new_pw) => {
                                    let patches = [
                                        ConfigPatch::RemotePassword(new_pw.clone()),
                                        ConfigPatch::RemoteEnabled(true),
                                    ];
                                    if self.persist_and_apply_config_patches(
                                        view, &patches, actions,
                                    ) {
                                        if let ActiveModal::Settings { fields, .. } =
                                            &mut view.active_modal
                                        {
                                            fields.remote_password.set_text(&new_pw);
                                        }
                                        set_settings_notice(
                                            view,
                                            t(lang, StrKey::RuntimeRemoteEnabledGeneratedPw),
                                        );
                                    }
                                }
                                Err(e) => {
                                    let err_str = e.to_string();
                                    set_settings_notice(
                                        view,
                                        tf(
                                            lang,
                                            StrKey::RuntimeFailedGeneratePassword,
                                            &[("detail", err_str.as_str())],
                                        ),
                                    );
                                }
                            }
                        } else if current_pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                            let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeRemotePasswordTooShort,
                                    &[("min", min_str.as_str())],
                                ),
                            );
                        } else {
                            self.persist_and_apply_config_patch(
                                view,
                                ConfigPatch::RemoteEnabled(true),
                                actions,
                            );
                        }
                    }
                }
            }
            PopoverAction::OpenConfigFile => {
                view.active_popover = PopoverKind::None;
                view.mark_dirty();
                actions.push(ClientAction::OpenConfigFile(self.config_path.clone()));
            }
            PopoverAction::StopServerRequest => {
                if !view.is_remote {
                    view.pending_stop_server_confirm = true;
                    view.mark_dirty();
                }
            }
            PopoverAction::StopServerConfirm => {
                if !view.is_remote {
                    view.pending_stop_server_confirm = false;
                    view.active_popover = PopoverKind::None;
                    view.mark_dirty();
                    *trigger_shutdown = true;
                }
            }
            PopoverAction::StopServerCancel => {
                view.pending_stop_server_confirm = false;
                view.mark_dirty();
            }
            PopoverAction::FitRemotePty => {
                view.active_popover = PopoverKind::None;
                outbound.extend(view.manual_fit(view_px, cell_px));
            }
            PopoverAction::ConnectSshHost(idx) => {
                view.active_popover = PopoverKind::None;
                view.new_tab_press = None;
                if let Some(host) = view.effective_ssh_hosts().get(idx).cloned() {
                    enqueue_create_tab_with_options(
                        view,
                        view_px,
                        cell_px,
                        Some(host.title),
                        Some(host.command),
                        outbound,
                    );
                }
                view.mark_dirty();
            }
            PopoverAction::OpenSshSettings => {
                view.active_popover = PopoverKind::None;
                view.new_tab_press = None;
                if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
                    outbound.push(f);
                }
                actions.extend(view.open_settings_category(SettingsCategory::Ssh).actions);
            }
        }
    }

    fn persist_and_apply_config_patch_routed(
        &self,
        view: &mut WindowSessionView,
        patch: ConfigPatch,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        self.persist_and_apply_config_patches_routed(view, &[patch], outbound, actions)
    }

    fn persist_and_apply_config_patches_routed(
        &self,
        view: &mut WindowSessionView,
        patches: &[ConfigPatch],
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        if !view.is_remote {
            return self.persist_and_apply_config_patches(view, patches, actions);
        }

        let mut local_patches = Vec::new();
        let mut remote_patches = Vec::new();
        for patch in patches {
            if let Some(rp) = RemoteHostConfigPatch::from_config_patch(patch) {
                remote_patches.push(rp);
            } else {
                local_patches.push(patch.clone());
            }
        }

        if !local_patches.is_empty()
            && !self.persist_and_apply_config_patches(view, &local_patches, actions)
        {
            return false;
        }

        if !remote_patches.is_empty() {
            let updated_scrollback = remote_patches
                .iter()
                .any(|p| matches!(p, RemoteHostConfigPatch::ScrollbackMaxBytes(_)));
            view.apply_remote_host_config_patches(&remote_patches);
            if updated_scrollback
                && let ActiveModal::Settings { fields, .. } = &mut view.active_modal
            {
                fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
            }
            if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateHostConfig {
                patches: remote_patches,
            }) {
                outbound.push(frame);
            }
        }
        true
    }

    fn persist_and_apply_config_patch(
        &self,
        view: &mut WindowSessionView,
        patch: ConfigPatch,
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        self.persist_and_apply_config_patches(view, &[patch], actions)
    }

    fn persist_and_apply_config_patches(
        &self,
        view: &mut WindowSessionView,
        patches: &[ConfigPatch],
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        if let Err(e) = update_config_in_place_batch(&self.config_path, &view.local_config, patches)
        {
            let lang = view.resolved_language();
            let err_str = e.to_string();
            let msg = tf(
                lang,
                StrKey::RuntimeConfigSaveFailed,
                &[("detail", err_str.as_str())],
            );
            view.status_message = Some(msg.clone());
            if let ActiveModal::Settings { save_feedback, .. } = &mut view.active_modal {
                *save_feedback = Some(msg);
            }
            view.mark_dirty();
            return false;
        }
        view.status_message = None;
        let mut cfg = view.local_config.clone();
        for patch in patches {
            apply_config_patch_in_memory(&mut cfg, patch.clone(), view.is_macos);
        }
        view.update_local_config(cfg.clone());
        if patches
            .iter()
            .any(|p| matches!(p, ConfigPatch::ScrollbackMaxBytes(_)))
            && let ActiveModal::Settings { fields, .. } = &mut view.active_modal
        {
            fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
        }
        actions.push(ClientAction::ConfigChanged(cfg));
        true
    }

    /// Returns `true` when an active modal text field or topbar inline tab rename
    /// owns text/IME/clipboard input.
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
        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            if view.is_recording_shortcut() {
                return (true, false);
            }
            if let Some(inline) = &mut view.inline_tab_rename {
                inline.field.commit_text(text);
                view.mark_dirty();
                return (true, view.dirty_gen() != before);
            }
            if let Some(field) = view.active_modal.focused_text_field_mut() {
                field.commit_text(text);
                view.mark_dirty();
                return (true, view.dirty_gen() != before);
            }
            if view.active_modal.is_open() || view.context_menu.is_some() {
                return (true, false);
            }
            (false, false)
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        consumed
    }

    /// Routes IME composition preedit text (`setMarkedText:`, `GCS_COMPSTR`).
    /// Returns `true` when consumed by an active text field or open modal (never leaking to PTY).
    pub fn handle_text_preedit(&self, preedit: &str) -> bool {
        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            if view.is_recording_shortcut() {
                return (true, false);
            }
            if let Some(inline) = &mut view.inline_tab_rename {
                inline.field.set_preedit(preedit);
                view.mark_dirty();
                return (true, view.dirty_gen() != before);
            }
            if let Some(field) = view.active_modal.focused_text_field_mut() {
                field.set_preedit(preedit);
                view.mark_dirty();
                return (true, view.dirty_gen() != before);
            }
            if view.active_modal.is_open() || view.context_menu.is_some() {
                return (true, false);
            }
            view.set_terminal_ime_active(!preedit.is_empty());
            (false, view.dirty_gen() != before)
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        consumed
    }

    /// Clears active IME preedit (`unmarkText:`, `WM_IME_ENDCOMPOSITION`) without mutating text.
    /// Returns `true` when handled by an active text field or open modal.
    pub fn clear_text_preedit(&self) -> bool {
        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            if let Some(inline) = &mut view.inline_tab_rename {
                if inline.field.clear_preedit() {
                    view.mark_dirty();
                }
                return (true, view.dirty_gen() != before);
            }
            if let Some(field) = view.active_modal.focused_text_field_mut() {
                if field.clear_preedit() {
                    view.mark_dirty();
                }
                return (true, view.dirty_gen() != before);
            }
            if view.active_modal.is_open() || view.context_menu.is_some() {
                return (true, false);
            }
            view.set_terminal_ime_active(false);
            (false, view.dirty_gen() != before)
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        consumed
    }

    /// Routes pasted clipboard text (`Cmd/Ctrl+V`, `pasteClipboard:`).
    /// Returns `true` when consumed by a focused text field or open modal (guaranteeing
    /// password/modal pastes NEVER leak bytes into the background PTY).
    pub fn handle_paste_text(&self, text: &str) -> bool {
        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            if view.is_recording_shortcut() {
                return (true, false);
            }
            if let Some(inline) = &mut view.inline_tab_rename {
                if inline.field.paste(text) {
                    view.mark_dirty();
                }
                return (true, view.dirty_gen() != before);
            }
            if let Some(field) = view.active_modal.focused_text_field_mut() {
                if field.paste(text) {
                    view.mark_dirty();
                }
                return (true, view.dirty_gen() != before);
            }
            if view.active_modal.is_open() || view.context_menu.is_some() {
                return (true, false);
            }
            (false, false)
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        consumed
    }

    /// Returns the selected text from either the focused UI text field (never exposing
    /// masked passwords) or the active terminal selection when no modal is open.
    pub fn handle_copy_request(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.is_recording_shortcut() {
            return None;
        }
        if let Some(inline) = &view.inline_tab_rename {
            return inline.field.copy();
        }
        if let Some(field) = view.active_modal.focused_text_field() {
            return field.copy();
        }
        if view.active_modal.is_open() {
            return None;
        }
        view.copy_selection()
    }

    /// Unified keyboard dispatcher for shortcut recording, inline tab rename, open modals,
    /// context menu navigation, popover dismissal, and all 24 configurable keybindings.
    ///
    /// Returns `true` when the key event was consumed by UI or a global shortcut (do NOT
    /// forward to terminal PTY); returns `false` when it should proceed to terminal encoding.
    pub fn handle_key_event(&self, mods: KeyMods, key: KeyCode, is_macos: bool) -> bool {
        let mut outbound = Vec::new();
        let mut new_actions = Vec::new();
        let mut trigger_shutdown = false;

        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            view.is_macos = is_macos;

            // 1. Shortcut recorder captures ALL keystrokes.
            if let ActiveModal::Settings {
                recording_action: Some(rec_action),
                ..
            } = view.active_modal
            {
                if key == KeyCode::Escape {
                    if let ActiveModal::Settings {
                        recording_action, ..
                    } = &mut view.active_modal
                    {
                        *recording_action = None;
                        view.mark_dirty();
                    }
                    return (true, view.dirty_gen() != before);
                }
                if (key == KeyCode::Backspace || key == KeyCode::Delete) && mods.is_empty() {
                    if let ActiveModal::Settings {
                        recording_action,
                        pending_conflict,
                        ..
                    } = &mut view.active_modal
                    {
                        *recording_action = None;
                        *pending_conflict = None;
                    }
                    self.persist_and_apply_config_patch(
                        view,
                        ConfigPatch::Keybinding(rec_action, None),
                        &mut new_actions,
                    );
                    return (true, view.dirty_gen() != before);
                }
                let candidate = KeyBinding::new(mods, key);
                if let Some(conflict) = view
                    .local_config
                    .keybindings
                    .find_conflict(rec_action, candidate)
                {
                    if let ActiveModal::Settings {
                        recording_action,
                        pending_conflict,
                        ..
                    } = &mut view.active_modal
                    {
                        *recording_action = None;
                        *pending_conflict = Some((rec_action, conflict, candidate));
                        view.mark_dirty();
                    }
                } else {
                    if let ActiveModal::Settings {
                        recording_action,
                        pending_conflict,
                        ..
                    } = &mut view.active_modal
                    {
                        *recording_action = None;
                        *pending_conflict = None;
                    }
                    self.persist_and_apply_config_patch(
                        view,
                        ConfigPatch::Keybinding(rec_action, Some(candidate)),
                        &mut new_actions,
                    );
                }
                return (true, view.dirty_gen() != before);
            }

            // 2. Inline topbar tab rename captures ALL keystrokes.
            if view.inline_tab_rename.is_some() {
                let res = view
                    .inline_tab_rename
                    .as_mut()
                    .expect("checked some")
                    .field
                    .handle_key(mods, key, is_macos);
                match res {
                    TextFieldKeyResult::Submit => {
                        if let Some(inline) = view.inline_tab_rename.take() {
                            let trimmed = inline.field.text.trim();
                            let custom_title = if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed.to_string())
                            };
                            if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
                                tab_id: inline.tab_id,
                                custom_title,
                            }) {
                                outbound.push(f);
                            }
                            view.mark_dirty();
                        }
                    }
                    TextFieldKeyResult::Cancel => {
                        view.inline_tab_rename = None;
                        view.mark_dirty();
                    }
                    TextFieldKeyResult::Copy(text) => {
                        new_actions.push(ClientAction::CopyClipboard(text));
                        view.mark_dirty();
                    }
                    TextFieldKeyResult::Handled => {
                        view.mark_dirty();
                    }
                    TextFieldKeyResult::RequestPaste | TextFieldKeyResult::Ignored => {}
                }
                return (true, view.dirty_gen() != before);
            }

            // 3. Open foreground modal captures ALL keystrokes (never leaks to PTY), while
            //    still allowing configured QuitGui / QuitStopServer chords (e.g. Cmd+Q) when
            //    not recording a shortcut or already inside a quit confirmation modal.
            if view.active_modal.is_open() {
                if !matches!(
                    view.active_modal,
                    ActiveModal::Settings {
                        recording_action: Some(_),
                        ..
                    } | ActiveModal::ConfirmQuit { .. }
                        | ActiveModal::ConfirmQuitStopServer
                ) {
                    match view.local_config.keybindings.match_binding(mods, key) {
                        Some(KeyActionId::QuitGui) => {
                            new_actions.extend(view.open_quit_confirm_at(Instant::now()).actions);
                            return (true, view.dirty_gen() != before);
                        }
                        Some(KeyActionId::QuitStopServer) => {
                            if view.is_remote {
                                new_actions.push(ClientAction::QuitGuiOnly);
                            } else {
                                new_actions.extend(view.open_quit_stop_server_confirm().actions);
                            }
                            return (true, view.dirty_gen() != before);
                        }
                        Some(KeyActionId::CloseTab) => {
                            if let ActiveModal::ConfirmCloseTab { tab_id, .. } = &view.active_modal
                            {
                                let tid = tab_id.clone();
                                let (view_px, cell_px) = view.last_viewport_metrics();
                                self.apply_modal_action(
                                    view,
                                    ModalAction::CloseTabConfirm(tid),
                                    view_px,
                                    cell_px,
                                    &mut outbound,
                                    &mut new_actions,
                                    &mut trigger_shutdown,
                                );
                                return (true, view.dirty_gen() != before);
                            }
                        }
                        _ => {}
                    }
                }
                self.handle_modal_key(
                    view,
                    mods,
                    key,
                    is_macos,
                    &mut outbound,
                    &mut new_actions,
                    &mut trigger_shutdown,
                );
                return (true, view.dirty_gen() != before);
            }

            // 4. Open context menu (terminal selection or topbar tab).
            if view.context_menu.is_some() {
                let menu_kind = view
                    .context_menu
                    .as_ref()
                    .map(|m| m.kind.clone())
                    .unwrap_or_default();
                match menu_kind {
                    ContextMenuKind::Selection => match key {
                        KeyCode::Escape => {
                            view.context_menu = None;
                            view.mark_dirty();
                        }
                        KeyCode::ArrowUp | KeyCode::ArrowDown => {
                            if let Some(menu) = &mut view.context_menu {
                                menu.hovered_idx = match menu.hovered_idx {
                                    Some(0) => Some(1),
                                    _ => Some(0),
                                };
                                view.mark_dirty();
                            }
                        }
                        KeyCode::Enter => {
                            let idx = view
                                .context_menu
                                .as_ref()
                                .and_then(|m| m.hovered_idx)
                                .unwrap_or(0);
                            let menu = view.context_menu.take().expect("checked some");
                            if idx == 0 {
                                if !menu.selected_text.is_empty() {
                                    new_actions.push(ClientAction::CopyClipboard(menu.selected_text));
                                }
                            } else if let Some(url) = build_search_url(
                                &view.local_config.content.search_url_template,
                                &menu.selected_text,
                            ) {
                                new_actions.push(ClientAction::OpenExternalUrl(url));
                            } else {
                                let lang = view.resolved_language();
                                let mut eff = ViewEffects::default();
                                view.replace_active_modal(
                                    ActiveModal::Notice {
                                        title: t(lang, StrKey::RuntimeInvalidSearchUrlTitle)
                                            .to_string(),
                                        message: t(lang, StrKey::RuntimeInvalidSearchUrlShortBody)
                                            .to_string(),
                                    },
                                    &mut eff,
                                );
                                new_actions.extend(eff.actions);
                            }
                            view.mark_dirty();
                        }
                        _ => {
                            view.context_menu = None;
                            view.mark_dirty();
                        }
                    },
                    ContextMenuKind::Tab {
                        tab_id,
                        source_workspace_id,
                    } => {
                        let enabled_ws_indices: Vec<usize> = view
                            .workspaces
                            .iter()
                            .enumerate()
                            .filter_map(|(i, ws)| {
                                if ws.id != source_workspace_id {
                                    Some(i)
                                } else {
                                    None
                                }
                            })
                            .collect();
                        match key {
                            KeyCode::Escape => {
                                view.context_menu = None;
                                view.mark_dirty();
                            }
                            KeyCode::ArrowUp | KeyCode::ArrowDown => {
                                let step: isize = if key == KeyCode::ArrowDown { 1 } else { -1 };
                                if let Some(menu) = &mut view.context_menu {
                                    if menu.submenu_open && menu.submenu_hovered_idx.is_some() {
                                        if !enabled_ws_indices.is_empty() {
                                            let cur_pos = menu
                                                .submenu_hovered_idx
                                                .and_then(|idx| {
                                                    enabled_ws_indices
                                                        .iter()
                                                        .position(|&e| e == idx)
                                                })
                                                .unwrap_or(0);
                                            let len = enabled_ws_indices.len() as isize;
                                            let next_pos =
                                                ((cur_pos as isize + step).rem_euclid(len))
                                                    as usize;
                                            menu.submenu_hovered_idx =
                                                Some(enabled_ws_indices[next_pos]);
                                        }
                                    } else {
                                        let next = match menu.hovered_idx {
                                            Some(i) => {
                                                ((i as isize + step).rem_euclid(3)) as usize
                                            }
                                            None => {
                                                if step > 0 {
                                                    0
                                                } else {
                                                    2
                                                }
                                            }
                                        };
                                        menu.hovered_idx = Some(next);
                                        if next != 2 {
                                            menu.submenu_open = false;
                                            menu.submenu_hovered_idx = None;
                                        }
                                    }
                                    view.mark_dirty();
                                }
                            }
                            KeyCode::ArrowRight => {
                                if let Some(menu) = &mut view.context_menu {
                                    menu.hovered_idx = Some(2);
                                    menu.submenu_open = true;
                                    menu.submenu_hovered_idx = enabled_ws_indices.first().copied();
                                    view.mark_dirty();
                                }
                            }
                            KeyCode::ArrowLeft => {
                                if let Some(menu) = &mut view.context_menu
                                    && menu.submenu_open
                                {
                                    menu.submenu_open = false;
                                    menu.submenu_hovered_idx = None;
                                    menu.hovered_idx = Some(2);
                                    view.mark_dirty();
                                }
                            }
                            KeyCode::Enter => {
                                let sub_choice = view
                                    .context_menu
                                    .as_ref()
                                    .filter(|m| m.submenu_open)
                                    .and_then(|m| m.submenu_hovered_idx);
                                let main_idx = view
                                    .context_menu
                                    .as_ref()
                                    .and_then(|m| m.hovered_idx)
                                    .unwrap_or(0);
                                if let Some(ws_idx) = sub_choice {
                                    view.context_menu = None;
                                    if let Some(ws) = view.workspaces.get(ws_idx)
                                        && ws.id != source_workspace_id
                                        && let Ok(f) = WireFrame::client_control(
                                            &ClientControl::MoveTabToWorkspace {
                                                tab_id,
                                                target_workspace_id: ws.id.clone(),
                                            },
                                        )
                                    {
                                        outbound.push(f);
                                    }
                                    view.mark_dirty();
                                } else if main_idx == 2 {
                                    if let Some(menu) = &mut view.context_menu {
                                        menu.submenu_open = true;
                                        menu.submenu_hovered_idx =
                                            enabled_ws_indices.first().copied();
                                        view.mark_dirty();
                                    }
                                } else {
                                    view.context_menu = None;
                                    let (view_px, cell_px) = view.last_viewport_metrics();
                                    if main_idx == 0 {
                                        enqueue_create_tab_from_source(
                                            view,
                                            Some(tab_id),
                                            view_px,
                                            cell_px,
                                            None,
                                            None,
                                            &mut outbound,
                                        );
                                    } else {
                                        let _ = view.begin_inline_tab_rename(&tab_id);
                                    }
                                    view.mark_dirty();
                                }
                            }
                            _ => {
                                view.context_menu = None;
                                view.mark_dirty();
                            }
                        }
                    }
                }
                return (true, view.dirty_gen() != before);
            }

            // 5. Open popover keyboard handling (SshHosts full nav + Escape closes any popover).
            if view.active_popover == PopoverKind::SshHosts {
                if view.local_config.keybindings.match_binding(mods, key)
                    == Some(KeyActionId::OpenSshMenu)
                {
                    view.active_popover = PopoverKind::None;
                    view.new_tab_press = None;
                    view.mark_dirty();
                    return (true, view.dirty_gen() != before);
                }
                match key {
                    KeyCode::Escape => {
                        view.active_popover = PopoverKind::None;
                        view.new_tab_press = None;
                        view.mark_dirty();
                        return (true, view.dirty_gen() != before);
                    }
                    KeyCode::ArrowDown => {
                        view.move_ssh_popover_selection(1);
                        return (true, view.dirty_gen() != before);
                    }
                    KeyCode::ArrowUp => {
                        view.move_ssh_popover_selection(-1);
                        return (true, view.dirty_gen() != before);
                    }
                    KeyCode::Enter => {
                        let (view_px, cell_px) = view.last_viewport_metrics();
                        let sel = view.ssh_popover_selected_index;
                        let action = if sel < view.effective_ssh_hosts().len() {
                            PopoverAction::ConnectSshHost(sel)
                        } else {
                            PopoverAction::OpenSshSettings
                        };
                        self.apply_popover_action(
                            view,
                            action,
                            view_px,
                            cell_px,
                            &mut outbound,
                            &mut new_actions,
                            &mut trigger_shutdown,
                        );
                        return (true, view.dirty_gen() != before);
                    }
                    _ => {}
                }
            }
            if view.active_popover != PopoverKind::None && key == KeyCode::Escape {
                view.active_popover = PopoverKind::None;
                view.icon_picker_workspace = None;
                view.pending_delete_workspace = None;
                view.mark_dirty();
                return (true, view.dirty_gen() != before);
            }

            // 6. Global configurable keybindings (27 actions).
            if let Some(action) = view.local_config.keybindings.match_binding(mods, key) {
                let handled = self.dispatch_keybinding_action(
                    view,
                    action,
                    mods,
                    key,
                    &mut outbound,
                    &mut new_actions,
                );
                return (handled, view.dirty_gen() != before);
            }

            (false, false)
        });

        if trigger_shutdown {
            self.request_shutdown_server();
        }
        self.enqueue_outbound(outbound);
        let had_actions = !new_actions.is_empty();
        if had_actions {
            self.shared.push_actions(new_actions);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
        }
        if dirtied || had_actions || trigger_shutdown {
            self.shared.wake();
        }
        consumed
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_modal_key(
        &self,
        view: &mut WindowSessionView,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
        trigger_shutdown: &mut bool,
    ) {
        if key == KeyCode::Tab
            && let ActiveModal::Settings {
                category, fields, ..
            } = &mut view.active_modal
        {
            fields.cycle_focus(*category, view.is_remote);
            view.mark_dirty();
            return;
        }

        if let Some(field) = view.active_modal.focused_text_field_mut() {
            match field.handle_key(mods, key, is_macos) {
                TextFieldKeyResult::Handled => {
                    view.mark_dirty();
                    return;
                }
                TextFieldKeyResult::Copy(text) => {
                    actions.push(ClientAction::CopyClipboard(text));
                    view.mark_dirty();
                    return;
                }
                TextFieldKeyResult::Cancel => {
                    if matches!(view.active_modal, ActiveModal::RemoteLogin { .. }) {
                        let (view_px, cell_px) = view.last_viewport_metrics();
                        self.apply_modal_action(
                            view,
                            ModalAction::CancelRemoteLogin,
                            view_px,
                            cell_px,
                            outbound,
                            actions,
                            trigger_shutdown,
                        );
                    } else {
                        self.dismiss_modal_if_allowed(view, true, actions);
                    }
                    return;
                }
                TextFieldKeyResult::Submit => {
                    match &view.active_modal {
                        ActiveModal::WorkspaceRename { .. } => {
                            let (view_px, cell_px) = view.last_viewport_metrics();
                            self.apply_modal_action(
                                view,
                                ModalAction::WorkspaceRenameConfirm,
                                view_px,
                                cell_px,
                                outbound,
                                actions,
                                trigger_shutdown,
                            );
                        }
                        ActiveModal::Settings { fields, .. }
                            if matches!(
                                fields.focused,
                                Some(
                                    SettingsFieldId::SshHostTitle | SettingsFieldId::SshHostCommand
                                )
                            ) =>
                        {
                            self.save_ssh_host_from_modal(view, outbound, actions);
                        }
                        ActiveModal::Settings { .. } => {
                            self.commit_settings_fields(view, outbound, actions);
                        }
                        ActiveModal::ThemeBrowser { .. } => {
                            let (view_px, cell_px) = view.last_viewport_metrics();
                            self.apply_modal_action(
                                view,
                                ModalAction::ThemeBrowserConfirm,
                                view_px,
                                cell_px,
                                outbound,
                                actions,
                                trigger_shutdown,
                            );
                        }
                        ActiveModal::FontBrowser { .. } => {
                            let (view_px, cell_px) = view.last_viewport_metrics();
                            self.apply_modal_action(
                                view,
                                ModalAction::FontBrowserConfirm,
                                view_px,
                                cell_px,
                                outbound,
                                actions,
                                trigger_shutdown,
                            );
                        }
                        ActiveModal::RemoteLogin { .. } => {
                            let (view_px, cell_px) = view.last_viewport_metrics();
                            self.apply_modal_action(
                                view,
                                ModalAction::SubmitRemoteLogin,
                                view_px,
                                cell_px,
                                outbound,
                                actions,
                                trigger_shutdown,
                            );
                        }
                        _ => {}
                    }
                    return;
                }
                TextFieldKeyResult::RequestPaste | TextFieldKeyResult::Ignored => {
                    return;
                }
            }
        }

        match key {
            KeyCode::Escape => {
                let (view_px, cell_px) = view.last_viewport_metrics();
                match &view.active_modal {
                    ActiveModal::RemoteLogin { .. } => {
                        self.apply_modal_action(
                            view,
                            ModalAction::CancelRemoteLogin,
                            view_px,
                            cell_px,
                            outbound,
                            actions,
                            trigger_shutdown,
                        );
                    }
                    ActiveModal::RemoteConnectFailed { .. } => {
                        self.apply_modal_action(
                            view,
                            ModalAction::QuitFromRemoteModal,
                            view_px,
                            cell_px,
                            outbound,
                            actions,
                            trigger_shutdown,
                        );
                    }
                    ActiveModal::RemoteConnecting { .. }
                    | ActiveModal::RemoteServerStopped { .. } => {}
                    _ => {
                        self.dismiss_modal_if_allowed(view, true, actions);
                    }
                }
            }
            KeyCode::Enter => {
                let (view_px, cell_px) = view.last_viewport_metrics();
                let act = match &view.active_modal {
                    ActiveModal::Notice { .. } => Some(ModalAction::DismissNotice),
                    ActiveModal::ConfirmDeleteWorkspace { workspace_id, .. } => {
                        Some(ModalAction::DeleteWorkspaceConfirm(workspace_id.clone()))
                    }
                    ActiveModal::ConfirmCloseTab { tab_id, .. } => {
                        Some(ModalAction::CloseTabConfirm(tab_id.clone()))
                    }
                    ActiveModal::ConfirmQuit { .. } => Some(ModalAction::QuitKeepServerConfirm),
                    ActiveModal::ConfirmQuitStopServer => Some(ModalAction::QuitStopServerConfirm),
                    ActiveModal::ThemeBrowser { .. } => Some(ModalAction::ThemeBrowserConfirm),
                    ActiveModal::FontBrowser { .. } => Some(ModalAction::FontBrowserConfirm),
                    ActiveModal::RemoteConnectFailed { .. }
                    | ActiveModal::RemoteServerStopped { .. } => Some(ModalAction::SwitchToLocal),
                    ActiveModal::RemoteLogin { .. } => Some(ModalAction::SubmitRemoteLogin),
                    _ => None,
                };
                if let Some(a) = act {
                    self.apply_modal_action(
                        view,
                        a,
                        view_px,
                        cell_px,
                        outbound,
                        actions,
                        trigger_shutdown,
                    );
                }
            }
            KeyCode::ArrowDown | KeyCode::PageDown => {
                let step = if key == KeyCode::PageDown { 120.0 } else { 32.0 };
                let (w, h) = view.last_viewport_metrics().0;
                let _ = view.handle_modal_scroll(w * 0.5, h * 0.5, step);
            }
            KeyCode::ArrowUp | KeyCode::PageUp => {
                let step = if key == KeyCode::PageUp { -120.0 } else { -32.0 };
                let (w, h) = view.last_viewport_metrics().0;
                let _ = view.handle_modal_scroll(w * 0.5, h * 0.5, step);
            }
            _ => {}
        }
    }

    fn dispatch_keybinding_action(
        &self,
        view: &mut WindowSessionView,
        action: KeyActionId,
        mods: KeyMods,
        key: KeyCode,
        outbound: &mut Vec<WireFrame>,
        actions: &mut Vec<ClientAction>,
    ) -> bool {
        match action {
            KeyActionId::QuitGui => {
                actions.extend(view.open_quit_confirm_at(Instant::now()).actions);
                true
            }
            KeyActionId::QuitStopServer => {
                if view.is_remote {
                    actions.push(ClientAction::QuitGuiOnly);
                } else {
                    actions.extend(view.open_quit_stop_server_confirm().actions);
                }
                true
            }
            KeyActionId::NewWindow => {
                actions.push(ClientAction::OpenNewWindow);
                true
            }
            KeyActionId::MinimizeWindow => {
                actions.push(ClientAction::MinimizeWindow);
                true
            }
            KeyActionId::NewTab => {
                view.active_popover = PopoverKind::None;
                let (new_vp, new_cell) = view.viewport_metrics_for_banner(false);
                enqueue_create_tab(view, new_vp, new_cell, outbound);
                view.mark_dirty();
                true
            }
            KeyActionId::CloseTab => {
                // Safe no-op on 0-tab empty workspace; triggers ConfirmCloseTab guard when needed.
                if let Some(tab_id) = view.viewed_tab_id.clone() {
                    self.request_close_tab(view, tab_id, outbound, actions);
                    view.mark_dirty();
                }
                true
            }
            KeyActionId::ReopenClosedTab => {
                let (new_vp, new_cell) = view.viewport_metrics_for_banner(false);
                enqueue_reopen_closed_tab(view, new_vp, new_cell, outbound);
                true
            }
            KeyActionId::OpenSshMenu => {
                if view.active_popover == PopoverKind::SshHosts {
                    view.active_popover = PopoverKind::None;
                    view.new_tab_press = None;
                    view.mark_dirty();
                } else {
                    view.open_ssh_popover();
                }
                true
            }
            KeyActionId::OpenSettings => {
                if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
                    outbound.push(f);
                }
                actions.extend(view.open_settings().actions);
                true
            }
            KeyActionId::ToggleWorkspace => {
                view.active_popover = if view.active_popover == PopoverKind::Workspace {
                    PopoverKind::None
                } else {
                    PopoverKind::Workspace
                };
                view.icon_picker_workspace = None;
                view.mark_dirty();
                true
            }
            KeyActionId::Copy => {
                if let Some(text) = view.copy_selection() {
                    actions.push(ClientAction::CopyClipboard(text));
                    true
                } else {
                    // If user bound Copy to bare Ctrl+C with no selection, let SIGINT reach PTY.
                    !(mods == KeyMods::CTRL && key == KeyCode::Char('c'))
                }
            }
            KeyActionId::Paste => {
                // Clipboard read is owned by the native GUI shell (which calls `handle_paste_text`
                // or `send_paste`); returning `false` lets GUI handle Paste via OS clipboard.
                false
            }
            KeyActionId::FontSizeIncrease => {
                let next = (view.local_config.font_size + 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
                true
            }
            KeyActionId::FontSizeDecrease => {
                let next = (view.local_config.font_size - 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.persist_and_apply_config_patch(view, ConfigPatch::FontSize(next), actions);
                true
            }
            KeyActionId::FontSizeReset => {
                self.persist_and_apply_config_patch(
                    view,
                    ConfigPatch::FontSize(DEFAULT_FONT_SIZE),
                    actions,
                );
                true
            }
            KeyActionId::ScrollPageUp => {
                let rows = view
                    .viewed_tab_id
                    .as_deref()
                    .and_then(|tid| view.replica_terminal(tid))
                    .map(|t| t.size().1)
                    .unwrap_or(25);
                let _ = view.on_scroll(-(rows.saturating_sub(1).max(1) as isize));
                true
            }
            KeyActionId::ScrollPageDown => {
                let rows = view
                    .viewed_tab_id
                    .as_deref()
                    .and_then(|tid| view.replica_terminal(tid))
                    .map(|t| t.size().1)
                    .unwrap_or(25);
                let _ = view.on_scroll(rows.saturating_sub(1).max(1) as isize);
                true
            }
            KeyActionId::ResetTerminal => {
                if let Some(tab_id) = view.viewed_tab_id.clone()
                    && let Ok(f) =
                        WireFrame::client_control(&ClientControl::ResetTerminal { tab_id })
                {
                    outbound.push(f);
                    view.mark_dirty();
                }
                true
            }
            other => {
                if let Some(idx) = other.tab_index() {
                    if let Some(tab_id) = view.viewed_workspace_tabs().get(idx).map(|t| t.id.clone())
                    {
                        let (tab_vp, tab_cell) = view.viewport_metrics_for_tab(&tab_id);
                        outbound.extend(view.select_tab(tab_id, tab_vp, tab_cell));
                    }
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Routes mouse-wheel / trackpad scroll deltas (`delta_y_pt > 0` scrolls down) to open
    /// scrollable modals BEFORE terminal hit-testing. Returns `true` when consumed by a modal.
    pub fn handle_modal_scroll(&self, x_pt: f32, y_pt: f32, delta_y_pt: f32) -> bool {
        let (consumed, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            let consumed = view.handle_modal_scroll(x_pt, y_pt, delta_y_pt);
            (consumed, view.dirty_gen() != before)
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        consumed
    }

    /// Resets hovered URL underline and hand cursor (e.g., on `mouseExited:` / `WM_MOUSELEAVE`).
    pub fn clear_url_hover(&self) {
        let actions = self
            .shared
            .with_view_mut(|view| view.clear_url_hover());
        if !actions.is_empty() {
            self.shared.push_actions(actions);
            self.shared.wake();
        }
    }

    /// Updates the enumerated system monospace fonts list (used by terminal `FontBrowser`).
    pub fn set_available_fonts(&self, fonts: Vec<String>) {
        let dirtied = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            view.set_available_fonts(fonts);
            view.dirty_gen() != before
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Updates the enumerated full system font list (used by UI `FontBrowser`).
    pub fn set_available_all_fonts(&self, fonts: Vec<String>) {
        let dirtied = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            view.set_available_all_fonts(fonts);
            view.dirty_gen() != before
        });
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Updates the measured logical UI font cell metrics (`ui_cell_w`, `ui_cell_h` in pt)
    /// reported by the active GUI renderer's UI font atlas.
    pub fn set_ui_font_metrics(&self, ui_cell_w: f32, ui_cell_h: f32) {
        let dirtied = self
            .shared
            .with_view_mut(|view| view.set_ui_font_metrics(ui_cell_w, ui_cell_h));
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Updates the full measured per-character logical advance table for the active UI font.
    pub fn set_ui_font_metrics_table(&self, metrics: UiFontMetrics) {
        let dirtied = self
            .shared
            .with_view_mut(|view| view.set_ui_font_metrics_table(metrics));
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Re-evaluates stationary URL hover highlight & hand cursor when modifiers change.
    pub fn on_modifiers_changed(&self, mods: KeyMods) {
        let actions = self
            .shared
            .with_view_mut(|view| view.on_modifiers_changed(mods));
        if !actions.is_empty() {
            self.shared.push_actions(actions);
            self.shared.wake();
        }
    }

    /// Requests quitting the app: for local sessions opens the 5-second countdown prompt
    /// (defaulting to keeping the background server running); for remote sessions quits
    /// immediately without prompting and without stopping the remote server.
    pub fn request_quit_app(&self) {
        let actions = self
            .shared
            .with_view_mut(|view| view.open_quit_confirm_at(Instant::now()).actions);
        if !actions.is_empty() {
            self.shared.push_actions(actions);
        }
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    /// Opens the self-drawn "Quit & Stop Server" confirmation modal (replacing native `NSAlert`).
    pub fn open_quit_stop_server_confirm(&self) {
        let eff = self
            .shared
            .with_view_mut(|view| view.open_quit_stop_server_confirm());
        if !eff.actions.is_empty() {
            self.shared.push_actions(eff.actions);
        }
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    /// Opens the macOS-style scrollable self-drawn Settings modal.
    pub fn open_settings(&self) {
        if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
            let _ = self.outbound_tx.send(f);
        }
        let eff = self.shared.with_view_mut(|view| view.open_settings());
        if !eff.actions.is_empty() {
            self.shared.push_actions(eff.actions);
        }
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    /// Enters inline double-click rename mode for `tab_id` inside its topbar tab pill.
    pub fn begin_inline_tab_rename(&self, tab_id: &str) {
        let started = self
            .shared
            .with_view_mut(|view| view.begin_inline_tab_rename(tab_id));
        if started {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Opens the self-drawn tab right-click context menu (`New`, `Rename`, `Move to` -> Workspaces).
    pub fn open_tab_context_menu(&self, tab_id: &str, x: f32, y: f32) -> bool {
        let opened = self
            .shared
            .with_view_mut(|view| view.open_tab_context_menu(tab_id, x, y));
        if opened {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        opened
    }

    pub fn send_key(&self, input: KeyInput) {
        let (frame, dirtied) = self.shared.with_view_mut(|view| {
            if view.is_capturing_input_modal() {
                return (None, false);
            }
            let before = view.dirty_gen();
            let frame = view.encode_key(input);
            let dirtied = view.dirty_gen() != before;
            (frame, dirtied)
        });
        if let Some(f) = frame {
            let _ = self.outbound_tx.send(f);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    /// Encodes and sends a mouse event if terminal mouse reporting consumes it,
    /// while collecting & forwarding all `ViewEffects.actions` (`SetCursorHand`,
    /// `OpenExternalUrl`, `Redraw`, etc.) and waking the GUI event loop.
    pub fn send_mouse(&self, input: MouseInput, view_px: (f32, f32), cell_px: (f32, f32)) -> bool {
        let (effects, dirtied) = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            let effects = view.encode_mouse_with_effects(input, view_px, cell_px);
            let dirtied = view.dirty_gen() != before;
            (effects, dirtied)
        });
        let mut sent = false;
        for f in effects.outbound {
            if matches!(f, WireFrame::PtyInput { .. }) {
                if self.outbound_tx.send(f).is_ok() {
                    sent = true;
                }
            } else {
                let _ = self.outbound_tx.send(f);
            }
        }
        let had_actions = !effects.actions.is_empty();
        if had_actions {
            self.shared.push_actions(effects.actions);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
        }
        if dirtied || had_actions {
            self.shared.wake();
        }
        sent
    }

    pub fn send_paste(&self, text: &str) {
        let (frame, dirtied) = self.shared.with_view_mut(|view| {
            if view.is_capturing_input_modal() {
                return (None, false);
            }
            let before = view.dirty_gen();
            let frame = view.encode_paste(text);
            let dirtied = view.dirty_gen() != before;
            (frame, dirtied)
        });
        if let Some(f) = frame {
            let _ = self.outbound_tx.send(f);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    pub fn copy_selection(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.copy_selection()
    }

    pub fn on_scroll(&self, delta_lines: isize) {
        let dirtied = self
            .shared
            .with_view_mut(|view| view.on_scroll(delta_lines));
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    pub fn on_focus_change(&self, focused: bool, view_px: (f32, f32), cell_px: (f32, f32)) {
        let outbound = self
            .shared
            .with_view_mut(|view| view.on_focus_change(focused, view_px, cell_px));
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn on_window_resize(&self, view_px: (f32, f32), cell_px: (f32, f32)) {
        let outbound = self
            .shared
            .with_view_mut(|view| view.on_window_resize(view_px, cell_px));
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn set_appearance(&self, dark: bool) {
        let outbound = self
            .shared
            .with_view_mut(|view| view.set_appearance(dark));
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn update_local_config(&self, config: Config) {
        self.shared
            .with_view_mut(|view| view.update_local_config(config.clone()));
        self.shared.push_action(ClientAction::ConfigChanged(config));
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn create_tab(&self) {
        let outbound = self.shared.with_view_mut(|view| {
            let mut out = Vec::new();
            let (view_px, cell_px) = view.last_viewport_metrics();
            enqueue_create_tab(view, view_px, cell_px, &mut out);
            out
        });
        self.enqueue_outbound(outbound);
    }

    pub fn reset_active_terminal(&self) {
        let tab_id = {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.viewed_tab_id.clone()
        };
        if let Some(tab_id) = tab_id
            && let Ok(f) = WireFrame::client_control(&ClientControl::ResetTerminal { tab_id })
        {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn close_active_tab(&self) {
        let mut outbound = Vec::new();
        let mut actions = Vec::new();
        let dirtied = self.shared.with_view_mut(|view| {
            let before = view.dirty_gen();
            if let Some(tab_id) = view.viewed_tab_id.clone() {
                self.request_close_tab(view, tab_id, &mut outbound, &mut actions);
                view.mark_dirty();
            }
            view.dirty_gen() != before
        });
        self.enqueue_outbound(outbound);
        let had_actions = !actions.is_empty();
        if had_actions {
            self.shared.push_actions(actions);
        }
        if dirtied {
            self.shared.push_action(ClientAction::Redraw);
        }
        if dirtied || had_actions {
            self.shared.wake();
        }
    }

    pub fn closed_tab_count(&self) -> usize {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.closed_tab_count
    }

    pub fn reopen_closed_tab(&self) {
        let mut outbound = Vec::new();
        {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let (view_px, cell_px) = view.viewport_metrics_for_banner(false);
            enqueue_reopen_closed_tab(&view, view_px, cell_px, &mut outbound);
        }
        self.enqueue_outbound(outbound);
    }

    // --- Track 1: `+` Long-Press & SSH Popover Public API ---

    pub fn begin_new_tab_press(&self, view_px: (f32, f32), cell_px: (f32, f32)) -> bool {
        let started = self
            .shared
            .with_view_mut(|view| view.begin_new_tab_press_at(Instant::now(), view_px, cell_px));
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
        started
    }

    pub fn update_new_tab_press_hover(&self, hit: Option<HitTarget>) -> bool {
        let changed = self
            .shared
            .with_view_mut(|view| view.update_new_tab_press_hover(hit));
        if changed {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        changed
    }

    pub fn end_new_tab_press(
        &self,
        release_hit: HitTarget,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> bool {
        let mut outbound = Vec::new();
        let mut actions = Vec::new();
        let mut trigger_shutdown = false;
        let handled = self.shared.with_view_mut(|view| {
            let Some(press) = view.new_tab_press.take() else {
                return false;
            };
            if !press.triggered_long_press {
                if release_hit == HitTarget::NewTabButton {
                    view.active_popover = PopoverKind::None;
                    view.context_menu = None;
                    view.icon_picker_workspace = None;
                    enqueue_create_tab(view, view_px, cell_px, &mut outbound);
                    view.mark_dirty();
                }
                return true;
            }
            // Long-press already opened `PopoverKind::SshHosts`:
            // - Release on a popover item invokes it immediately and closes the menu.
            // - Release on `+` keeps the menu open for click/keyboard selection.
            if let HitTarget::PopoverItem(act) = release_hit {
                self.apply_popover_action(
                    view,
                    act,
                    view_px,
                    cell_px,
                    &mut outbound,
                    &mut actions,
                    &mut trigger_shutdown,
                );
            }
            true
        });
        if trigger_shutdown {
            self.request_shutdown_server();
        }
        self.enqueue_outbound(outbound);
        if !actions.is_empty() {
            self.shared.push_actions(actions);
        }
        if handled {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        handled
    }

    pub fn cancel_new_tab_press(&self) -> bool {
        let cancelled = self
            .shared
            .with_view_mut(|view| view.cancel_new_tab_press());
        if cancelled {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        cancelled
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
        let changed = self.shared.with_view_mut(|view| view.set_power_tier(tier));
        if changed {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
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
        let changed = self
            .shared
            .with_view_mut(|view| view.on_scroll_px(delta_px, cell_h_px));
        if changed {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        changed
    }

    pub fn on_scroll_wheel_smooth(&self, delta_px: f32, cell_h_px: f32) -> bool {
        let changed = self
            .shared
            .with_view_mut(|view| view.on_scroll_wheel_smooth(delta_px, cell_h_px, Instant::now()));
        if changed {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
        changed
    }

    pub fn select_tab_index(&self, index: usize) {
        let outbound = self.shared.with_view_mut(|view| {
            let target = view
                .viewed_workspace_tabs()
                .get(index)
                .map(|t| t.id.clone());
            match target {
                Some(tab_id) => {
                    let (view_px, cell_px) = view.viewport_metrics_for_tab(&tab_id);
                    view.select_tab(tab_id, view_px, cell_px)
                }
                None => Vec::new(),
            }
        });
        if !outbound.is_empty() {
            self.enqueue_outbound(outbound);
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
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
        let mut outbound = Vec::new();
        {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let (view_px, cell_px) = view.last_viewport_metrics();
            let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
            let used_icons: Vec<&str> = view.workspaces.iter().map(|w| w.icon.as_str()).collect();
            let icon = pick_random_workspace_icon_id(&used_icons).to_string();
            if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
                name,
                color: WORKSPACE_COLOR_CYCLE[0].to_string(),
                icon,
                cwd: None,
                cols: Some(target.cols),
                rows: Some(target.rows),
                cell_w_px: Some(cell_px.0.round().max(1.0) as u32),
                cell_h_px: Some(cell_px.1.round().max(1.0) as u32),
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
        self.shared.with_view_mut(|view| {
            view.set_explicit_connect_failed(summary, detail, retryable);
        });
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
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

fn apply_config_patch_in_memory(cfg: &mut Config, patch: ConfigPatch, is_macos: bool) {
    match patch {
        ConfigPatch::Language(pref) => cfg.language = pref,
        ConfigPatch::Theme(t) => cfg.theme = t,
        ConfigPatch::FontFamily(f) => cfg.font_family = f,
        ConfigPatch::FontSize(sz) => cfg.font_size = sz.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
        ConfigPatch::UiFontFamily(f) => cfg.ui_font_family = f,
        ConfigPatch::UiFontSize(sz) => {
            cfg.ui_font_size = if sz.is_finite() {
                sz.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE)
            } else {
                DEFAULT_UI_FONT_SIZE
            };
        }
        ConfigPatch::Opacity(op) => cfg.opacity = op.clamp(MIN_OPACITY, MAX_OPACITY),
        ConfigPatch::MinimumContrast(v) => {
            cfg.minimum_contrast = if v.is_finite() {
                v.clamp(MIN_MINIMUM_CONTRAST, MAX_MINIMUM_CONTRAST)
            } else {
                DEFAULT_MINIMUM_CONTRAST
            };
        }
        ConfigPatch::ScrollbackMaxBytes(b) => {
            cfg.scrollback_max_bytes = b.min(MAX_SCROLLBACK_MAX_BYTES);
        }
        ConfigPatch::Shell(s) => cfg.shell = s,
        ConfigPatch::ConfirmCloseTab(m) => cfg.confirm_close_tab = m,
        ConfigPatch::PowerSavingMode(m) => cfg.power_saving_mode = m,
        ConfigPatch::CursorStyle(s) => cfg.cursor_style = s,
        ConfigPatch::CursorBlink(b) => cfg.cursor_blink = b,
        ConfigPatch::SmoothScroll(en) => cfg.smooth_scroll = en,
        ConfigPatch::HistoryEnabled(en) => cfg.history.enabled = en,
        ConfigPatch::HistoryEncryptScrollback(en) => cfg.history.encrypt_scrollback = en,
        ConfigPatch::HistoryScreenMaxLines(l) => {
            cfg.history.screen_max_lines = l.min(MAX_HISTORY_SCREEN_MAX_LINES);
        }
        ConfigPatch::HistoryShellMaxEntries(e) => {
            cfg.history.shell_max_entries = e.min(MAX_HISTORY_SHELL_MAX_ENTRIES);
        }
        ConfigPatch::AgentNotificationPolicy(p) => cfg.notifications.agent_policy = p,
        ConfigPatch::TaskNotificationPolicy(p) => cfg.notifications.task_policy = p,
        ConfigPatch::IncludePromptSummary(en) => cfg.notifications.include_prompt_summary = en,
        ConfigPatch::TaskDetectionEnabled(en) => cfg.tasks.enabled = en,
        ConfigPatch::TaskFamilyEnabled(fam, en) => cfg.tasks.set_family_enabled(fam, en),
        ConfigPatch::SearchUrlTemplate(t) => cfg.content.search_url_template = t,
        ConfigPatch::UrlClickMode(m) => cfg.content.url_click_mode = m,
        ConfigPatch::RemoteEnabled(en) => cfg.remote.enabled = en,
        ConfigPatch::RemotePassword(pw) => cfg.remote.password = pw,
        ConfigPatch::RemotePort(port) => cfg.remote.port = port.max(1),
        ConfigPatch::RemoteLocalEcho(en) => cfg.remote.local_echo = en,
        ConfigPatch::Keybinding(action, binding) => cfg.keybindings.set(action, binding),
        ConfigPatch::ResetAllKeybindings => cfg.keybindings.reset_all(is_macos),
        ConfigPatch::SshHosts(hosts) => cfg.ssh_hosts = hosts,
    }
}

fn enqueue_create_tab(
    view: &mut WindowSessionView,
    view_px: (f32, f32),
    cell_px: (f32, f32),
    outbound: &mut Vec<WireFrame>,
) {
    enqueue_create_tab_with_options(view, view_px, cell_px, None, None, outbound);
}

fn enqueue_create_tab_with_options(
    view: &mut WindowSessionView,
    view_px: (f32, f32),
    cell_px: (f32, f32),
    custom_title: Option<String>,
    initial_command: Option<String>,
    outbound: &mut Vec<WireFrame>,
) {
    enqueue_create_tab_from_source(
        view,
        None,
        view_px,
        cell_px,
        custom_title,
        initial_command,
        outbound,
    );
}

fn enqueue_create_tab_from_source(
    view: &mut WindowSessionView,
    explicit_source_tab_id: Option<TabId>,
    view_px: (f32, f32),
    cell_px: (f32, f32),
    custom_title: Option<String>,
    initial_command: Option<String>,
    outbound: &mut Vec<WireFrame>,
) {
    let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
    let cw = cell_px.0.round().max(1.0) as u32;
    let ch = cell_px.1.round().max(1.0) as u32;

    let target_ws_id = explicit_source_tab_id
        .as_deref()
        .and_then(|tid| view.tabs.get(tid))
        .map(|t| t.workspace_id.clone())
        .or_else(|| view.viewed_workspace_id.clone());

    if let Some(ws_id) = target_ws_id {
        let source_tab_id = if initial_command.is_some() {
            None
        } else {
            explicit_source_tab_id
                .filter(|tid| {
                    view.tabs
                        .get(tid)
                        .is_some_and(|t| t.workspace_id == ws_id)
                })
                .or_else(|| {
                    view.viewed_tab_id
                        .as_deref()
                        .and_then(|tid| view.tabs.get(tid))
                        .filter(|t| t.workspace_id == ws_id)
                        .map(|t| t.id.clone())
                })
        };
        let cwd = source_tab_id
            .as_deref()
            .and_then(|tid| view.tabs.get(tid))
            .and_then(|t| t.cwd.clone());
        view.record_pending_new_tab(&ws_id);
        if let Ok(f) = WireFrame::client_control(&ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id,
            cwd,
            cols: Some(target.cols),
            rows: Some(target.rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
            custom_title,
            initial_command,
        }) {
            outbound.push(f);
        }
    } else {
        let used_icons: Vec<&str> = view.workspaces.iter().map(|w| w.icon.as_str()).collect();
        let icon = pick_random_workspace_icon_id(&used_icons).to_string();
        if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
            name: None,
            color: WORKSPACE_COLOR_CYCLE[0].to_string(),
            icon,
            cwd: None,
            cols: Some(target.cols),
            rows: Some(target.rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
            custom_title,
            initial_command,
        }) {
            outbound.push(f);
        }
    }
}

fn enqueue_reopen_closed_tab(
    view: &WindowSessionView,
    view_px: (f32, f32),
    cell_px: (f32, f32),
    outbound: &mut Vec<WireFrame>,
) {
    if view.closed_tab_count == 0 {
        return;
    }
    let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
    let cw = cell_px.0.round().max(1.0) as u32;
    let ch = cell_px.1.round().max(1.0) as u32;
    if let Ok(f) = WireFrame::client_control(&ClientControl::ReopenClosedTab {
        workspace_id: view.viewed_workspace_id.clone(),
        cols: Some(target.cols),
        rows: Some(target.rows),
        cell_w_px: Some(cw),
        cell_h_px: Some(ch),
    }) {
        outbound.push(f);
    }
}

fn set_settings_notice(view: &mut WindowSessionView, msg: impl Into<String>) {
    let text = msg.into();
    view.status_message = Some(text.clone());
    if let ActiveModal::Settings { save_feedback, .. } = &mut view.active_modal {
        *save_feedback = Some(text);
    }
    view.mark_dirty();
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

async fn run_transport_loop(
    mut endpoint: Endpoint,
    initial_remote_login_mode: bool,
    shared: Arc<RuntimeShared>,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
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
                            let (combined_outbound, combined_actions, dirtied, proto_mismatch) =
                                shared.with_view_mut(|view| {
                                    let before = view.dirty_gen();
                                    let mut out = Vec::new();
                                    let mut acts = Vec::new();
                                    let mut mismatch = None;
                                    for frame in frames {
                                        match view.handle_server_frame(frame) {
                                            Ok(effects) => {
                                                out.extend(effects.outbound);
                                                acts.extend(effects.actions);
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
                                    (out, acts, view.dirty_gen() != before, mismatch)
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
                            let had_actions = !combined_actions.is_empty();
                            if had_actions {
                                shared.push_actions(combined_actions);
                            }
                            if dirtied || had_actions {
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
