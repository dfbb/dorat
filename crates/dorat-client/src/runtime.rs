//! Background-threaded `ClientRuntime` bridging async `ClientTransport` + `dorat_vt`
//! processing with thread-safe, non-blocking GUI main-thread access.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, DEFAULT_FONT_SIZE, MAX_FONT_SIZE, MAX_OPACITY,
    MIN_FONT_SIZE, MIN_OPACITY, update_config_in_place,
};
use dorat_core::grid::compute_target_grid;
use dorat_core::protocol::{ClientControl, ClientKind, ProtocolError, WireFrame};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::workspace::{TabId, WorkspaceId};
use dorat_vt::{KeyInput, MouseInput, VtError};
use thiserror::Error;
use tokio::sync::{mpsc, watch};

use crate::chrome::{HitTarget, PlatformChrome, PopoverAction, PopoverKind};
use crate::render_scene::SceneFrame;
use crate::session_view::{ClientViewError, WindowSessionView};
use crate::transport::{ClientTransport, Endpoint, ReconnectPolicy, TransportError};

const WORKSPACE_COLOR_CYCLE: &[&str] = &[
    "#89b4fa", "#a6e3a1", "#f9e2af", "#f38ba8", "#cba6f7", "#94e2d5", "#fab387",
];

#[derive(Debug, Clone, PartialEq)]
pub enum ClientAction {
    Redraw,
    OpenNewWindow,
    CopyClipboard(String),
    Notify { title: String, body: String },
    Bell,
    OpenConfigFile(PathBuf),
    CloseWindow,
    QuitGuiOnly,
    QuitAllDone,
    ConfigChanged(Config),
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderKey {
    platform: PlatformChrome,
    win_w_bits: u32,
    win_h_bits: u32,
    cell_w_bits: u32,
    cell_h_bits: u32,
    preedit: String,
}

impl RenderKey {
    fn new(
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
    ) -> Self {
        Self {
            platform,
            win_w_bits: win_w.to_bits(),
            win_h_bits: win_h.to_bits(),
            cell_w_bits: cell_w.to_bits(),
            cell_h_bits: cell_h.to_bits(),
            preedit: preedit.unwrap_or_default().to_string(),
        }
    }
}

struct RuntimeShared {
    view: Mutex<WindowSessionView>,
    actions: Mutex<Vec<ClientAction>>,
    last_render_key: Mutex<Option<RenderKey>>,
    shutting_down_server: AtomicBool,
    waker: Arc<dyn Fn() + Send + Sync>,
}

impl RuntimeShared {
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
    is_remote: bool,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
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
        let is_remote = endpoint.is_remote() || !client_kind.is_local();
        let remote_label = if is_remote {
            Some(endpoint.display_label())
        } else {
            None
        };
        let view = WindowSessionView::new(client_kind, local_config, true, remote_label);
        let shared = Arc::new(RuntimeShared {
            view: Mutex::new(view),
            actions: Mutex::new(Vec::new()),
            last_render_key: Mutex::new(None),
            shutting_down_server: AtomicBool::new(false),
            waker,
        });

        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let bg_shared = Arc::clone(&shared);
        let bg_outbound_tx = outbound_tx.clone();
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
                rt.block_on(run_transport_loop(
                    endpoint,
                    bg_shared,
                    bg_outbound_tx,
                    outbound_rx,
                    shutdown_rx,
                ));
            })
            .map_err(|e| ClientError::RuntimeSpawn(e.to_string()))?;

        Ok(Self {
            shared,
            config_path,
            is_remote,
            outbound_tx,
            shutdown_tx,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Returns a new `SceneFrame` if terminal/chrome state or viewport parameters changed
    /// since the previous call, or `None` when idle (enabling ~0% idle GPU/CPU usage).
    pub fn poll_scene(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
    ) -> Option<SceneFrame> {
        let key = RenderKey::new(platform, win_w, win_h, cell_w, cell_h, preedit);
        let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut last_key = self
            .shared
            .last_render_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if !view.is_dirty() && last_key.as_ref() == Some(&key) {
            return None;
        }

        match view.build_scene(platform, win_w, win_h, cell_w, cell_h, preedit) {
            Ok(scene) => {
                *last_key = Some(key);
                Some(scene)
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to build scene frame");
                None
            }
        }
    }

    /// Unconditionally builds a `SceneFrame` even if no state changed (e.g. OS repaint).
    pub fn render_scene_force(
        &self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
    ) -> Option<SceneFrame> {
        let key = RenderKey::new(platform, win_w, win_h, cell_w, cell_h, preedit);
        let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut last_key = self
            .shared
            .last_render_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match view.build_scene(platform, win_w, win_h, cell_w, cell_h, preedit) {
            Ok(scene) => {
                *last_key = Some(key);
                Some(scene)
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to build forced scene frame");
                None
            }
        }
    }

    /// Drains all pending `ClientAction`s queued for the native GUI shell.
    pub fn poll_actions(&self) -> Vec<ClientAction> {
        let mut actions = self.shared.actions.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *actions)
    }

    /// Handles a clicked chrome or popover `HitTarget`.
    pub fn handle_hit_target(
        &self,
        target: HitTarget,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) {
        let mut outbound = Vec::new();
        let mut new_actions = Vec::new();
        let mut trigger_shutdown = false;

        {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.set_viewport_metrics(view_px, cell_px);

            match target {
                HitTarget::WorkspaceButton => {
                    view.active_popover = if view.active_popover == PopoverKind::Workspace {
                        PopoverKind::None
                    } else {
                        PopoverKind::Workspace
                    };
                    view.pending_delete_workspace = None;
                    view.pending_stop_server_confirm = false;
                    view.mark_dirty();
                }
                HitTarget::SettingsButton => {
                    view.active_popover = if view.active_popover == PopoverKind::Settings {
                        PopoverKind::None
                    } else {
                        if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
                            outbound.push(f);
                        }
                        PopoverKind::Settings
                    };
                    view.pending_delete_workspace = None;
                    view.pending_stop_server_confirm = false;
                    view.mark_dirty();
                }
                HitTarget::Tab(tab_id) => {
                    view.active_popover = PopoverKind::None;
                    view.pending_delete_workspace = None;
                    view.pending_stop_server_confirm = false;
                    outbound.extend(view.select_tab(tab_id, view_px, cell_px));
                }
                HitTarget::TabClose(tab_id) => {
                    view.active_popover = PopoverKind::None;
                    if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
                        outbound.push(f);
                    }
                    view.mark_dirty();
                }
                HitTarget::NewTabButton | HitTarget::EmptyStateNewTab => {
                    view.active_popover = PopoverKind::None;
                    enqueue_create_tab(&view, view_px, cell_px, &mut outbound);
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
                        &mut view,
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
                        view.pending_stop_server_confirm = false;
                        view.mark_dirty();
                    }
                }
            }
        }

        if trigger_shutdown {
            self.request_shutdown_server();
        }
        self.enqueue_outbound(outbound);
        if !new_actions.is_empty() {
            self.shared.push_actions(new_actions);
        }
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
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
                view.active_popover = PopoverKind::None;
                view.pending_delete_workspace = None;
                let target = compute_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
                if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
                    name: None,
                    color: WORKSPACE_COLOR_CYCLE[0].to_string(),
                    icon: "terminal".to_string(),
                    cwd: None,
                    cols: Some(target.cols),
                    rows: Some(target.rows),
                    cell_w_px: Some(cell_px.0.round().max(1.0) as u32),
                    cell_h_px: Some(cell_px.1.round().max(1.0) as u32),
                }) {
                    outbound.push(f);
                }
                view.mark_dirty();
            }
            PopoverAction::RenameWorkspace(ws_id) => {
                // Default quick-name transition if invoked directly from popover click;
                // native GUI inline rename editors can also call `rename_workspace(...)`.
                if let Some(ws) = view.workspaces.iter().find(|w| w.id == ws_id) {
                    let next_name = match ws.name.as_deref() {
                        Some(n) if !n.trim().is_empty() => format!("{n}*"),
                        _ => format!("Workspace {}", view.workspaces.len()),
                    };
                    if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                        workspace_id: ws_id,
                        name: Some(Some(next_name)),
                        color: None,
                        icon: None,
                    }) {
                        outbound.push(f);
                    }
                }
                view.mark_dirty();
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
            PopoverAction::DeleteWorkspaceRequest(ws_id) => {
                let has_live_tabs = view
                    .workspaces
                    .iter()
                    .find(|w| w.id == ws_id)
                    .is_some_and(|w| !w.tab_ids.is_empty());
                if has_live_tabs {
                    view.pending_delete_workspace = Some(ws_id);
                } else {
                    view.pending_delete_workspace = None;
                    view.active_popover = PopoverKind::None;
                    if let Ok(f) =
                        WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                    {
                        outbound.push(f);
                    }
                }
                view.mark_dirty();
            }
            PopoverAction::DeleteWorkspaceConfirm(ws_id) => {
                view.pending_delete_workspace = None;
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
                if !view.is_remote
                    && view.local_config.remote.password.chars().count() >= MIN_REMOTE_PASSWORD_LEN
                {
                    let next = !view.local_config.remote.enabled;
                    self.persist_and_apply_config_patch(
                        view,
                        ConfigPatch::RemoteEnabled(next),
                        actions,
                    );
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
        }
    }

    fn persist_and_apply_config_patch(
        &self,
        view: &mut WindowSessionView,
        patch: ConfigPatch,
        actions: &mut Vec<ClientAction>,
    ) {
        if let Err(e) = update_config_in_place(&self.config_path, patch.clone()) {
            view.status_message = Some(format!("Config save failed: {e}"));
            view.mark_dirty();
            return;
        }
        view.status_message = None;
        let mut cfg = view.local_config.clone();
        match patch {
            ConfigPatch::Theme(t) => cfg.theme = t,
            ConfigPatch::FontFamily(f) => cfg.font_family = f,
            ConfigPatch::FontSize(sz) => cfg.font_size = sz.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
            ConfigPatch::Opacity(op) => cfg.opacity = op.clamp(MIN_OPACITY, MAX_OPACITY),
            ConfigPatch::RemoteEnabled(en) => cfg.remote.enabled = en,
        }
        view.update_local_config(cfg.clone());
        actions.push(ClientAction::ConfigChanged(cfg));
    }

    pub fn send_key(&self, input: KeyInput) {
        let frame = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.encode_key(input)
        };
        if let Some(f) = frame {
            let _ = self.outbound_tx.send(f);
            self.shared.wake();
        }
    }

    pub fn send_mouse(&self, input: MouseInput, view_px: (f32, f32), cell_px: (f32, f32)) {
        let (frame, dirty) = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let f = view.encode_mouse(input, view_px, cell_px);
            (f, view.is_dirty())
        };
        if let Some(f) = frame {
            let _ = self.outbound_tx.send(f);
        }
        if dirty {
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    pub fn send_paste(&self, text: &str) {
        let frame = {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.encode_paste(text)
        };
        if let Some(f) = frame {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn copy_selection(&self) -> Option<String> {
        let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
        view.copy_selection()
    }

    pub fn on_scroll(&self, delta_lines: isize) {
        {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.on_scroll(delta_lines);
        }
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn on_focus_change(&self, focused: bool, view_px: (f32, f32), cell_px: (f32, f32)) {
        let outbound = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.on_focus_change(focused, view_px, cell_px)
        };
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn on_window_resize(&self, view_px: (f32, f32), cell_px: (f32, f32)) {
        let outbound = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.on_window_resize(view_px, cell_px)
        };
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn set_appearance(&self, dark: bool) {
        let outbound = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.set_appearance(dark)
        };
        self.enqueue_outbound(outbound);
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn update_local_config(&self, config: Config) {
        {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.update_local_config(config.clone());
        }
        self.shared.push_action(ClientAction::ConfigChanged(config));
        self.shared.push_action(ClientAction::Redraw);
        self.shared.wake();
    }

    pub fn create_tab(&self) {
        let mut outbound = Vec::new();
        {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let (view_px, cell_px) = view.last_viewport_metrics();
            enqueue_create_tab(&view, view_px, cell_px, &mut outbound);
        }
        self.enqueue_outbound(outbound);
    }

    pub fn close_active_tab(&self) {
        let tab_id = {
            let view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.viewed_tab_id.clone()
        };
        if let Some(tab_id) = tab_id
            && let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id })
        {
            let _ = self.outbound_tx.send(f);
        }
    }

    pub fn select_tab_index(&self, index: usize) {
        let outbound = {
            let mut view = self.shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let (view_px, cell_px) = view.last_viewport_metrics();
            let target = view
                .viewed_workspace_tabs()
                .get(index)
                .map(|t| t.id.clone());
            match target {
                Some(tab_id) => view.select_tab(tab_id, view_px, cell_px),
                None => Vec::new(),
            }
        };
        if !outbound.is_empty() {
            self.enqueue_outbound(outbound);
            self.shared.push_action(ClientAction::Redraw);
            self.shared.wake();
        }
    }

    pub fn rename_tab(&self, tab_id: TabId, custom_title: Option<String>) {
        if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
            tab_id,
            custom_title,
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

    pub fn rename_workspace(&self, workspace_id: WorkspaceId, name: Option<String>) {
        if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
            workspace_id,
            name: Some(name),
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
            let target = compute_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
            if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
                name,
                color: WORKSPACE_COLOR_CYCLE[0].to_string(),
                icon: "terminal".to_string(),
                cwd: None,
                cols: Some(target.cols),
                rows: Some(target.rows),
                cell_w_px: Some(cell_px.0.round().max(1.0) as u32),
                cell_h_px: Some(cell_px.1.round().max(1.0) as u32),
            }) {
                outbound.push(f);
            }
        }
        self.enqueue_outbound(outbound);
    }

    /// Requests a graceful shutdown of the local background `dorat server`.
    /// No-op for remote clients.
    pub fn request_shutdown_server(&self) {
        if self.is_remote {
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
        self.is_remote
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

fn enqueue_create_tab(
    view: &WindowSessionView,
    view_px: (f32, f32),
    cell_px: (f32, f32),
    outbound: &mut Vec<WireFrame>,
) {
    let target = compute_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
    let cw = cell_px.0.round().max(1.0) as u32;
    let ch = cell_px.1.round().max(1.0) as u32;

    if let Some(ws_id) = view.viewed_workspace_id.clone() {
        let cwd = view
            .viewed_tab_id
            .as_deref()
            .and_then(|tid| view.tabs.get(tid))
            .and_then(|t| t.cwd.clone());
        if let Ok(f) = WireFrame::client_control(&ClientControl::CreateTab {
            workspace_id: ws_id,
            cwd,
            cols: Some(target.cols),
            rows: Some(target.rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
        }) {
            outbound.push(f);
        }
    } else if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
        name: None,
        color: WORKSPACE_COLOR_CYCLE[0].to_string(),
        icon: "terminal".to_string(),
        cwd: None,
        cols: Some(target.cols),
        rows: Some(target.rows),
        cell_w_px: Some(cw),
        cell_h_px: Some(ch),
    }) {
        outbound.push(f);
    }
}

async fn run_transport_loop(
    endpoint: Endpoint,
    shared: Arc<RuntimeShared>,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    mut outbound_rx: mpsc::UnboundedReceiver<WireFrame>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let policy = ReconnectPolicy::default();
    let mut attempt: u32 = 0;
    let mut ping_nonce: u64 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let transport = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = ClientTransport::connect(&endpoint) => res,
        };

        let transport = match transport {
            Ok(t) => {
                attempt = 0;
                t
            }
            Err(e) => {
                tracing::debug!(endpoint = ?endpoint, error = %e, attempt, "client transport connect failed");
                if shared.shutting_down_server.load(Ordering::SeqCst) {
                    shared.push_action(ClientAction::QuitAllDone);
                    shared.wake();
                    break;
                }
                let delay = policy.delay_for_attempt(attempt);
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };

        let (mut tx, mut rx) = transport.split();

        // Send Hello immediately on every connection / reconnect.
        let hello = {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.hello_frame()
        };
        if let Err(e) = tx.send(&hello).await {
            tracing::warn!(error = %e, "failed to send Hello frame");
            continue;
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let _ = heartbeat.tick().await; // consume immediate first tick

        let mut fatal_protocol_mismatch = false;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        let _ = tx.close().await;
                        return;
                    }
                }
                inbound = rx.recv() => {
                    match inbound {
                        Ok(Some(frame)) => {
                            let res = {
                                let mut view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                                view.handle_server_frame(frame)
                            };
                            match res {
                                Ok(effects) => {
                                    for out in effects.outbound {
                                        let _ = outbound_tx.send(out);
                                    }
                                    if !effects.actions.is_empty() {
                                        shared.push_actions(effects.actions);
                                        shared.wake();
                                    }
                                }
                                Err(ClientViewError::ProtocolVersionMismatch { expected, actual }) => {
                                    tracing::error!(expected, actual, "server protocol version mismatch; disconnecting");
                                    {
                                        let mut view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                                        view.status_message = Some(format!(
                                            "Protocol mismatch (client v{expected}, server v{actual})"
                                        ));
                                        view.on_disconnected();
                                    }
                                    shared.push_action(ClientAction::Redraw);
                                    shared.wake();
                                    fatal_protocol_mismatch = true;
                                    let _ = tx.close().await;
                                    break;
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "failed to handle server frame");
                                }
                            }
                        }
                        Ok(None) => {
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
                        Some(frame) => {
                            if let Err(e) = tx.send(&frame).await {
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

        {
            let mut view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.on_disconnected();
        }

        if fatal_protocol_mismatch {
            break;
        }

        if shared.shutting_down_server.load(Ordering::SeqCst) {
            shared.push_action(ClientAction::QuitAllDone);
            shared.wake();
            break;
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
            _ = tokio::time::sleep(delay) => {}
        }
    }
}
