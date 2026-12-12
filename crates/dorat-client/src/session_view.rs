//! Pure synchronous client window session state machine (`WindowSessionView`).
//!
//! Owns independent per-window view selection (Decision 2A), visible-tab + bounded LRU
//! `dorat_vt::Terminal` replicas (`<= 3` total live replicas: 1 visible + 2 background LRU),
//! protocol version & VT build skew detection, record-aligned snapshot restoration with
//! immediate local theme `.default` override (Decision 4A), Decision 3 desktop auto-resize,
//! and inverse-scaled mouse/key/paste encoding.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::config::Config;
use dorat_core::grid::{
    MIN_COLS, MIN_ROWS, ViewportTransform, compute_desktop_target_grid, compute_viewport_transform,
    inverse_map_point,
};
use dorat_core::icons::normalize_workspace_icon_id;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ProtocolError, ResizeReason, ServerControl,
    SnapshotPhase, TabGridSize, WireFrame,
};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, derive_chrome_palette, list_available_themes, resolve_theme_spec,
};
use dorat_core::workspace::{TabExitState, TabId, TabMeta, Workspace, WorkspaceId};
use dorat_vt::{
    KeyEncoder, KeyInput, Mods, MouseAction, MouseButton, MouseEncoder, MouseInput, RenderFrame,
    RenderState, SnapshotRestore, Terminal, TerminalConfig, ThemeColors, VtError, encode_paste,
};
use thiserror::Error;

use crate::chrome::{
    ChromeLayout, ChromeViewState, HitTarget, PlatformChrome, PopoverKind, TopBarMetrics,
};
use crate::render_scene::{SceneFrame, build_scene};
use crate::runtime::ClientAction;

/// Maximum number of background (non-visible) tab VT replicas kept warm in LRU.
pub const MAX_BACKGROUND_LRU_REPLICAS: usize = 2;
/// Maximum total live VT replicas per window (`1` visible + `2` background LRU).
pub const MAX_LIVE_REPLICAS: usize = 1 + MAX_BACKGROUND_LRU_REPLICAS;
/// Maximum safety hold duration for DEC Mode 2026 Synchronized Output (BSU/ESU).
pub const SYNC_OUTPUT_MAX_HOLD: Duration = Duration::from_millis(150);
const DEFAULT_CONTINUATION_MAX_BYTES: usize = 65536;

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
#[derive(Debug, Default)]
pub struct ViewEffects {
    pub outbound: Vec<WireFrame>,
    pub actions: Vec<ClientAction>,
}

impl ViewEffects {
    fn push_control(&mut self, msg: &ClientControl) {
        if let Ok(frame) = WireFrame::client_control(msg) {
            self.outbound.push(frame);
        }
    }
}

enum ReplicaVt {
    Restoring(SnapshotRestore),
    Live(Terminal),
    Transitioning,
}

impl ReplicaVt {
    fn terminal(&self) -> &Terminal {
        match self {
            Self::Restoring(r) => r.terminal(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }

    fn terminal_mut(&mut self) -> &mut Terminal {
        match self {
            Self::Restoring(r) => r.terminal_mut(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }
}

struct TabReplica {
    vt: ReplicaVt,
    render_state: RenderState,
    key_encoder: KeyEncoder,
    mouse_encoder: MouseEncoder,
    last_seq: u64,
    active_sync_id: Option<u64>,
    cols: u16,
    rows: u16,
    cell_w_px: u32,
    cell_h_px: u32,
    selection: Option<((u16, u16), (u16, u16))>,
    selecting_drag: bool,
    viewport_scroll_offset: usize,
    last_frame: Option<RenderFrame>,
    render_dirty: bool,
}

impl TabReplica {
    fn from_snapshot_restore(
        restore: SnapshotRestore,
        sync_id: u64,
        snapshot_seq: u64,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<Self, VtError> {
        let (cols, rows) = restore.terminal().size();
        let render_state = RenderState::new()?;
        let mut key_encoder = KeyEncoder::new()?;
        let mut mouse_encoder = MouseEncoder::new()?;
        key_encoder.sync_from_terminal(restore.terminal());
        mouse_encoder.sync_from_terminal(restore.terminal());
        Ok(Self {
            vt: ReplicaVt::Restoring(restore),
            render_state,
            key_encoder,
            mouse_encoder,
            last_seq: snapshot_seq,
            active_sync_id: Some(sync_id),
            cols,
            rows,
            cell_w_px: cell_w_px.max(1),
            cell_h_px: cell_h_px.max(1),
            selection: None,
            selecting_drag: false,
            viewport_scroll_offset: 0,
            last_frame: None,
            render_dirty: true,
        })
    }

    fn from_live_terminal(
        term: Terminal,
        sync_id: Option<u64>,
        seq: u64,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<Self, VtError> {
        let (cols, rows) = term.size();
        let render_state = RenderState::new()?;
        let mut key_encoder = KeyEncoder::new()?;
        let mut mouse_encoder = MouseEncoder::new()?;
        key_encoder.sync_from_terminal(&term);
        mouse_encoder.sync_from_terminal(&term);
        Ok(Self {
            vt: ReplicaVt::Live(term),
            render_state,
            key_encoder,
            mouse_encoder,
            last_seq: seq,
            active_sync_id: sync_id,
            cols,
            rows,
            cell_w_px: cell_w_px.max(1),
            cell_h_px: cell_h_px.max(1),
            selection: None,
            selecting_drag: false,
            viewport_scroll_offset: 0,
            last_frame: None,
            render_dirty: true,
        })
    }

    fn promote_to_live_if_restoring(&mut self) {
        if matches!(self.vt, ReplicaVt::Restoring(_)) {
            let prev = std::mem::replace(&mut self.vt, ReplicaVt::Transitioning);
            if let ReplicaVt::Restoring(mut sr) = prev {
                sr.finish_history();
                self.vt = ReplicaVt::Live(sr.into_terminal());
            }
        }
    }

    fn render_frame(&mut self) -> Result<&RenderFrame, VtError> {
        if self.render_dirty || self.last_frame.is_none() {
            let frame = self.render_state.update(self.vt.terminal())?;
            self.last_frame = Some(frame);
            self.render_dirty = false;
        }
        Ok(self.last_frame.as_ref().expect("last_frame populated"))
    }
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
    pub conpty_fallback: bool,
    pub remote_listening: Option<String>,
    pub connected_clients: usize,

    pub client_kind: ClientKind,
    pub connected: bool,
    pub client_id: Option<u64>,
    pub server_version: Option<String>,
    pub server_pid: Option<u32>,
    pub remote_host_label: Option<String>,

    pub resize_pull_scrollback: bool,
    pub scrollback_max_bytes: usize,
    pub continuation_max_bytes: usize,

    pub workspaces: Vec<Workspace>,
    pub tabs: HashMap<TabId, TabMeta>,
    pub tab_sizes: BTreeMap<TabId, TabGridSize>,

    pub local_config: Config,
    pub dark_appearance: bool,
    pub resolved_theme: GhosttyTheme,
    pub chrome_palette: ChromePalette,
    pub available_themes: Vec<String>,
    pub active_popover: PopoverKind,
    pub pending_delete_workspace: Option<WorkspaceId>,
    pub icon_picker_workspace: Option<WorkspaceId>,
    pub pending_stop_server_confirm: bool,
    pub status_message: Option<String>,
    pub metrics: TopBarMetrics,

    hovered_target: Option<HitTarget>,
    extra_theme_dirs: Vec<PathBuf>,
    last_view_px: (f32, f32),
    last_cell_px: (f32, f32),
    last_sent_resize: Option<(TabId, u16, u16, u32, u32)>,
    last_server_instance_id: Option<String>,
    last_server_pid: Option<u32>,
    had_any_workspace: bool,
    attached_tab_id: Option<TabId>,
    replicas: HashMap<TabId, TabReplica>,
    background_lru: VecDeque<TabId>,
    sync_hold: SyncOutputHold,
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

        Self {
            viewed_workspace_id: None,
            viewed_tab_id: None,
            focused: true,
            is_remote,
            version_skew_notice: false,
            conpty_fallback: false,
            remote_listening: None,
            connected_clients: 0,
            client_kind,
            connected: false,
            client_id: None,
            server_version: None,
            server_pid: None,
            remote_host_label,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            scrollback_max_bytes: local_config.scrollback_max_bytes,
            continuation_max_bytes: DEFAULT_CONTINUATION_MAX_BYTES,
            workspaces: Vec::new(),
            tabs: HashMap::new(),
            tab_sizes: BTreeMap::new(),
            local_config,
            dark_appearance,
            resolved_theme,
            chrome_palette,
            available_themes,
            active_popover: PopoverKind::None,
            pending_delete_workspace: None,
            icon_picker_workspace: None,
            pending_stop_server_confirm: false,
            status_message: None,
            metrics: TopBarMetrics::default(),
            hovered_target: None,
            extra_theme_dirs: Vec::new(),
            last_view_px: (1024.0, 720.0),
            last_cell_px: (8.0, 16.0),
            last_sent_resize: None,
            last_server_instance_id: None,
            last_server_pid: None,
            had_any_workspace: false,
            attached_tab_id: None,
            replicas: HashMap::new(),
            background_lru: VecDeque::new(),
            sync_hold: SyncOutputHold::None,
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
        self.extra_theme_dirs.clear();
        if let Some(parent) = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            self.extra_theme_dirs.push(parent.join("themes"));
        }
        self.reapply_local_theme();
    }

    pub fn extra_theme_dirs(&self) -> &[PathBuf] {
        &self.extra_theme_dirs
    }

    pub fn hello_frame(&self) -> WireFrame {
        WireFrame::client_control(&ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: self.client_kind,
            vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(self.dark_appearance),
        })
        .expect("Hello serializes cleanly")
    }

    pub fn dirty_gen(&self) -> u64 {
        self.dirty_gen
    }

    pub fn config_gen(&self) -> u64 {
        self.config_gen
    }

    pub fn mark_dirty(&mut self) {
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn mark_config_dirty(&mut self) {
        self.config_gen = self.config_gen.saturating_add(1);
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn set_hovered_target(&mut self, target: Option<HitTarget>) -> bool {
        if self.hovered_target != target {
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

    /// Toggles the inline 64-icon picker for `ws_id` inside the Workspace popover.
    pub fn toggle_workspace_icon_picker(&mut self, ws_id: WorkspaceId) {
        if self.icon_picker_workspace.as_deref() == Some(ws_id.as_str()) {
            self.icon_picker_workspace = None;
        } else {
            self.icon_picker_workspace = Some(ws_id);
            self.pending_delete_workspace = None;
        }
        self.mark_dirty();
    }

    /// Applies a chosen preset workspace icon, emitting `ClientControl::UpdateWorkspace`
    /// and closing the inline icon picker.
    pub fn select_workspace_icon(&mut self, ws_id: WorkspaceId, icon_id: &str) -> Vec<WireFrame> {
        let normalized = normalize_workspace_icon_id(icon_id);
        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
            workspace_id: ws_id.clone(),
            name: None,
            color: None,
            icon: Some(normalized.to_string()),
        }) {
            outbound.push(frame);
        }
        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == ws_id) {
            ws.icon = normalized.to_string();
        }
        self.icon_picker_workspace = None;
        self.mark_dirty();
        outbound
    }

    fn active_terminal_sync_output_enabled(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| r.vt.terminal().is_synchronized_output_enabled())
    }

    fn refresh_active_sync_hold(&mut self, now: Instant) {
        if self.active_terminal_sync_output_enabled() {
            match self.sync_hold {
                SyncOutputHold::None => {
                    self.sync_hold = SyncOutputHold::Holding { since: now };
                }
                SyncOutputHold::Holding { since } => {
                    if now.saturating_duration_since(since) >= SYNC_OUTPUT_MAX_HOLD {
                        self.sync_hold = SyncOutputHold::TimedOut;
                    }
                }
                SyncOutputHold::TimedOut => {}
            }
        } else {
            self.sync_hold = SyncOutputHold::None;
        }
    }

    /// Returns `true` while DEC Mode 2026 Synchronized Output is active on the viewed tab
    /// and still within the `150ms` safety deadline.
    pub fn is_sync_output_held(&mut self, now: Instant) -> bool {
        self.refresh_active_sync_hold(now);
        matches!(self.sync_hold, SyncOutputHold::Holding { .. })
    }

    /// Returns the instant at which an active DEC Mode 2026 hold will expire, or `None`.
    pub fn sync_hold_deadline_at(&mut self, now: Instant) -> Option<Instant> {
        self.refresh_active_sync_hold(now);
        match self.sync_hold {
            SyncOutputHold::Holding { since } => Some(since + SYNC_OUTPUT_MAX_HOLD),
            SyncOutputHold::None | SyncOutputHold::TimedOut => None,
        }
    }

    pub fn sync_hold_deadline(&mut self) -> Option<Instant> {
        self.sync_hold_deadline_at(Instant::now())
    }

    pub(crate) fn expire_sync_hold_if_due(&mut self, now: Instant) -> bool {
        let was_holding = matches!(self.sync_hold, SyncOutputHold::Holding { .. });
        self.refresh_active_sync_hold(now);
        was_holding && !matches!(self.sync_hold, SyncOutputHold::Holding { .. })
    }

    pub fn last_viewport_metrics(&self) -> ((f32, f32), (f32, f32)) {
        (self.last_view_px, self.last_cell_px)
    }

    pub fn set_viewport_metrics(&mut self, view_px: (f32, f32), cell_px: (f32, f32)) {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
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
        !self.version_skew_notice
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

    /// Called when the underlying transport disconnects before automatic reconnect.
    pub fn on_disconnected(&mut self) {
        self.connected = false;
        self.attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.mark_dirty();
    }

    fn is_tab_subscribed(&self, tab_id: &str) -> bool {
        self.viewed_tab_id.as_deref() == Some(tab_id)
            || self.background_lru.iter().any(|id| id == tab_id)
    }

    fn handle_seq_gap(&mut self, tab_id: &str, effects: &mut ViewEffects) {
        self.replicas.remove(tab_id);
        self.remove_from_lru(tab_id);
        if self.attached_tab_id.as_deref() == Some(tab_id) {
            self.attached_tab_id = None;
        }
        if self.viewed_tab_id.as_deref() == Some(tab_id) {
            self.sync_hold = SyncOutputHold::None;
            self.emit_attach_for_tab_with_snapshot(
                tab_id,
                None,
                self.prefer_snapshot(),
                &mut effects.outbound,
            );
            self.attached_tab_id = Some(tab_id.to_string());
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
        } else {
            effects.push_control(&ClientControl::DetachTab {
                tab_id: tab_id.to_string(),
            });
        }
    }

    /// Processes a single `WireFrame` received from `dorat server`.
    pub fn handle_server_frame(&mut self, frame: WireFrame) -> Result<ViewEffects, ClientViewError> {
        let mut effects = ViewEffects::default();

        match frame {
            WireFrame::ControlJson(_) => {
                if let Some(ctrl) = frame.parse_server_control()? {
                    self.handle_server_control(ctrl, &mut effects)?;
                }
            }
            WireFrame::PtyOutput { tab_id, seq, data } => {
                let gap = self
                    .replicas
                    .get(&tab_id)
                    .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyOutput sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id) {
                    if seq <= replica.last_seq {
                        return Ok(effects);
                    }
                    let prev_scrollback = replica.vt.terminal().scrollback_rows();
                    replica.vt.terminal_mut().vt_write(&data);
                    let new_scrollback = replica.vt.terminal().scrollback_rows();
                    if replica.viewport_scroll_offset > 0 {
                        if new_scrollback == 0 {
                            replica.viewport_scroll_offset = 0;
                        } else if new_scrollback > prev_scrollback {
                            replica.viewport_scroll_offset = replica
                                .viewport_scroll_offset
                                .saturating_add(new_scrollback - prev_scrollback)
                                .min(new_scrollback);
                        } else {
                            replica.viewport_scroll_offset =
                                replica.viewport_scroll_offset.min(new_scrollback);
                        }
                    }
                    replica.last_seq = seq;
                    replica.render_dirty = true;
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.refresh_active_sync_hold(Instant::now());
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::PtyResizeEvent {
                tab_id,
                seq,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            } => {
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }

                let gap = seq > 0
                    && self
                        .replicas
                        .get(&tab_id)
                        .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyResizeEvent sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && (seq > replica.last_seq
                        || (seq == 0 && (replica.cols != cols || replica.rows != rows)))
                {
                    let _ = replica.vt.terminal_mut().resize(
                        cols.max(1),
                        rows.max(1),
                        cell_w_px.max(1),
                        cell_h_px.max(1),
                    );
                    replica.cols = cols;
                    replica.rows = rows;
                    replica.cell_w_px = cell_w_px.max(1);
                    replica.cell_h_px = cell_h_px.max(1);
                    let new_scrollback = replica.vt.terminal().scrollback_rows();
                    replica.viewport_scroll_offset =
                        replica.viewport_scroll_offset.min(new_scrollback);
                    if seq > replica.last_seq {
                        replica.last_seq = seq;
                    }
                    replica.render_dirty = true;
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::SnapshotChunk {
                tab_id,
                sync_id,
                snapshot_seq,
                phase,
                data,
            } => {
                self.handle_snapshot_chunk(tab_id, sync_id, snapshot_seq, phase, &data, &mut effects)?;
            }
            WireFrame::FormatterSync {
                tab_id,
                sync_id,
                seq,
                cols,
                rows,
                data,
            } => {
                self.handle_formatter_sync(tab_id, sync_id, seq, cols, rows, &data, &mut effects)?;
            }
            WireFrame::PtyInput { .. } => {}
        }

        Ok(effects)
    }

    fn handle_server_control(
        &mut self,
        ctrl: ServerControl,
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        match ctrl {
            ServerControl::Welcome {
                protocol_version,
                vt_build_id,
                server_version,
                server_pid,
                server_instance_id,
                resize_pull_scrollback,
                scrollback_max_bytes,
                continuation_max_bytes,
                is_local,
                conpty_fallback,
                client_id,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ClientViewError::ProtocolVersionMismatch {
                        expected: PROTOCOL_VERSION,
                        actual: protocol_version,
                    });
                }

                let instance_changed = !server_instance_id.is_empty()
                    && self
                        .last_server_instance_id
                        .as_deref()
                        .is_some_and(|prev| !prev.is_empty() && prev != server_instance_id);
                let pid_changed = self
                    .last_server_pid
                    .is_some_and(|prev| prev != server_pid);
                let server_restarted = instance_changed || pid_changed;

                self.connected = true;
                self.client_id = Some(client_id);
                self.server_version = Some(server_version);
                self.server_pid = Some(server_pid);
                self.last_server_pid = Some(server_pid);
                if !server_instance_id.is_empty() {
                    self.last_server_instance_id = Some(server_instance_id);
                } else if pid_changed {
                    self.last_server_instance_id = None;
                }
                self.resize_pull_scrollback = resize_pull_scrollback;
                self.scrollback_max_bytes = scrollback_max_bytes;
                self.continuation_max_bytes = if continuation_max_bytes > 0 {
                    continuation_max_bytes
                } else {
                    DEFAULT_CONTINUATION_MAX_BYTES
                };
                self.is_remote = !is_local || !self.client_kind.is_local();
                self.conpty_fallback = conpty_fallback;
                self.version_skew_notice = vt_build_id != dorat_vt::vt_build_id();
                self.attached_tab_id = None;
                self.last_sent_resize = None;

                if server_restarted {
                    tracing::info!(
                        server_pid,
                        server_instance_id = self.last_server_instance_id.as_deref().unwrap_or(""),
                        "server restart detected on Welcome; wiping stale replicas"
                    );
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(tab_id) = self.viewed_tab_id.clone() {
                        self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                        self.attached_tab_id = Some(tab_id);
                    }
                } else {
                    // Re-apply authoritative Welcome options onto any warm replicas.
                    for replica in self.replicas.values_mut() {
                        let term = replica.vt.terminal_mut();
                        let _ = term.set_resize_pull_scrollback(self.resize_pull_scrollback);
                        let _ = term.set_scrollback_max_bytes(self.scrollback_max_bytes);
                        let _ = term.set_continuation_max_bytes(self.continuation_max_bytes);
                    }
                }

                self.mark_dirty();
                effects.push_control(&ClientControl::QueryServerStatus);
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes,
            } => {
                if !workspaces.is_empty() {
                    self.had_any_workspace = true;
                }
                self.workspaces = workspaces;
                self.tabs = tabs.into_iter().map(|t| (t.id.clone(), t)).collect();
                self.tab_sizes = tab_sizes;

                if let Some(picker_ws) = self.icon_picker_workspace.as_deref()
                    && !self.workspaces.iter().any(|w| w.id == picker_ws)
                {
                    self.icon_picker_workspace = None;
                }
                if let Some(del_ws) = self.pending_delete_workspace.as_deref()
                    && !self.workspaces.iter().any(|w| w.id == del_ws)
                {
                    self.pending_delete_workspace = None;
                }

                // Prune dead replicas no longer present on the server.
                self.replicas.retain(|tid, _| self.tabs.contains_key(tid));
                self.background_lru.retain(|tid| self.tabs.contains_key(tid));

                // Independent per-window view selection (Decision 2A).
                let ws_still_exists = self
                    .viewed_workspace_id
                    .as_deref()
                    .is_some_and(|id| self.workspaces.iter().any(|w| w.id == id));
                if !ws_still_exists {
                    self.viewed_workspace_id = self.workspaces.first().map(|w| w.id.clone());
                }

                if self.workspaces.is_empty() {
                    self.viewed_workspace_id = None;
                    self.viewed_tab_id = None;
                    self.attached_tab_id = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    if !self.is_remote && self.had_any_workspace {
                        effects.actions.push(ClientAction::CloseWindow);
                    }
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                    return Ok(());
                }

                let desired_tab = self
                    .viewed_workspace_id
                    .as_deref()
                    .and_then(|wid| self.workspaces.iter().find(|w| w.id == wid))
                    .and_then(|ws| {
                        if let Some(cur) = self.viewed_tab_id.as_deref()
                            && ws.tab_ids.iter().any(|id| id == cur)
                        {
                            return Some(cur.to_string());
                        }
                        if let Some(last) = ws.last_active_tab_id.as_deref()
                            && ws.tab_ids.iter().any(|id| id == last)
                        {
                            return Some(last.to_string());
                        }
                        ws.tab_ids.first().cloned()
                    });

                let tab_changed = desired_tab != self.viewed_tab_id;
                if tab_changed {
                    let prev_tab = self.viewed_tab_id.take();
                    self.viewed_tab_id = desired_tab.clone();
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(old_id) = prev_tab {
                        if self.replicas.contains_key(&old_id) {
                            self.push_background_lru(old_id, &mut effects.outbound);
                        } else if self.attached_tab_id.as_deref() == Some(old_id.as_str()) {
                            effects.push_control(&ClientControl::DetachTab { tab_id: old_id });
                        }
                    }
                    if let Some(new_id) = desired_tab.as_deref() {
                        self.remove_from_lru(new_id);
                    }
                    self.refresh_active_sync_hold(Instant::now());
                }

                if let Some(tab_id) = self.viewed_tab_id.clone() {
                    let needs_attach = self.attached_tab_id.as_deref() != Some(tab_id.as_str())
                        || !self.replicas.contains_key(&tab_id);
                    if needs_attach {
                        self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                        if self.focused {
                            effects.push_control(&ClientControl::SetFocus {
                                tab_id: Some(tab_id.clone()),
                                focused: true,
                            });
                        }
                        self.attached_tab_id = Some(tab_id);
                    }
                } else {
                    self.attached_tab_id = None;
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabResized {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                seq: _,
            } => {
                // Control-plane `TabResized` is strictly metadata-only: NEVER call
                // `replica.vt.terminal_mut().resize(...)` out-of-band here! Only ordered
                // data-plane frames (`PtyResizeEvent`, `SnapshotPhase::Ready`, `FormatterSync`)
                // may resize a live replica VT.
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }
                if self.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                    && !self.replicas.contains_key(&tab_id)
                {
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::TabExited {
                tab_id,
                code,
                signal,
                auto_closed,
            } => {
                if auto_closed {
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    self.tabs.remove(&tab_id);
                    for ws in &mut self.workspaces {
                        ws.tab_ids.retain(|id| id != &tab_id);
                    }
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                    }
                } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.exit_state = TabExitState::ExitedAbnormal { code, signal };
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabAttention { tab_id, attention } => {
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.attention = attention;
                }
                if attention {
                    effects.actions.push(ClientAction::Bell);
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::DesktopNotification {
                tab_id: _,
                title,
                body,
            } => {
                effects.actions.push(ClientAction::Notify { title, body });
            }
            ServerControl::ClipboardWrite { tab_id: _, text } => {
                effects.actions.push(ClientAction::CopyClipboard(text));
            }
            ServerControl::ResyncRequired { tab_id, .. } => {
                if tab_id.is_empty() {
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.attached_tab_id = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(viewed) = self.viewed_tab_id.clone() {
                        self.emit_attach_for_tab(&viewed, None, &mut effects.outbound);
                        self.attached_tab_id = Some(viewed);
                    }
                } else {
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                        self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                        self.attached_tab_id = Some(tab_id);
                    }
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::OpenNewWindow => {
                effects.actions.push(ClientAction::OpenNewWindow);
            }
            ServerControl::ServerStatusReport {
                local_clients,
                remote_clients,
                remote_enabled,
                remote_listen_addr,
                conpty_fallback,
                ..
            } => {
                self.connected_clients = local_clients + remote_clients;
                self.remote_listening = if remote_enabled {
                    remote_listen_addr
                } else {
                    None
                };
                self.conpty_fallback = conpty_fallback;
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::Error { code, message } => {
                self.status_message = Some(format!("{code}: {message}"));
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::Pong { .. } => {}
        }
        Ok(())
    }

    fn handle_snapshot_chunk(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        snapshot_seq: u64,
        phase: SnapshotPhase,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                ?phase,
                "dropping late SnapshotChunk for unsubscribed/detached tab"
            );
            return Ok(());
        }

        match phase {
            SnapshotPhase::Ready => {
                let max_cont = self.continuation_max_bytes.max(DEFAULT_CONTINUATION_MAX_BYTES);
                let mut restore = match SnapshotRestore::from_ready_chunk(data, true, max_cont) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(
                            tab_id = %tab_id,
                            error = %e,
                            "snapshot Ready chunk decode failed; falling back to FormatterSync"
                        );
                        self.replicas.remove(&tab_id);
                        self.remove_from_lru(&tab_id);
                        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                            self.sync_hold = SyncOutputHold::None;
                            self.emit_attach_for_tab_with_snapshot(
                                &tab_id,
                                None,
                                false,
                                &mut effects.outbound,
                            );
                            self.attached_tab_id = Some(tab_id);
                            self.mark_dirty();
                            effects.actions.push(ClientAction::Redraw);
                        } else {
                            effects.push_control(&ClientControl::DetachTab { tab_id });
                        }
                        return Ok(());
                    }
                };

                // Immediately re-apply Welcome state-affecting options.
                {
                    let term = restore.terminal_mut();
                    term.set_resize_pull_scrollback(self.resize_pull_scrollback)?;
                    term.set_scrollback_max_bytes(self.scrollback_max_bytes)?;
                    term.set_continuation_max_bytes(self.continuation_max_bytes)?;
                    // Decision 4A: immediately override `.default` with local theme colors
                    // without clobbering any dynamic OSC 4/10/11 overrides!
                    let vt_colors = self.vt_theme_colors();
                    term.apply_default_theme(&vt_colors)?;
                }

                let (cw, ch) = self
                    .tab_sizes
                    .get(&tab_id)
                    .map(|s| (s.cell_w_px, s.cell_h_px))
                    .unwrap_or((
                        self.last_cell_px.0.round().max(1.0) as u32,
                        self.last_cell_px.1.round().max(1.0) as u32,
                    ));

                let replica = TabReplica::from_snapshot_restore(
                    restore,
                    sync_id,
                    snapshot_seq,
                    cw,
                    ch,
                )?;
                let (cols, rows) = (replica.cols, replica.rows);
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px: cw,
                        cell_h_px: ch,
                    },
                );

                self.replicas.insert(tab_id.clone(), replica);
                if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
                    self.push_background_lru(tab_id.clone(), &mut effects.outbound);
                } else {
                    self.remove_from_lru(&tab_id);
                    self.enforce_replica_cap(&mut effects.outbound);
                    self.sync_hold = SyncOutputHold::None;
                    self.refresh_active_sync_hold(Instant::now());
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            SnapshotPhase::HistoryRecord => {
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    let finished = match &mut replica.vt {
                        ReplicaVt::Restoring(sr) => match sr.decode_history_record(data) {
                            Ok(done) => done,
                            Err(e) => {
                                tracing::warn!(
                                    tab_id = %tab_id,
                                    error = %e,
                                    "snapshot history chunk decode failed; keeping ready screen"
                                );
                                true
                            }
                        },
                        ReplicaVt::Live(_) | ReplicaVt::Transitioning => false,
                    };
                    if finished {
                        replica.promote_to_live_if_restoring();
                        replica.active_sync_id = None;
                    }
                    replica.render_dirty = true;
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            SnapshotPhase::Finish => {
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    replica.promote_to_live_if_restoring();
                    replica.active_sync_id = None;
                    replica.render_dirty = true;
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_formatter_sync(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        seq: u64,
        cols: u16,
        rows: u16,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                "dropping late FormatterSync for unsubscribed/detached tab"
            );
            return Ok(());
        }

        let (cw, ch) = self
            .tab_sizes
            .get(&tab_id)
            .map(|s| (s.cell_w_px, s.cell_h_px))
            .unwrap_or((
                self.last_cell_px.0.round().max(1.0) as u32,
                self.last_cell_px.1.round().max(1.0) as u32,
            ));

        let mut term = Terminal::new(
            TerminalConfig {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
                scrollback_max_bytes: self.scrollback_max_bytes,
                continuation_max_bytes: self.continuation_max_bytes,
                resize_pull_scrollback: self.resize_pull_scrollback,
                enable_write_pty: false,
                is_dark: self.resolved_theme.is_dark(),
            },
            None,
        )?;
        let vt_colors = self.vt_theme_colors();
        term.apply_default_theme(&vt_colors)?;
        term.vt_write(data);

        let replica = TabReplica::from_live_terminal(term, Some(sync_id), seq, cw, ch)?;
        self.tab_sizes.insert(
            tab_id.clone(),
            TabGridSize {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
            },
        );
        self.replicas.insert(tab_id.clone(), replica);
        if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
            self.push_background_lru(tab_id.clone(), &mut effects.outbound);
        } else {
            self.remove_from_lru(&tab_id);
            self.enforce_replica_cap(&mut effects.outbound);
            self.sync_hold = SyncOutputHold::None;
            self.refresh_active_sync_hold(Instant::now());
        }

        self.mark_dirty();
        effects.actions.push(ClientAction::Redraw);
        Ok(())
    }

    fn remove_from_lru(&mut self, tab_id: &str) {
        self.background_lru.retain(|id| id != tab_id);
    }

    fn push_background_lru(&mut self, tab_id: TabId, outbound: &mut Vec<WireFrame>) {
        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
            return;
        }
        if !self.replicas.contains_key(&tab_id) {
            return;
        }
        self.remove_from_lru(&tab_id);
        self.background_lru.push_back(tab_id);
        self.enforce_replica_cap(outbound);
    }

    fn enforce_replica_cap(&mut self, outbound: &mut Vec<WireFrame>) {
        while self.background_lru.len() > MAX_BACKGROUND_LRU_REPLICAS
            || self.replicas.len() > MAX_LIVE_REPLICAS
        {
            let Some(evicted) = self.background_lru.pop_front() else {
                break;
            };
            if self.viewed_tab_id.as_deref() == Some(evicted.as_str()) {
                continue;
            }
            if self.replicas.remove(&evicted).is_some()
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: evicted })
            {
                outbound.push(frame);
            }
        }
    }

    fn compute_desktop_resize(
        &self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> (u16, u16, u32, u32) {
        let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
        let cw = cell_px.0.round().max(1.0) as u32;
        let ch = cell_px.1.round().max(1.0) as u32;
        (target.cols, target.rows, cw, ch)
    }

    fn emit_attach_for_tab(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        outbound: &mut Vec<WireFrame>,
    ) {
        self.emit_attach_for_tab_with_snapshot(
            tab_id,
            explicit_reason,
            self.prefer_snapshot(),
            outbound,
        );
    }

    fn emit_attach_for_tab_with_snapshot(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        prefer_snapshot: bool,
        outbound: &mut Vec<WireFrame>,
    ) {
        let last_seq = self.replicas.get(tab_id).map(|r| r.last_seq);
        let (cols, rows, cell_w_px, cell_h_px, reason) = if let Some(reason) = explicit_reason {
            let (c, r, cw, ch) = self.compute_desktop_resize(self.last_view_px, self.last_cell_px);
            (Some(c), Some(r), Some(cw), Some(ch), Some(reason))
        } else if self.focused && self.client_kind.is_desktop() {
            let (c, r, cw, ch) = self.compute_desktop_resize(self.last_view_px, self.last_cell_px);
            (
                Some(c),
                Some(r),
                Some(cw),
                Some(ch),
                Some(ResizeReason::DesktopFocus),
            )
        } else {
            (None, None, None, None, None)
        };

        if let Ok(frame) = WireFrame::client_control(&ClientControl::AttachTab {
            tab_id: tab_id.to_string(),
            last_seq,
            prefer_snapshot,
            cols,
            rows,
            cell_w_px,
            cell_h_px,
            reason,
        }) {
            outbound.push(frame);
        }
    }

    /// Decision 3: focus transitions emit `SetFocus`, and on desktop focus gain emit
    /// `ResizeTab(..., ResizeReason::DesktopFocus)` with unscaled base cell pixels.
    pub fn on_focus_change(
        &mut self,
        focused: bool,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.focused = focused;
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        self.last_sent_resize = None;
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
            tab_id: self.viewed_tab_id.clone(),
            focused,
        }) {
            outbound.push(frame);
        }

        if focused
            && self.client_kind.is_desktop()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopFocus,
            }) {
                outbound.push(frame);
            }
        }

        outbound
    }

    /// Switches the window's active tab, updating the bounded LRU (evicting & emitting
    /// `DetachTab` if live replicas exceed 3), attaching the new tab with embedded
    /// `ResizeReason::DesktopTabSwitch` dimensions when focused on desktop, and updating focus.
    pub fn select_tab(
        &mut self,
        tab_id: TabId,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.mark_dirty();

        if let Some(meta) = self.tabs.get_mut(&tab_id) {
            self.viewed_workspace_id = Some(meta.workspace_id.clone());
            meta.attention = false;
        }

        let mut outbound = Vec::new();
        let prev = self.viewed_tab_id.replace(tab_id.clone());
        if let Some(old_id) = prev
            && old_id != tab_id
        {
            if self.replicas.contains_key(&old_id) {
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        self.remove_from_lru(&tab_id);
        self.enforce_replica_cap(&mut outbound);
        self.refresh_active_sync_hold(Instant::now());

        let attach_reason = if self.focused && self.client_kind.is_desktop() {
            Some(ResizeReason::DesktopTabSwitch)
        } else {
            None
        };
        self.emit_attach_for_tab(&tab_id, attach_reason, &mut outbound);
        self.attached_tab_id = Some(tab_id.clone());

        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: Some(tab_id),
                focused: true,
            })
        {
            outbound.push(frame);
        }

        outbound
    }

    /// Switches the window's viewed workspace (Decision 2A: strictly independent per client).
    pub fn select_workspace(
        &mut self,
        ws_id: WorkspaceId,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        self.active_popover = PopoverKind::None;
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.last_sent_resize = None;
        self.mark_dirty();

        let target_tab = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|ws| {
                ws.last_active_tab_id
                    .as_deref()
                    .filter(|tid| ws.tab_ids.iter().any(|id| id == tid))
                    .map(str::to_string)
                    .or_else(|| ws.tab_ids.first().cloned())
            });

        self.viewed_workspace_id = Some(ws_id);

        if let Some(tab_id) = target_tab {
            return self.select_tab(tab_id, view_px, cell_px);
        }

        // Empty named workspace: keep old tab warm in LRU (subject to cap), detach focus from any tab.
        let mut outbound = Vec::new();
        if let Some(old_id) = self.viewed_tab_id.take() {
            if self.replicas.contains_key(&old_id) {
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        self.attached_tab_id = None;
        self.sync_hold = SyncOutputHold::None;
        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: None,
                focused: true,
            })
        {
            outbound.push(frame);
        }
        outbound
    }

    /// Decision 3: focused desktop window resize emits `ResizeTab(..., ResizeReason::DesktopResize)`,
    /// deduplicated by `(tab_id, cols, rows, cell_w_px, cell_h_px)`.
    pub fn on_window_resize(
        &mut self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        self.mark_dirty();

        let mut outbound = Vec::new();
        if self.focused
            && self.client_kind.is_desktop()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            let resize_key = (tab_id.clone(), cols, rows, cell_w_px, cell_h_px);
            if self.last_sent_resize.as_ref() == Some(&resize_key) {
                return outbound;
            }
            self.last_sent_resize = Some(resize_key);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopResize,
            }) {
                outbound.push(frame);
            }
        }
        outbound
    }

    /// Explicit `Fit` action (used in remote `⚙` popover) emits `ResizeTab(..., ManualFit)`.
    pub fn manual_fit(&mut self, view_px: (f32, f32), cell_px: (f32, f32)) -> Vec<WireFrame> {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        self.last_sent_resize = None;
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Some(tab_id) = self.viewed_tab_id.clone() {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::ManualFit,
            }) {
                outbound.push(frame);
            }
        }
        outbound
    }

    /// Encodes a key event using the active tab's `KeyEncoder` (always forcing `WIN32_INPUT=false`).
    /// If the active viewport was scrolled up in scrollback, snaps to bottom and bumps `dirty_gen`.
    pub fn encode_key(&mut self, input: KeyInput) -> Option<WireFrame> {
        let tab_id = self.viewed_tab_id.clone()?;
        let replica = self.replicas.get_mut(&tab_id)?;
        replica.key_encoder.sync_from_terminal(replica.vt.terminal());
        let bytes = replica.key_encoder.encode(&input);
        if bytes.is_empty() {
            return None;
        }
        let scrolled_back = replica.viewport_scroll_offset > 0;
        let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
        replica.viewport_scroll_offset = 0;
        if scrolled_back {
            replica.render_dirty = true;
            self.mark_dirty();
        }
        Some(WireFrame::PtyInput {
            tab_id,
            data: Bytes::from(bytes),
        })
    }

    /// Inverse-maps viewport-local mouse coordinates through `ViewportTransform` before
    /// encoding mouse reporting or updating local drag selection.
    pub fn encode_mouse(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Option<WireFrame> {
        self.last_view_px = view_px;
        self.last_cell_px = cell_px;
        let tab_id = self.viewed_tab_id.clone()?;
        let is_desktop = self.client_kind.is_desktop();
        let replica = self.replicas.get_mut(&tab_id)?;

        let (pty_cols, pty_rows) = replica.vt.terminal().size();
        let tf = if is_desktop {
            ViewportTransform::unscaled(pty_cols.max(1), pty_rows.max(1), cell_px.0, cell_px.1)
        } else {
            compute_viewport_transform(
                pty_cols.max(1),
                pty_rows.max(1),
                view_px.0,
                view_px.1,
                cell_px.0,
                cell_px.1,
            )
        };

        let (col, row) = inverse_map_point(input.x_px, input.y_px, &tf)?;

        let grid_w = (f32::from(tf.cols) * tf.cell_w).max(1.0);
        let grid_h = (f32::from(tf.rows) * tf.cell_h).max(1.0);
        let unscaled_x = ((input.x_px - tf.offset_x) / tf.scale).clamp(0.0, (grid_w - 0.01).max(0.0));
        let unscaled_y = ((input.y_px - tf.offset_y) / tf.scale).clamp(0.0, (grid_h - 0.01).max(0.0));

        let shift_bypass = (input.mods.0 & Mods::SHIFT) != 0;
        if !shift_bypass {
            replica.mouse_encoder.sync_from_terminal(replica.vt.terminal());
            let mapped = MouseInput {
                action: input.action,
                button: input.button,
                mods: input.mods,
                x_px: unscaled_x,
                y_px: unscaled_y,
                screen_w_px: grid_w.round().max(1.0) as u32,
                screen_h_px: grid_h.round().max(1.0) as u32,
                cell_w_px: tf.cell_w.round().max(1.0) as u32,
                cell_h_px: tf.cell_h.round().max(1.0) as u32,
                any_button_pressed: input.any_button_pressed,
            };
            let bytes = replica.mouse_encoder.encode(&mapped);
            if !bytes.is_empty() {
                return Some(WireFrame::PtyInput {
                    tab_id,
                    data: Bytes::from(bytes),
                });
            }
        }

        // Local viewport selection when terminal mouse reporting is inactive (or Shift bypass).
        let mut visual_changed = false;
        match (input.action, input.button) {
            (MouseAction::Press, Some(MouseButton::Left)) => {
                replica.selection = Some(((col, row), (col, row)));
                replica.selecting_drag = true;
                let _ = replica.vt.terminal_mut().clear_selection();
                replica.render_dirty = true;
                visual_changed = true;
            }
            (MouseAction::Motion, _) if replica.selecting_drag && input.any_button_pressed => {
                if let Some((start, _)) = replica.selection {
                    replica.selection = Some((start, (col, row)));
                    let _ = replica
                        .vt
                        .terminal_mut()
                        .set_selection_viewport(start, (col, row), false);
                    replica.render_dirty = true;
                    visual_changed = true;
                }
            }
            (MouseAction::Release, Some(MouseButton::Left)) => {
                replica.selecting_drag = false;
                if let Some((start, end)) = replica.selection {
                    if start == end {
                        replica.selection = None;
                        let _ = replica.vt.terminal_mut().clear_selection();
                    } else {
                        let _ = replica
                            .vt
                            .terminal_mut()
                            .set_selection_viewport(start, end, false);
                    }
                    replica.render_dirty = true;
                    visual_changed = true;
                }
            }
            _ => {}
        }

        if visual_changed {
            self.mark_dirty();
        }

        None
    }

    /// Encodes pasted text using `dorat_vt::encode_paste`, automatically checking DEC mode 2004.
    /// If the active viewport was scrolled up in scrollback, snaps to bottom and bumps `dirty_gen`.
    pub fn encode_paste(&mut self, text: &str) -> Option<WireFrame> {
        let tab_id = self.viewed_tab_id.clone()?;
        let replica = self.replicas.get_mut(&tab_id)?;
        let bracketed = replica.vt.terminal().is_mode_enabled(2004, false);
        let bytes = encode_paste(text.as_bytes(), bracketed);
        if bytes.is_empty() {
            return None;
        }
        let scrolled_back = replica.viewport_scroll_offset > 0;
        let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
        replica.viewport_scroll_offset = 0;
        if scrolled_back {
            replica.render_dirty = true;
            self.mark_dirty();
        }
        Some(WireFrame::PtyInput {
            tab_id,
            data: Bytes::from(bytes),
        })
    }

    pub fn set_selection(&mut self, start: (u16, u16), end: (u16, u16), rectangle: bool) {
        if let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
        {
            replica.selection = Some((start, end));
            let _ = replica
                .vt
                .terminal_mut()
                .set_selection_viewport(start, end, rectangle);
            replica.render_dirty = true;
            self.mark_dirty();
        }
    }

    pub fn clear_selection(&mut self) {
        if let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
        {
            replica.selection = None;
            replica.selecting_drag = false;
            let _ = replica.vt.terminal_mut().clear_selection();
            replica.render_dirty = true;
            self.mark_dirty();
        }
    }

    pub fn copy_selection(&self) -> Option<String> {
        let tab_id = self.viewed_tab_id.as_deref()?;
        let replica = self.replicas.get(tab_id)?;
        let (start, end) = replica.selection?;
        let text = replica.vt.terminal().extract_selection_text(start, end).ok()?;
        if text.is_empty() { None } else { Some(text) }
    }

    /// Scrolls the active viewport by `delta_lines` (negative = up into scrollback, positive = down).
    /// Returns `true` and bumps `dirty_gen` ONLY if the viewport scroll offset actually changed.
    pub fn on_scroll(&mut self, delta_lines: isize) -> bool {
        if delta_lines == 0 {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let max_scroll = replica.vt.terminal().scrollback_rows();
        if max_scroll == 0 {
            replica.viewport_scroll_offset = 0;
            return false;
        }
        let old_offset = replica.viewport_scroll_offset.min(max_scroll);
        let new_offset = if delta_lines < 0 {
            old_offset
                .saturating_add(delta_lines.unsigned_abs())
                .min(max_scroll)
        } else {
            old_offset.saturating_sub(delta_lines as usize)
        };
        replica.viewport_scroll_offset = new_offset;
        if new_offset == old_offset {
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_delta(delta_lines);
        replica.render_dirty = true;
        self.mark_dirty();
        true
    }

    /// Updates local dark/light appearance, re-applies local theme defaults to all live replicas,
    /// and notifies local server via `SetAppearance` (remote appearance stays strictly local per 4A).
    pub fn set_appearance(&mut self, dark: bool) -> Vec<WireFrame> {
        self.dark_appearance = dark;
        self.reapply_local_theme();

        let mut outbound = Vec::new();
        if !self.is_remote
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetAppearance { dark })
        {
            outbound.push(frame);
        }
        outbound
    }

    /// Updates local configuration and re-applies resolved local theme to all live replicas.
    pub fn update_local_config(&mut self, config: Config) {
        self.local_config = config;
        self.reapply_local_theme();
    }

    /// Hot-reloads local configuration and external themes, returning `true` iff configuration,
    /// resolved theme, or available themes actually changed.
    pub fn reload_local_config(&mut self, config: Config) -> bool {
        let old_cfg = self.local_config.clone();
        let old_theme = self.resolved_theme.clone();
        let old_available = self.available_themes.clone();
        self.local_config = config;
        let new_theme = resolve_theme_spec(
            &self.local_config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        let new_available = list_available_themes(&self.extra_theme_dirs);
        let changed = self.local_config != old_cfg
            || new_theme != old_theme
            || new_available != old_available;
        if changed {
            self.resolved_theme = new_theme;
            self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
            self.available_themes = new_available;
            let vt_colors = self.vt_theme_colors();
            for replica in self.replicas.values_mut() {
                let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
                replica.render_dirty = true;
            }
            self.mark_config_dirty();
        }
        changed
    }

    fn reapply_local_theme(&mut self) {
        self.resolved_theme = resolve_theme_spec(
            &self.local_config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
        self.available_themes = list_available_themes(&self.extra_theme_dirs);
        let vt_colors = self.vt_theme_colors();
        for replica in self.replicas.values_mut() {
            let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
            replica.render_dirty = true;
        }
        self.mark_config_dirty();
    }

    /// Computes the viewport transform for the currently active tab.
    pub fn active_viewport_transform(&self, view_px: (f32, f32), cell_px: (f32, f32)) -> ViewportTransform {
        let (cols, rows) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|tid| {
                self.replicas
                    .get(tid)
                    .map(|r| r.vt.terminal().size())
                    .or_else(|| self.tab_sizes.get(tid).map(|s| (s.cols, s.rows)))
            })
            .unwrap_or((MIN_COLS, MIN_ROWS));
        if self.client_kind.is_desktop() {
            ViewportTransform::unscaled(cols.max(1), rows.max(1), cell_px.0, cell_px.1)
        } else {
            compute_viewport_transform(
                cols.max(1),
                rows.max(1),
                view_px.0,
                view_px.1,
                cell_px.0,
                cell_px.1,
            )
        }
    }

    /// Returns ordered tabs for the currently viewed workspace.
    pub fn viewed_workspace_tabs(&self) -> Vec<TabMeta> {
        let Some(ws_id) = self.viewed_workspace_id.as_deref() else {
            return Vec::new();
        };
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) else {
            return Vec::new();
        };
        ws.tab_ids
            .iter()
            .filter_map(|tid| self.tabs.get(tid).cloned())
            .collect()
    }

    pub fn chrome_view_state(&self) -> ChromeViewState {
        let remote_password_configured =
            self.local_config.remote.password.chars().count() >= MIN_REMOTE_PASSWORD_LEN;
        ChromeViewState {
            workspaces: self.workspaces.clone(),
            active_workspace_id: self.viewed_workspace_id.clone(),
            tabs: self.viewed_workspace_tabs(),
            active_tab_id: self.viewed_tab_id.clone(),
            popover: self.active_popover,
            is_remote: self.is_remote,
            remote_host_label: self.remote_host_label.clone(),
            remote_listening: self.remote_listening.clone(),
            remote_enabled: self.local_config.remote.enabled,
            remote_password_configured,
            connected_clients: self.connected_clients,
            version_skew_notice: self.version_skew_notice,
            conpty_fallback: self.conpty_fallback,
            theme_name: self.resolved_theme.name.clone(),
            available_themes: self.available_themes.clone(),
            font_family: self.local_config.font_family.clone(),
            font_size: self.local_config.font_size,
            opacity: self.local_config.opacity,
            pending_delete_workspace: self.pending_delete_workspace.clone(),
            icon_picker_workspace: self.icon_picker_workspace.clone(),
            pending_stop_server_confirm: self.pending_stop_server_confirm,
            status_message: self.status_message.clone(),
            hovered_target: self.hovered_target.clone(),
            metrics: self.metrics,
        }
    }

    /// Updates the active tab's `RenderState` (if dirty, reusing cached `last_frame` otherwise)
    /// and builds a complete `SceneFrame` WITHOUT clearing `dirty_gen` or overwriting physical
    /// `last_view_px`/`last_cell_px`.
    pub fn build_scene(
        &mut self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
    ) -> Result<SceneFrame, ClientViewError> {
        let chrome_state = self.chrome_view_state();
        let chrome = ChromeLayout::compute(platform, win_w, win_h, &chrome_state);

        let active_frame = if let Some(tid) = self.viewed_tab_id.clone()
            && let Some(replica) = self.replicas.get_mut(&tid)
        {
            Some(replica.render_frame()?.clone())
        } else {
            None
        };

        let scene = build_scene(
            active_frame.as_ref(),
            chrome,
            &self.resolved_theme,
            &self.chrome_palette,
            cell_w,
            cell_h,
            self.local_config.opacity,
            self.focused,
            preedit,
        );
        Ok(scene)
    }

    /// Returns a cloned `RenderFrame` for the active tab (useful in unit tests).
    pub fn active_render_frame(&mut self) -> Result<Option<RenderFrame>, ClientViewError> {
        let Some(tid) = self.viewed_tab_id.clone() else {
            return Ok(None);
        };
        let Some(replica) = self.replicas.get_mut(&tid) else {
            return Ok(None);
        };
        Ok(Some(replica.render_frame()?.clone()))
    }
}
