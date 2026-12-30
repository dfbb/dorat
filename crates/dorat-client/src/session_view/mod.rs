//! Pure synchronous client window session state machine (`WindowSessionView`).
//!
//! Owns independent per-window view selection (Decision 2A), visible-tab + bounded LRU
//! `dorat_vt::Terminal` replicas (`<= 3` total live replicas: 1 visible + 2 background LRU),
//! protocol version & VT build skew detection, record-aligned snapshot restoration with
//! immediate local theme `.default` override (Decision 4A), Decision 3 desktop auto-resize,
//! and inverse-scaled mouse/key/paste encoding.

mod commands;
mod config_apply;
mod connection;
mod key_input;
mod modal_flow;
mod overlays;
mod pointer;
mod replica;
mod scene;
mod search;
mod selection_mode;
mod sync;

pub(crate) use commands::{enqueue_create_tab_from_source, enqueue_reopen_closed_tab};
pub(crate) use config_apply::{apply_config_patch_in_memory, set_settings_notice};
pub(crate) use overlays::OverlayState;
use pointer::LeftClickTracker;
use replica::TabReplica;
use search::TerminalSearch;
#[allow(unused_imports)]
pub(crate) use selection_mode::{SelectionKeyIntent, SelectionModeGranularity};

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dorat_core::config::{
    Config, CursorStyleConfig, effective_scrollback_max_bytes, order_available_fonts,
};
use dorat_core::i18n::{Language, StrKey, t};
use dorat_core::icons::workspace_icon_index;
use dorat_core::keybindings::KeyMods;
use dorat_core::power::PowerTier;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ProtocolError, RemoteHostConfig,
    RemoteTunnelState, TabGridSize, TunnelLogEntry, WireFrame,
};
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, derive_chrome_palette, list_available_themes, resolve_theme_spec,
};
use dorat_core::workspace::{TabExitState, TabId, TabMeta, Workspace, WorkspaceId};
use dorat_vt::{CursorStyle, Terminal, ThemeColors, VtError};
use thiserror::Error;

use crate::chrome::{
    ChromeLayout, HitTarget, PlatformChrome, PopoverKind, TERMINAL_TOP_PADDING_PT, TopBarMetrics,
    UiMetrics, ViewportGeometry,
};
use crate::content_processor::{ContentMatch, LogicalLineCache};
use crate::local_echo::EchoMode;
use crate::modals::{
    ActiveModal, FontBrowserTarget, RemoteLoginReturn, RemoteStopReason, SettingsCategory,
};
use crate::render_scene::{SnappedGrid, UiFontMetrics};
use crate::runtime::ClientAction;
use crate::transport::RemoteConnectStage;

const WORKSPACE_COLOR_CYCLE: &[&str] = &[
    "#89b4fa", "#a6e3a1", "#f9e2af", "#f38ba8", "#cba6f7", "#94e2d5", "#fab387",
];

pub const MAX_BACKGROUND_LRU_REPLICAS: usize = 2;
/// Maximum total live VT replicas per window (`1` visible + `2` background LRU).
pub const MAX_LIVE_REPLICAS: usize = 1 + MAX_BACKGROUND_LRU_REPLICAS;
/// Maximum safety hold duration for DEC Mode 2026 Synchronized Output (BSU/ESU).
pub const SYNC_OUTPUT_MAX_HOLD: Duration = Duration::from_millis(150);
/// Long-press threshold on top-bar `+` button to reveal SSH Quick Connect popover.
pub const NEW_TAB_LONG_PRESS_DELAY: Duration = Duration::from_millis(350);
/// Minimum sub-row pixel offset delta required before bumping `dirty_gen` during smooth scroll.
pub const SMOOTH_SCROLL_DIRTY_THRESHOLD_PX: f32 = 0.25;
const SMOOTH_SCROLL_EASE_HALF_LIFE_MS: f32 = 55.0;
const DEFAULT_CONTINUATION_MAX_BYTES: usize = 65536;

/// Active press-and-hold state on top-bar `+` (`HitTarget::NewTabButton`).
#[derive(Debug, Clone, PartialEq)]
pub struct NewTabPressState {
    pub deadline: Instant,
    pub triggered_long_press: bool,
}

#[derive(Debug, Clone)]
enum PendingLinkClick {
    OpenUrl(String),
    OpenLocalFile(PathBuf),
}

#[derive(Debug, Clone)]
struct PendingAttachmentBatch {
    tab_id: TabId,
    slots: Vec<Option<String>>,
    remaining: usize,
    first_error: Option<String>,
}

fn map_cursor_style_config(style: CursorStyleConfig) -> CursorStyle {
    match style {
        CursorStyleConfig::Block => CursorStyle::Block,
        CursorStyleConfig::Bar => CursorStyle::Bar,
        CursorStyleConfig::Underline => CursorStyle::Underline,
        CursorStyleConfig::Hollow => CursorStyle::BlockHollow,
    }
}

fn map_macos_option_as_alt(mode: dorat_core::config::MacosOptionAsAlt, is_macos: bool) -> dorat_vt::OptionAsAlt {
    if !is_macos {
        return dorat_vt::OptionAsAlt::False;
    }
    match mode {
        dorat_core::config::MacosOptionAsAlt::False => dorat_vt::OptionAsAlt::False,
        dorat_core::config::MacosOptionAsAlt::True => dorat_vt::OptionAsAlt::True,
        dorat_core::config::MacosOptionAsAlt::Left => dorat_vt::OptionAsAlt::Left,
        dorat_core::config::MacosOptionAsAlt::Right => dorat_vt::OptionAsAlt::Right,
    }
}


#[derive(Debug, Error)]
pub enum ClientViewError {
    #[error("server protocol version {actual} does not match client version {expected}")]
    ProtocolVersionMismatch { expected: u32, actual: u32 },
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("vt error: {0}")]
    Vt(#[from] VtError),
}

/// Side effects emitted synchronously by `WindowSessionView` state transitions.
#[must_use]
#[derive(Debug, Default)]
pub struct ViewEffects {
    pub outbound: Vec<WireFrame>,
    pub actions: Vec<ClientAction>,
    pub runtime_ops: Vec<crate::view_input::RuntimeOp>,
}

impl ViewEffects {
    pub fn merge(&mut self, other: ViewEffects) {
        self.outbound.extend(other.outbound);
        self.actions.extend(other.actions);
        self.runtime_ops.extend(other.runtime_ops);
    }

    fn push_control(&mut self, msg: &ClientControl) {
        if let Ok(frame) = WireFrame::client_control(msg) {
            self.outbound.push(frame);
        }
    }
}

/// Transient auto-dismissing status toast shown exclusively for `ReloadConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadToast {
    pub message: String,
    pub is_error: bool,
    pub deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChromeLayoutCacheKey {
    platform: PlatformChrome,
    dirty_gen: u64,
    viewport_w_bits: u32,
    viewport_h_bits: u32,
    ui_cell_w_bits: u32,
    ui_cell_h_bits: u32,
}

#[derive(Debug, Clone)]
struct ActiveTabDrag {
    workspace_id: WorkspaceId,
    tab_id: TabId,
    last_target_idx: Option<usize>,
}

#[derive(Debug, Default)]
struct PointerGestureState {
    buttons_down: u8,
    drag_tab: Option<ActiveTabDrag>,
    terminal_captured: bool,
    new_tab_captured: bool,
    wheel_notch_accum: f32,
    last_mouse_pt: Option<(f32, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncOutputHold {
    None,
    Holding { since: Instant },
    TimedOut,
}

pub struct WindowSessionView {
    pub viewed_workspace_id: Option<WorkspaceId>,
    pub viewed_tab_id: Option<TabId>,
    pub focused: bool,
    pub is_remote: bool,
    pub version_skew_notice: bool,
    vt_build_mismatch: bool,
    pub conpty_fallback: bool,
    pub history_encryption_paused: bool,
    pub remote_listening: Option<String>,
    pub remote_tunnel: RemoteTunnelState,
    pub remote_tunnel_logs: Vec<TunnelLogEntry>,
    pub connected_clients: usize,

    pub client_kind: ClientKind,
    pub connected: bool,
    pub client_id: Option<u64>,
    pub server_version: Option<String>,
    pub server_pid: Option<u32>,
    pub server_os: Option<String>,
    pub max_attachment_bytes: Option<usize>,
    pub closed_tab_count: usize,
    pub remote_host_label: Option<String>,

    pub resize_pull_scrollback: bool,
    pub scrollback_max_bytes: usize,
    pub continuation_max_bytes: usize,

    pub workspaces: Vec<Workspace>,
    pub tabs: HashMap<TabId, TabMeta>,
    pub tab_sizes: BTreeMap<TabId, TabGridSize>,

    pub local_config: Config,
    /// Host-authoritative A-class configuration received from a remote `dorat-server`
    /// (`Welcome.host_config` / `HostConfigChanged`). Always `None` in local mode.
    pub remote_host_config: Option<RemoteHostConfig>,
    pub dark_appearance: bool,
    pub resolved_theme: GhosttyTheme,
    pub chrome_palette: ChromePalette,
    pub available_themes: Vec<String>,
    pub available_fonts: Vec<String>,
    pub available_all_fonts: Vec<String>,
    pub font_preview: Option<String>,
    pub ui_font_preview: Option<String>,
    pub ui_cell_w: f32,
    pub ui_cell_h: f32,
    pub ui_font_metrics: Arc<UiFontMetrics>,
    pub(crate) overlays: OverlayState,
    pub status_message: Option<String>,
    pub reload_toast: Option<ReloadToast>,
    pub(crate) search: TerminalSearch,
    pub(crate) suppressed_key_ups: Vec<u32>,
    pub history_dir_display: String,
    pub is_macos: bool,
    pub metrics: TopBarMetrics,

    hovered_target: Option<HitTarget>,
    power_tier: PowerTier,
    cursor_blink_epoch: Instant,
    delivered_notification_slots: HashMap<TabId, Vec<String>>,
    pending_actions: Vec<ClientAction>,
    connection_gen: u64,
    next_attachment_request_id: u64,
    next_attachment_batch_id: u64,
    pending_attachment_batches: HashMap<u64, PendingAttachmentBatch>,
    attachment_request_to_batch: HashMap<u64, (u64, usize)>,
    ui_metrics_measured_for_size: Option<f32>,
    extra_theme_dirs: Vec<PathBuf>,
    config_path: Option<PathBuf>,
    state_dir: PathBuf,
    viewport_geometry: Option<ViewportGeometry>,
    pending_auto_attached_tab_id: Option<TabId>,
    pending_new_tab: Option<(WorkspaceId, HashSet<TabId>)>,
    terminal_ime_active: bool,
    initial_remote_login_completed: bool,
    switching_to_local: bool,
    allow_edit_url_on_fail: bool,
    remote_login_return_on_fail: Option<RemoteLoginReturn>,
    last_remote_stop: Option<(String, RemoteStopReason)>,
    last_remote_connect_failed: Option<(String, String, String, bool, bool, Option<RemoteLoginReturn>)>,
    last_remote_login_draft: Option<(String, bool)>,
    pending_remember_choice: Option<(Option<String>, bool)>,
    last_win_size: (f32, f32),
    last_terminal_viewport_origin: (f32, f32),
    last_snapped_grid: Option<SnappedGrid>,
    pointer: PointerGestureState,
    cached_chrome_layout: Option<(ChromeLayoutCacheKey, ChromeLayout)>,
    last_sent_resize: Option<(TabId, u16, u16, u32, u32)>,
    last_server_instance_id: Option<String>,
    last_server_pid: Option<u32>,
    first_snapshot_applied: bool,
    attached_tab_id: Option<TabId>,
    replicas: HashMap<TabId, TabReplica>,
    background_lru: VecDeque<TabId>,
    sync_hold: SyncOutputHold,
    url_line_cache: LogicalLineCache,
    hovered_url: Option<ContentMatch>,
    hovered_url_clickable: bool,
    cursor_hand_active: bool,
    last_mouse_cell: Option<(u16, u16)>,
    last_mouse_mods: KeyMods,
    url_mouse_down: Option<(f32, f32, PendingLinkClick)>,
    suppressed_url_mouse_down: bool,
    left_click_tracker: LeftClickTracker,
    anim_epoch: Instant,
    dirty_gen: u64,
    config_gen: u64,
}


impl WindowSessionView {
    pub fn new(
        client_kind: ClientKind,
        local_config: Config,
        dark_appearance: bool,
        remote_host_label: Option<String>,
    ) -> Self {
        let resolved_theme = resolve_theme_spec(&local_config.theme, dark_appearance, &[]);
        let chrome_palette = derive_chrome_palette(&resolved_theme);
        let available_themes = list_available_themes(&[]);
        let is_remote = !client_kind.is_local();
        let scrollback_max_bytes = effective_scrollback_max_bytes(&local_config);
        let available_fonts = default_font_list(&local_config.font_family);
        let history_dir_display = dorat_core::ipc_path::history_dir(None)
            .to_string_lossy()
            .into_owned();
        let initial_remote_connecting = client_kind == ClientKind::RemoteDesktop;
        let active_modal = if initial_remote_connecting {
            let lang = local_config.resolved_language();
            let host_display = remote_host_label
                .clone()
                .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            }
        } else {
            ActiveModal::None
        };

        let is_macos = cfg!(target_os = "macos");
        let ui_metrics = UiMetrics::from_font_size(local_config.ui_font_size);
        let topbar_metrics = TopBarMetrics::for_ui_font_size(local_config.ui_font_size, is_macos);

        Self {
            viewed_workspace_id: None,
            viewed_tab_id: None,
            focused: true,
            is_remote,
            version_skew_notice: false,
            vt_build_mismatch: false,
            conpty_fallback: false,
            history_encryption_paused: false,
            remote_listening: None,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
            connected_clients: 0,
            client_kind,
            connected: false,
            client_id: None,
            server_version: None,
            server_pid: None,
            server_os: None,
            max_attachment_bytes: None,
            closed_tab_count: 0,
            remote_host_label,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            scrollback_max_bytes,
            continuation_max_bytes: DEFAULT_CONTINUATION_MAX_BYTES,
            workspaces: Vec::new(),
            tabs: HashMap::new(),
            tab_sizes: BTreeMap::new(),
            local_config,
            remote_host_config: None,
            dark_appearance,
            resolved_theme,
            chrome_palette,
            available_themes,
            available_fonts,
            available_all_fonts: Vec::new(),
            font_preview: None,
            ui_font_preview: None,
            ui_cell_w: ui_metrics.char_w,
            ui_cell_h: ui_metrics.cell_h,
            ui_font_metrics: Arc::new(UiFontMetrics::fallback(ui_metrics.char_w, ui_metrics.cell_h)),
            overlays: OverlayState::with_modal(active_modal),
            status_message: None,
            reload_toast: None,
            search: TerminalSearch::default(),
            suppressed_key_ups: Vec::new(),
            history_dir_display,
            is_macos,
            metrics: topbar_metrics,
            hovered_target: None,
            power_tier: PowerTier::Full,
            cursor_blink_epoch: Instant::now(),
            delivered_notification_slots: HashMap::new(),
            pending_actions: Vec::new(),
            connection_gen: 1,
            next_attachment_request_id: 1,
            next_attachment_batch_id: 1,
            pending_attachment_batches: HashMap::new(),
            attachment_request_to_batch: HashMap::new(),
            ui_metrics_measured_for_size: None,
            extra_theme_dirs: Vec::new(),
            config_path: None,
            state_dir: dorat_core::state_dir(),
            viewport_geometry: None,
            pending_auto_attached_tab_id: None,
            pending_new_tab: None,
            terminal_ime_active: false,
            initial_remote_login_completed: !initial_remote_connecting,
            switching_to_local: false,
            allow_edit_url_on_fail: false,
            remote_login_return_on_fail: None,
            last_remote_stop: None,
            last_remote_connect_failed: None,
            last_remote_login_draft: None,
            pending_remember_choice: None,
            last_win_size: (1040.0, 680.0),
            last_terminal_viewport_origin: (
                crate::chrome::TERMINAL_SIDE_PADDING_PT,
                topbar_metrics.height_pt + TERMINAL_TOP_PADDING_PT,
            ),
            last_snapped_grid: None,
            pointer: PointerGestureState::default(),
            cached_chrome_layout: None,
            last_sent_resize: None,
            last_server_instance_id: None,
            last_server_pid: None,
            first_snapshot_applied: false,
            attached_tab_id: None,
            replicas: HashMap::new(),
            background_lru: VecDeque::new(),
            sync_hold: SyncOutputHold::None,
            url_line_cache: LogicalLineCache::new(),
            hovered_url: None,
            hovered_url_clickable: false,
            cursor_hand_active: false,
            last_mouse_cell: None,
            last_mouse_mods: KeyMods::NONE,
            url_mouse_down: None,
            suppressed_url_mouse_down: false,
            left_click_tracker: LeftClickTracker::default(),
            anim_epoch: Instant::now(),
            dirty_gen: 1,
            config_gen: 1,
        }
    }

    /// Registers `config_path.parent()/themes` as an extra theme search directory
    /// and immediately re-resolves the active theme and available themes list.
    pub fn with_config_path(mut self, config_path: &Path) -> Self {
        self.set_config_path(config_path);
        self
    }

    /// Updates extra theme directories from `config_path` (`config_path.parent()/themes`)
    /// and re-applies the local theme.
    pub fn set_config_path(&mut self, config_path: &Path) {
        self.config_path = Some(config_path.to_path_buf());
        self.extra_theme_dirs.clear();
        if let Some(parent) = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            self.extra_theme_dirs.push(parent.join("themes"));
        }
        self.reapply_local_theme();
    }

    pub(crate) fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn extra_theme_dirs(&self) -> &[PathBuf] {
        &self.extra_theme_dirs
    }

    /// Overrides the state directory used for encrypted remembered remote login storage
    /// (`remote_login.enc`). Defaults to `dorat_core::state_dir()`.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = state_dir;
        self
    }

    pub fn set_state_dir(&mut self, state_dir: PathBuf) {
        self.state_dir = state_dir;
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn resolved_language(&self) -> Language {
        self.local_config.resolved_language()
    }

    pub fn initial_remote_login_completed(&self) -> bool {
        self.initial_remote_login_completed
    }

    pub fn is_switching_to_local(&self) -> bool {
        self.switching_to_local
    }

    pub fn hello_frame(&self) -> WireFrame {
        let initial_attach_size =
            if self.viewport_geometry.is_some() && self.client_kind.is_desktop() {
                let (cols, rows, cell_w_px, cell_h_px) =
                    self.compute_grid_for_banner(self.active_tab_has_exit_banner());
                Some(TabGridSize {
                    cols,
                    rows,
                    cell_w_px,
                    cell_h_px,
                })
            } else {
                None
            };
        WireFrame::client_control(&ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: self.client_kind,
            vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(self.dark_appearance),
            supports_compression: self.is_remote,
            initial_attach_size,
        })
        .expect("Hello serializes cleanly")
    }

    pub fn dirty_gen(&self) -> u64 {
        self.dirty_gen
    }

    pub fn config_gen(&self) -> u64 {
        self.config_gen
    }

    /// Monotonic base instant used to compute tab agent status icon animation frames.
    pub fn anim_epoch(&self) -> Instant {
        self.anim_epoch
    }

    fn viewed_workspace_tab_metas(&self) -> impl Iterator<Item = &TabMeta> {
        let ws = self
            .viewed_workspace_id
            .as_deref()
            .and_then(|ws_id| self.workspaces.iter().find(|w| w.id == ws_id));
        ws.into_iter()
            .flat_map(|ws| ws.tab_ids.iter())
            .filter_map(|tid| self.tabs.get(tid))
    }


    pub fn reset_cursor_blink_epoch_at(&mut self, now: Instant) {
        self.cursor_blink_epoch = now;
    }

    pub fn power_tier(&self) -> PowerTier {
        self.power_tier
    }

    pub fn set_power_tier(&mut self, tier: PowerTier) -> bool {
        if self.power_tier != tier {
            self.power_tier = tier;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    pub fn active_scroll_offset_px(&self) -> f32 {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .map_or(0.0, |r| r.scroll_offset_px)
    }

    pub fn tab_has_exit_banner(&self, tab_id: &str) -> bool {
        self.tabs
            .get(tab_id)
            .is_some_and(|t| matches!(t.exit_state, TabExitState::ExitedAbnormal { .. }))
    }

    pub fn active_tab_has_exit_banner(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .is_some_and(|tid| self.tab_has_exit_banner(tid))
    }

    /// Returns whether the tab that [`Self::select_workspace`] would activate for `ws_id`
    /// currently displays an abnormal-exit banner.
    pub fn workspace_target_tab_has_exit_banner(&self, ws_id: &str) -> bool {
        let target_tab = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|ws| {
                ws.last_active_tab_id
                    .as_deref()
                    .filter(|tid| ws.tab_ids.iter().any(|id| id == tid))
                    .or_else(|| ws.tab_ids.first().map(String::as_str))
            });
        target_tab.is_some_and(|tid| self.tab_has_exit_banner(tid))
    }

    pub fn is_active_mouse_or_alt_screen(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| {
                let t = r.vt.terminal();
                t.is_alt_screen() || t.is_mouse_tracking_enabled()
            })
    }

    fn has_active_smooth_scroll(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| r.smooth_scroll_target_rem_px.abs() >= 0.01)
    }

    /// Drains any pending UI side-effect actions (such as notification slot withdrawals)
    /// queued by synchronous view methods whose signatures return `Vec<WireFrame>` or `bool`.
    pub fn drain_pending_actions(&mut self) -> Vec<ClientAction> {
        std::mem::take(&mut self.pending_actions)
    }


    pub fn pending_delete_workspace(&self) -> Option<&str> {
        self.overlays.pending_delete_workspace()
    }

    pub fn icon_picker_workspace(&self) -> Option<&str> {
        self.overlays.icon_picker_workspace()
    }

    pub fn pending_stop_server_confirm(&self) -> bool {
        self.overlays.pending_stop_server_confirm()
    }

    pub fn new_tab_press(&self) -> Option<&NewTabPressState> {
        self.overlays.new_tab_press()
    }

    pub fn ssh_popover_selected_index(&self) -> usize {
        self.overlays.ssh_popover_selected_index()
    }

    pub fn ssh_popover_scroll_offset(&self) -> usize {
        self.overlays.ssh_popover_scroll_offset()
    }

    pub fn mark_dirty(&mut self) {
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn mark_config_dirty(&mut self) {
        self.config_gen = self.config_gen.saturating_add(1);
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn set_hovered_target(&mut self, target: Option<HitTarget>) -> bool {
        let submenu_changed = self.overlays.hover_context_menu(target.as_ref());
        if self.hovered_target != target || submenu_changed {
            self.hovered_target = target;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    pub fn hovered_target(&self) -> Option<&HitTarget> {
        self.hovered_target.as_ref()
    }

    pub fn server_instance_id(&self) -> Option<&str> {
        self.last_server_instance_id.as_deref()
    }

    /// Returns the 0..63 preset icon index of this window's active workspace,
    /// matching `chrome::build_layout`'s fallback to the first workspace.
    pub fn active_workspace_icon_index(&self) -> Option<u8> {
        let active_ws = self
            .viewed_workspace_id
            .as_deref()
            .and_then(|id| self.workspaces.iter().find(|w| w.id == id))
            .or_else(|| self.workspaces.first())?;
        Some(workspace_icon_index(&active_ws.icon))
    }


    /// Synchronizes whether an OS IME composition preedit is active for the terminal viewport.
    /// Activating IME immediately resets the active tab's local echo predictor back to `Probing`.
    pub(crate) fn terminal_ime_active(&self) -> bool {
        self.terminal_ime_active
    }

    pub fn set_terminal_ime_active(&mut self, active: bool) {
        if self.terminal_ime_active == active {
            return;
        }
        self.terminal_ime_active = active;
        if active
            && let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
            && replica.local_echo.reset_to_probing()
        {
            self.mark_dirty();
        }
    }

    /// Returns the earliest deadline at which an active tab's unconfirmed local-echo
    /// prediction or probe expires, or `None` when local echo is idle/disabled.
    pub fn local_echo_expiry_deadline(&self) -> Option<Instant> {
        if !self.is_remote || !self.local_config.remote.local_echo {
            return None;
        }
        let tab_id = self.viewed_tab_id.as_deref()?;
        let replica = self.replicas.get(tab_id)?;
        replica.local_echo.expiry_deadline()
    }

    /// Expires stale unconfirmed local-echo predictions/probes at `now`.
    /// Returns `true` when visible predicted cells were cleared and a redraw is needed.
    pub fn expire_local_echo_if_due(&mut self, now: Instant) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let changed = replica.local_echo.expire_if_due(now);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// Returns the active tab's current Confirm-First local echo mode (if a replica exists).
    pub fn active_local_echo_mode(&self) -> Option<EchoMode> {
        let tab_id = self.viewed_tab_id.as_deref()?;
        self.replicas.get(tab_id).map(|r| r.local_echo.mode())
    }

    /// Resolves the concrete shell syntax family for `tab_id` using live foreground process,
    /// server-reported tab shell, configured local shell, and OS fallback (P2-6 & P2-7).
    pub fn shell_flavor_for_tab(&self, tab_id: &str) -> dorat_core::attachment::ShellFlavor {
        use dorat_core::attachment::{ShellFlavor, ShellOs};
        let tab = self.tabs.get(tab_id);
        let fg = tab.and_then(|t| t.runtime_status.foreground_process.as_deref());
        let tab_shell = tab.and_then(|t| t.shell.as_deref());
        let cfg_shell = if self.is_remote {
            self.remote_host_config
                .as_ref()
                .and_then(|r| r.shell.as_deref())
        } else {
            self.local_config.shell.as_deref()
        };
        let fallback_os = if self.is_remote {
            ShellOs::from_server_os(self.server_os.as_deref())
        } else {
            ShellOs::current()
        };
        let env_shell = if !self.is_remote && fallback_os == ShellOs::Posix {
            std::env::var("SHELL").ok()
        } else {
            None
        };
        ShellFlavor::resolve_for_tab(
            fg,
            tab_shell,
            cfg_shell.or(env_shell.as_deref()),
            fallback_os,
        )
    }

    /// Returns the total number of live `dorat_vt::Terminal` replicas held by this window
    /// (always `<= MAX_LIVE_REPLICAS`, i.e. `<= 3`).
    pub fn live_replica_count(&self) -> usize {
        self.replicas.len()
    }

    pub fn background_lru_len(&self) -> usize {
        self.background_lru.len()
    }

    pub fn has_replica(&self, tab_id: &str) -> bool {
        self.replicas.contains_key(tab_id)
    }

    pub fn replica_last_seq(&self, tab_id: &str) -> Option<u64> {
        self.replicas.get(tab_id).map(|r| r.last_seq)
    }

    pub fn replica_terminal(&self, tab_id: &str) -> Option<&Terminal> {
        self.replicas.get(tab_id).map(|r| r.vt.terminal())
    }

    pub fn prefer_snapshot(&self) -> bool {
        !self.vt_build_mismatch
    }

    /// Converts the resolved local `GhosttyTheme` into `dorat_vt::ThemeColors`.
    pub fn vt_theme_colors(&self) -> ThemeColors {
        let mut palette = [dorat_vt::Rgb::default(); 256];
        for (i, c) in self.resolved_theme.palette.iter().enumerate() {
            palette[i] = dorat_vt::Rgb::new(c.r, c.g, c.b);
        }
        ThemeColors {
            fg: dorat_vt::Rgb::new(
                self.resolved_theme.foreground.r,
                self.resolved_theme.foreground.g,
                self.resolved_theme.foreground.b,
            ),
            bg: dorat_vt::Rgb::new(
                self.resolved_theme.background.r,
                self.resolved_theme.background.g,
                self.resolved_theme.background.b,
            ),
            cursor: self
                .resolved_theme
                .cursor_color
                .map(|c| dorat_vt::Rgb::new(c.r, c.g, c.b)),
            palette,
            is_dark: self.resolved_theme.is_dark(),
        }
    }


    pub(crate) fn is_capturing_text_input(&self) -> bool {
        self.overlays.inline_tab_rename().is_some()
            || self.overlays.modal().focused_text_field().is_some()
            || self.is_search_bar_focused()
    }

    pub(crate) fn is_capturing_input_modal(&self) -> bool {
        self.overlays.inline_tab_rename().is_some()
            || self.overlays.modal().is_open()
            || self.overlays.context_menu().is_some()
    }

    /// True whenever foreground UI modes (modals, context menu, inline rename, focused
    /// Search Bar, or Selection Mode) block raw PTY key/text/attachment input.
    pub(crate) fn is_blocking_terminal_input(&self) -> bool {
        self.is_capturing_input_modal()
            || self.is_search_bar_focused()
            || self.is_selection_mode_active()
    }

    pub(crate) fn is_recording_shortcut(&self) -> bool {
        self.overlays.modal().is_recording_shortcut()
    }

    pub fn is_command_palette_open(&self) -> bool {
        matches!(*self.overlays.modal(), ActiveModal::CommandPalette { .. })
    }

    fn is_remote_status_visible(&self) -> bool {
        matches!(
            *self.overlays.modal(),
            ActiveModal::Settings {
                category: SettingsCategory::Remote,
                ..
            }
        ) || self.overlays.popover() == PopoverKind::Settings
    }

    /// Returns `true` ONLY when a local client currently has `Settings -> Remote` open
    /// and the Cloudflare Quick Tunnel is `Connected`, enabling demand-only 3s RTT polling.
    pub fn needs_remote_rtt_poll(&self) -> bool {
        !self.is_remote
            && matches!(
                *self.overlays.modal(),
                ActiveModal::Settings {
                    category: SettingsCategory::Remote,
                    ..
                }
            )
            && matches!(self.remote_tunnel, RemoteTunnelState::Connected { .. })
    }


    pub fn set_available_fonts(&mut self, fonts: Vec<String>) {
        let ordered = order_available_fonts(fonts, &self.local_config.font_family);
        self.available_fonts = ordered.clone();
        if let Some(ActiveModal::FontBrowser {
            target: FontBrowserTarget::Terminal,
            available_fonts,
            ..
        }) = self.overlays.open_modal_mut()
        {
            *available_fonts = ordered;
            self.mark_dirty();
        }
    }

    pub fn set_available_all_fonts(&mut self, fonts: Vec<String>) {
        let ordered = order_available_fonts(fonts, &self.local_config.ui_font_family);
        self.available_all_fonts = ordered.clone();
        if let Some(ActiveModal::FontBrowser {
            target: FontBrowserTarget::Ui,
            available_fonts,
            ..
        }) = self.overlays.open_modal_mut()
        {
            *available_fonts = ordered;
            self.mark_dirty();
        }
    }

    /// Records measured logical UI font metrics (`ui_cell_w`, `ui_cell_h` in pt) from the GPU
    /// UI font atlas, bumping `dirty_gen` and returning `true` when they meaningfully changed.
    pub fn set_ui_font_metrics(&mut self, ui_cell_w: f32, ui_cell_h: f32) -> bool {
        if !ui_cell_w.is_finite()
            || !ui_cell_h.is_finite()
            || ui_cell_w <= 0.0
            || ui_cell_h <= 0.0
        {
            return false;
        }
        self.set_ui_font_metrics_table(UiFontMetrics::fallback(ui_cell_w, ui_cell_h))
    }

    /// Records the full measured per-character logical advance table for the active UI font,
    /// bumping `dirty_gen` and returning `true` whenever metrics or advance table hash changed.
    pub fn set_ui_font_metrics_table(&mut self, metrics: UiFontMetrics) -> bool {
        if !metrics.cell_w.is_finite()
            || !metrics.cell_h.is_finite()
            || metrics.cell_w <= 0.0
            || metrics.cell_h <= 0.0
        {
            return false;
        }
        let changed = (self.ui_cell_w - metrics.cell_w).abs() > 0.005
            || (self.ui_cell_h - metrics.cell_h).abs() > 0.005
            || self.ui_font_metrics.metrics_hash() != metrics.metrics_hash();
        self.ui_cell_w = metrics.cell_w;
        self.ui_cell_h = metrics.cell_h;
        self.ui_font_metrics = Arc::new(metrics);
        self.ui_metrics_measured_for_size = Some(self.local_config.ui_font_size);
        if changed {
            self.mark_dirty();
        }
        changed
    }

}

fn zeroize_string(mut s: String) {
    // SAFETY: `s` is owned exclusively and immediately dropped after overwriting its buffer.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    drop(s);
}


fn default_font_list(current_font: &str) -> Vec<String> {
    order_available_fonts(
        [
            "Cascadia Mono".to_string(),
            "Consolas".to_string(),
            "Menlo".to_string(),
            "SF Mono".to_string(),
        ],
        current_font,
    )
}
