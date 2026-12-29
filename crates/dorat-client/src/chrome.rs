//! Shared UI Chrome layout and hit-testing for macOS and Windows desktop windows.
//!
//! Enforces the locked left-to-right top bar order:
//! - macOS:   `[● ● ●] [ <ws-icon> ] [ ⚙ ] [ Tab 1 × ] [ Tab 2 × ] ... [WindowDrag gap] [WorkspaceName] [ + ]`
//! - Windows: `[ <ws-icon> ] [ ⚙ ] [ Tab 1 × ] [ Tab 2 × ] ... [WindowDrag gap] [WorkspaceName] [ + ] [ — ][ □ ][ × ]`

use std::sync::Arc;

use crate::TextFieldState;

use dorat_core::Rgb;
use dorat_core::config::{Config, DEFAULT_UI_FONT_SIZE, MAX_UI_FONT_SIZE, MIN_UI_FONT_SIZE};
use dorat_core::grid::{MIN_COLS, MIN_ROWS, compute_desktop_target_grid};
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::icons::{UiIconId, resolve_workspace_icon, workspace_icon_index};
use dorat_core::power::PowerTier;
use dorat_core::protocol::{RemoteTunnelState, TunnelLogEntry};
use dorat_core::workspace::{
    DEFAULT_WORKSPACE_NAME, PaneRuntimeStatus, TabAgentStatus, TabExitState, TabId, TabMeta,
    Workspace, WorkspaceId,
};

use crate::content_processor::CellSpan;
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuLayout, ContextMenuState, InlineTabRename,
    ModalAction, ModalLayout, ModalLayoutInput, compute_context_menu_layout,
    compute_modal_layout, measure_button_width_scaled, tunnel_stage_label,
};
use crate::render_scene::{IconAtlasKind, UiFontMetrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformChrome {
    MacOs,
    Windows,
}

/// Adaptive UI chrome & modal geometry derived from `config.ui_font_size` (`10..=32pt`).
///
/// At the default `13.0pt`, every dimension reproduces the historical defaults identically
/// (`bar_h = 36.0`, `btn_h = 26.0`, `row_h = 28.0`, `char_w = 7.5`, `cell_h = 15.5`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiMetrics {
    pub font_size: f32,
    pub scale: f32,
    pub bar_h: f32,
    pub btn_h: f32,
    pub row_h: f32,
    pub cell_h: f32,
    pub line_h: f32,
    pub char_w: f32,
    pub header_h: f32,
    pub footer_h: f32,
    pub field_h: f32,
    pub card_header_h: f32,
    pub label_row_h: f32,
    pub sub_label_h: f32,
    pub section_h: f32,
    pub exit_banner_h: f32,
    pub restart_btn_h: f32,
}

impl UiMetrics {
    pub fn from_font_size(ui_font_size: f32) -> Self {
        let font_size = if ui_font_size.is_finite() {
            ui_font_size.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE)
        } else {
            DEFAULT_UI_FONT_SIZE
        };
        let scale = font_size / DEFAULT_UI_FONT_SIZE;
        let bar_h = (font_size * 1.45 + 16.0).round().max(36.0);
        let btn_h = (bar_h - 10.0).max(26.0);
        let row_h = (font_size * 1.4 + 9.8).round().max(28.0);
        let char_w = font_size * (7.5 / DEFAULT_UI_FONT_SIZE);
        let cell_h = font_size * (15.5 / DEFAULT_UI_FONT_SIZE);
        let line_h = (cell_h + 4.5).round().max(20.0);
        let header_h = (cell_h + 18.5).round().max(34.0);
        let footer_h = (btn_h + 12.0).max(38.0);
        let field_h = btn_h.max(26.0);
        let card_header_h = (cell_h * 0.88 + 10.5).round().max(24.0);
        let label_row_h = (cell_h * 0.85 + 7.0).round().max(20.0);
        let sub_label_h = (cell_h * 0.82 + 5.5).round().max(18.0);
        let section_h = (cell_h * 0.78 + 6.0).round().max(18.0);
        let exit_banner_h = (row_h + 6.0).max(EXIT_BANNER_HEIGHT);
        let restart_btn_h = (exit_banner_h - 10.0).max(24.0);
        Self {
            font_size,
            scale,
            bar_h,
            btn_h,
            row_h,
            cell_h,
            line_h,
            char_w,
            header_h,
            footer_h,
            field_h,
            card_header_h,
            label_row_h,
            sub_label_h,
            section_h,
            exit_banner_h,
            restart_btn_h,
        }
    }
}

impl Default for UiMetrics {
    fn default() -> Self {
        Self::from_font_size(DEFAULT_UI_FONT_SIZE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarMetrics {
    pub height_pt: f32,
    pub traffic_lights_w_pt: f32,
    pub caption_btns_w_pt: f32,
    pub exit_banner_h_pt: f32,
}

impl TopBarMetrics {
    /// Computes adaptive top-bar metrics for the configured `ui_font_size` (`10..=32pt`),
    /// preserving the exact default `36.0pt` bar height and `34.0pt` exit banner height at `13.0pt`.
    pub fn for_ui_font_size(ui_font_size: f32, _is_macos: bool) -> Self {
        let defaults = Self::default();
        let ui = UiMetrics::from_font_size(ui_font_size);
        Self {
            height_pt: ui.bar_h,
            traffic_lights_w_pt: defaults.traffic_lights_w_pt,
            caption_btns_w_pt: defaults.caption_btns_w_pt,
            exit_banner_h_pt: ui.exit_banner_h,
        }
    }
}

impl Default for TopBarMetrics {
    fn default() -> Self {
        Self {
            height_pt: 36.0,
            traffic_lights_w_pt: 72.0,
            caption_btns_w_pt: 138.0,
            exit_banner_h_pt: EXIT_BANNER_HEIGHT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopoverKind {
    #[default]
    None,
    Workspace,
    Settings,
    SshHosts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopoverAction {
    // Workspace popover actions
    SelectWorkspace(WorkspaceId),
    CreateWorkspace,
    RenameWorkspace(WorkspaceId),
    CycleWorkspaceColor(WorkspaceId),
    ToggleWorkspaceIconPicker(WorkspaceId),
    SelectWorkspaceIcon(WorkspaceId, String),
    DeleteWorkspaceRequest(WorkspaceId),
    DeleteWorkspaceConfirm(WorkspaceId),
    DeleteWorkspaceCancel,
    // Settings popover actions (kept for backwards compatibility and shortcut helpers)
    SelectTheme(String),
    PrevTheme,
    NextTheme,
    FontSizeDecrease,
    FontSizeIncrease,
    FontSizeReset,
    OpacityDecrease,
    OpacityIncrease,
    ToggleRemoteServer,
    OpenConfigFile,
    StopServerRequest,
    StopServerConfirm,
    StopServerCancel,
    FitRemotePty,
    // SSH Quick Connect popover actions
    ConnectSshHost(usize),
    OpenSshSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    None,
    TrafficLights,
    WorkspaceButton,
    SettingsButton,
    Tab(TabId),
    TabClose(TabId),
    InlineTabRenameField(TabId),
    NewTabButton,
    WindowDrag,
    CaptionMin,
    CaptionMax,
    CaptionClose,
    ExitBannerRestart(TabId),
    EmptyStateNewTab,
    PopoverBackground,
    PopoverItem(PopoverAction),
    ModalBackdrop,
    ModalSurface,
    ModalItem(ModalAction),
    ContextMenuBackdrop,
    ContextMenuItem(ContextMenuAction),
    SearchBarSurface,
    SearchBarInput,
    SearchBarToggleCase,
    SearchBarToggleRegex,
    SearchBarClose,
    Terminal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChromeButton {
    pub rect: RectF,
    pub label: String,
    pub sublabel: Option<String>,
    pub target: HitTarget,
    pub enabled: bool,
    pub active: bool,
    pub hovered: bool,
    pub danger: bool,
    pub color_dot: Option<Rgb>,
    pub icon_index: Option<u8>,
    pub icon_atlas: IconAtlasKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TabChromeItem {
    pub tab_id: TabId,
    pub title: String,
    pub rect: RectF,
    pub close_rect: RectF,
    pub active: bool,
    pub attention: bool,
    pub exited_abnormal: bool,
    pub agent_status: TabAgentStatus,
    pub runtime_status: PaneRuntimeStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExitBannerLayout {
    pub rect: RectF,
    pub tab_id: TabId,
    pub message: String,
    pub restart_button: ChromeButton,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmptyStateLayout {
    pub message: String,
    pub new_tab_button: ChromeButton,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PopoverLayout {
    pub kind: PopoverKind,
    pub rect: RectF,
    pub title: String,
    pub notices: Vec<String>,
    pub items: Vec<ChromeButton>,
}

/// Named chrome snapshot for the top-right Search Bar overlay.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchBarChrome {
    pub field: TextFieldState,
    pub focused: bool,
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub count_label: String,
    pub has_error: bool,
}

/// Snapshot of state required to compute the pure UI Chrome layout.
/// Layout snapshot of the non-modal top-right Search Bar overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchBarLayout {
    pub rect: RectF,
    pub input_rect: RectF,
    pub case_rect: RectF,
    pub regex_rect: RectF,
    pub close_rect: RectF,
    pub field: TextFieldState,
    pub focused: bool,
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub count_label: String,
    pub has_error: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChromeViewState {
    pub workspaces: Vec<Workspace>,
    pub active_workspace_id: Option<WorkspaceId>,
    pub tabs: Vec<TabMeta>,
    pub active_tab_id: Option<TabId>,
    pub popover: PopoverKind,
    pub active_modal: ActiveModal,
    pub inline_tab_rename: Option<InlineTabRename>,
    pub context_menu: Option<ContextMenuState>,
    pub hovered_url_spans: Vec<CellSpan>,
    pub hovered_url_clickable: bool,
    pub power_tier: PowerTier,
    pub ssh_popover_selected_index: usize,
    pub ssh_popover_scroll_offset: usize,
    pub config: Config,
    pub history_dir_display: String,
    pub is_macos: bool,
    pub is_remote: bool,
    pub remote_host_label: Option<String>,
    pub remote_listening: Option<String>,
    pub remote_tunnel: RemoteTunnelState,
    pub remote_tunnel_logs: Vec<TunnelLogEntry>,
    pub remote_enabled: bool,
    pub remote_password_configured: bool,
    pub connected_clients: usize,
    pub version_skew_notice: bool,
    pub conpty_fallback: bool,
    pub history_encryption_paused: bool,
    pub theme_name: String,
    pub available_themes: Vec<String>,
    pub font_family: String,
    pub font_size: f32,
    pub opacity: f32,
    pub pending_delete_workspace: Option<WorkspaceId>,
    pub icon_picker_workspace: Option<WorkspaceId>,
    pub pending_stop_server_confirm: bool,
    pub status_message: Option<String>,
    pub search_bar: Option<SearchBarChrome>,
    pub hovered_target: Option<HitTarget>,
    pub metrics: TopBarMetrics,
    /// Optional measured logical UI font advance width in pt (falls back to `UiMetrics`).
    pub ui_cell_w: Option<f32>,
    /// Optional measured logical UI font line height in pt (falls back to `UiMetrics`).
    pub ui_cell_h: Option<f32>,
    /// Optional full per-character logical advance table for the active UI font.
    pub ui_font_metrics: Option<Arc<UiFontMetrics>>,
    /// `true` once the first `StateSnapshot` from the server has been applied (defaults to `true`
    /// for standalone layout tests; `false` during initial connect to suppress `"New Tab"` flash).
    pub initial_sync_complete: bool,
}

impl Default for ChromeViewState {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            active_workspace_id: None,
            tabs: Vec::new(),
            active_tab_id: None,
            popover: PopoverKind::None,
            active_modal: ActiveModal::None,
            inline_tab_rename: None,
            context_menu: None,
            hovered_url_spans: Vec::new(),
            hovered_url_clickable: false,
            power_tier: PowerTier::Full,
            ssh_popover_selected_index: 0,
            ssh_popover_scroll_offset: 0,
            config: Config::default(),
            history_dir_display: "~/.dorat/history".to_string(),
            is_macos: cfg!(target_os = "macos"),
            is_remote: false,
            remote_host_label: None,
            remote_listening: None,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
            remote_enabled: false,
            remote_password_configured: false,
            connected_clients: 0,
            version_skew_notice: false,
            conpty_fallback: false,
            history_encryption_paused: false,
            theme_name: "Catppuccin Mocha".to_string(),
            available_themes: Vec::new(),
            font_family: dorat_core::config::default_font_family().to_string(),
            font_size: dorat_core::config::DEFAULT_FONT_SIZE,
            opacity: dorat_core::config::DEFAULT_OPACITY,
            pending_delete_workspace: None,
            icon_picker_workspace: None,
            pending_stop_server_confirm: false,
            status_message: None,
            search_bar: None,
            hovered_target: None,
            metrics: TopBarMetrics::default(),
            ui_cell_w: None,
            ui_cell_h: None,
            ui_font_metrics: None,
            initial_sync_complete: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChromeLayout {
    pub platform: PlatformChrome,
    pub win_w: f32,
    pub win_h: f32,
    pub topbar_rect: RectF,
    pub traffic_lights_rect: Option<RectF>,
    pub workspace_button: ChromeButton,
    pub settings_button: ChromeButton,
    pub tabs: Vec<TabChromeItem>,
    pub drag_gap_rect: RectF,
    pub new_tab_button: ChromeButton,
    pub caption_min: Option<ChromeButton>,
    pub caption_max: Option<ChromeButton>,
    pub caption_close: Option<ChromeButton>,
    pub exit_banner: Option<ExitBannerLayout>,
    pub empty_state: Option<EmptyStateLayout>,
    pub popover: Option<PopoverLayout>,
    pub modal: Option<ModalLayout>,
    pub inline_tab_rename: Option<InlineTabRename>,
    pub context_menu: Option<ContextMenuLayout>,
    pub search_bar: Option<SearchBarLayout>,
    pub hovered_url_spans: Vec<CellSpan>,
    pub hovered_url_clickable: bool,
    pub terminal_viewport: RectF,
}

/// Comfortable top padding (logical pt) between the top bar divider / exit banner
/// and the first terminal row.
pub const TERMINAL_TOP_PADDING_PT: f32 = 6.0;
/// Left and right padding (logical pt) keeping terminal columns clear of window edges & rounded corners.
pub const TERMINAL_SIDE_PADDING_PT: f32 = 4.0;
/// Bottom padding (logical pt) keeping the bottom terminal row clear of rounded window corners.
pub const TERMINAL_BOTTOM_PADDING_PT: f32 = 4.0;

pub const EXIT_BANNER_HEIGHT: f32 = 34.0;
const WORKSPACE_BTN_W: f32 = 30.0;
const SETTINGS_BTN_W: f32 = 30.0;
const NEW_TAB_BTN_W: f32 = SETTINGS_BTN_W;
const BTN_H: f32 = 26.0;
const TAB_MAX_W: f32 = 176.0;
const TAB_MIN_W: f32 = 68.0;
const TAB_CLOSE_SZ: f32 = 18.0;
const CTRL_GAP: f32 = 4.0;

/// Canonical desktop viewport geometry owned by `WindowSessionView` and updated by native shells.
/// All terminal viewport and grid derivations flow through this type as exact inverses of
/// [`min_desktop_window_size`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportGeometry {
    pub window_size_pt: (f32, f32),
    pub cell_size_pt: (f32, f32),
    pub dpi_scale: f32,
}

impl ViewportGeometry {
    /// Returns the logical terminal viewport `(width_pt, height_pt)` after subtracting chrome,
    /// terminal padding, and the optional abnormal-exit banner.
    pub fn terminal_viewport_pt(
        &self,
        metrics: TopBarMetrics,
        has_exit_banner: bool,
    ) -> (f32, f32) {
        let vp_w = (self.window_size_pt.0 - TERMINAL_SIDE_PADDING_PT * 2.0).max(1.0);
        let vp_h = (self.window_size_pt.1 - chrome_vertical_overhead_pt(metrics, has_exit_banner))
            .max(1.0);
        (vp_w, vp_h)
    }

    /// Returns the unscaled desktop grid `(cols, rows)` enforcing the `80×25` minimum floor.
    pub fn desktop_grid_size(&self, metrics: TopBarMetrics, has_exit_banner: bool) -> (u16, u16) {
        let (vp_w, vp_h) = self.terminal_viewport_pt(metrics, has_exit_banner);
        let cw = if self.cell_size_pt.0.is_finite() && self.cell_size_pt.0 > 0.0 {
            self.cell_size_pt.0
        } else {
            8.0
        };
        let ch = if self.cell_size_pt.1.is_finite() && self.cell_size_pt.1 > 0.0 {
            self.cell_size_pt.1
        } else {
            16.0
        };
        let target = compute_desktop_target_grid(vp_w, vp_h, cw, ch);
        (target.cols, target.rows)
    }
}

fn chrome_vertical_overhead_pt(metrics: TopBarMetrics, has_exit_banner: bool) -> f32 {
    let bar_h = if metrics.height_pt.is_finite() {
        metrics.height_pt.max(24.0)
    } else {
        TopBarMetrics::default().height_pt
    };
    let banner_h = if has_exit_banner {
        if metrics.exit_banner_h_pt.is_finite() {
            metrics.exit_banner_h_pt.max(EXIT_BANNER_HEIGHT)
        } else {
            EXIT_BANNER_HEIGHT
        }
    } else {
        0.0
    };
    bar_h + banner_h + TERMINAL_TOP_PADDING_PT + TERMINAL_BOTTOM_PADDING_PT
}

/// Returns the exact minimum logical window size `(width_pt, height_pt)` required for
/// `MIN_COLS (80) × MIN_ROWS (25)` unscaled cells plus top bar, terminal padding, and
/// optional abnormal-exit banner.
pub fn min_desktop_window_size(
    metrics: TopBarMetrics,
    cell_w: f32,
    cell_h: f32,
    has_exit_banner: bool,
) -> (f32, f32) {
    let cw = if cell_w.is_finite() && cell_w > 0.0 {
        cell_w
    } else {
        8.0
    };
    let ch = if cell_h.is_finite() && cell_h > 0.0 {
        cell_h
    } else {
        16.0
    };
    let min_w = f32::from(MIN_COLS) * cw + TERMINAL_SIDE_PADDING_PT * 2.0;
    let min_h = chrome_vertical_overhead_pt(metrics, has_exit_banner) + f32::from(MIN_ROWS) * ch;
    (min_w, min_h)
}

impl ChromeLayout {
    /// Builds an initial read-only layout before the first scene frame renders
    /// (used by native shells for lock-free hit-testing and minimum-size queries).
    pub fn initial(platform: PlatformChrome, win_w: f32, win_h: f32, ui_font_size: f32) -> Self {
        let is_macos = platform == PlatformChrome::MacOs;
        let state = ChromeViewState {
            config: Config {
                ui_font_size,
                ..Config::default()
            },
            is_macos,
            metrics: TopBarMetrics::for_ui_font_size(ui_font_size, is_macos),
            ..ChromeViewState::default()
        };
        Self::compute(platform, win_w, win_h, &state)
    }

    pub(crate) fn compute(
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        state: &ChromeViewState,
    ) -> Self {
        let win_w = if win_w.is_finite() { win_w.max(0.0) } else { 0.0 };
        let win_h = if win_h.is_finite() { win_h.max(0.0) } else { 0.0 };
        let lang = state.config.resolved_language();
        let ui = UiMetrics::from_font_size(state.config.ui_font_size);
        let ui_cell_w = state
            .ui_cell_w
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(ui.char_w);
        let ui_cell_h = state
            .ui_cell_h
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(ui.cell_h);
        let ui_font_metrics: Arc<UiFontMetrics> = state
            .ui_font_metrics
            .clone()
            .unwrap_or_else(|| Arc::new(UiFontMetrics::fallback(ui_cell_w, ui_cell_h)));
        let ui_line_h = (ui_cell_h + 4.5).max(ui.line_h);
        let bar_h = state.metrics.height_pt.max(ui.bar_h).max(24.0);
        let topbar_rect = RectF::new(0.0, 0.0, win_w, bar_h);
        let btn_h = (bar_h - 10.0).clamp(BTN_H, ui.btn_h.max(BTN_H));
        let btn_y = ((bar_h - btn_h) * 0.5).max(0.0);
        let workspace_btn_w = (btn_h + 4.0).max(WORKSPACE_BTN_W);
        let settings_btn_w = (btn_h + 4.0).max(SETTINGS_BTN_W);
        let new_tab_btn_w = (btn_h + 4.0).max(NEW_TAB_BTN_W);
        let tab_close_sz = (btn_h * 0.42).clamp(TAB_CLOSE_SZ, 26.0);
        let tab_min_w = (TAB_MIN_W * ui.scale.max(1.0)).min(140.0);
        let tab_max_w = (TAB_MAX_W * ui.scale.max(1.0)).min(320.0);

        let mut cursor_x = 6.0_f32;
        let traffic_lights_rect = match platform {
            PlatformChrome::MacOs => {
                let w = state.metrics.traffic_lights_w_pt.min(win_w);
                cursor_x = w + CTRL_GAP;
                Some(RectF::new(0.0, 0.0, w, bar_h))
            }
            PlatformChrome::Windows => None,
        };

        // Active workspace icon-only entry button (Workspace 64-icon atlas).
        let active_ws = state
            .active_workspace_id
            .as_deref()
            .and_then(|id| state.workspaces.iter().find(|w| w.id == id))
            .or_else(|| state.workspaces.first());
        let ws_icon_idx = active_ws
            .map(|w| workspace_icon_index(&w.icon))
            .unwrap_or(0);
        let workspace_button = ChromeButton {
            rect: RectF::new(cursor_x, btn_y, workspace_btn_w, btn_h),
            label: String::new(),
            sublabel: None,
            target: HitTarget::WorkspaceButton,
            enabled: true,
            active: state.popover == PopoverKind::Workspace,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::WorkspaceButton),
            danger: false,
            color_dot: None,
            icon_index: Some(ws_icon_idx),
            icon_atlas: IconAtlasKind::Workspace,
        };
        cursor_x = workspace_button.rect.right() + CTRL_GAP;

        // Settings button using modern Macintosh UI SVG atlas (`UiIconId::Settings`).
        let settings_active = state.popover == PopoverKind::Settings
            || matches!(
                state.active_modal,
                ActiveModal::Settings { .. }
                    | ActiveModal::ThemeBrowser { .. }
                    | ActiveModal::FontBrowser { .. }
            );
        let settings_button = ChromeButton {
            rect: RectF::new(cursor_x, btn_y, settings_btn_w, btn_h),
            label: String::new(),
            sublabel: Some(t(lang, StrKey::ChromeSettings).to_string()),
            target: HitTarget::SettingsButton,
            enabled: true,
            active: settings_active,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::SettingsButton),
            danger: false,
            color_dot: None,
            icon_index: Some(UiIconId::Settings.index()),
            icon_atlas: IconAtlasKind::Ui,
        };
        cursor_x = settings_button.rect.right() + 8.0;

        // Right-anchored controls:
        // - macOS:   `[+]` right-aligned against `win_w - 8.0`
        // - Windows: `[+] [—][□][×]` with `[+]` right-aligned against `cap_x0 - 8.0`
        let (caption_min, caption_max, caption_close, right_edge) = match platform {
            PlatformChrome::Windows => {
                let total_cap_w = state.metrics.caption_btns_w_pt.max(90.0);
                let each_w = total_cap_w / 3.0;
                let cap_x0 = (win_w - total_cap_w).max(cursor_x);
                let c_min = ChromeButton {
                    rect: RectF::new(cap_x0, 0.0, each_w, bar_h),
                    label: "\u{2014}".to_string(),
                    sublabel: None,
                    target: HitTarget::CaptionMin,
                    enabled: true,
                    active: false,
                    hovered: state.hovered_target.as_ref() == Some(&HitTarget::CaptionMin),
                    danger: false,
                    color_dot: None,
                    icon_index: None,
                    icon_atlas: IconAtlasKind::Ui,
                };
                let c_max = ChromeButton {
                    rect: RectF::new(cap_x0 + each_w, 0.0, each_w, bar_h),
                    label: "\u{25A1}".to_string(),
                    sublabel: None,
                    target: HitTarget::CaptionMax,
                    enabled: true,
                    active: false,
                    hovered: state.hovered_target.as_ref() == Some(&HitTarget::CaptionMax),
                    danger: false,
                    color_dot: None,
                    icon_index: None,
                    icon_atlas: IconAtlasKind::Ui,
                };
                let c_close = ChromeButton {
                    rect: RectF::new(cap_x0 + 2.0 * each_w, 0.0, each_w, bar_h),
                    label: "\u{00D7}".to_string(),
                    sublabel: None,
                    target: HitTarget::CaptionClose,
                    enabled: true,
                    active: false,
                    hovered: state.hovered_target.as_ref() == Some(&HitTarget::CaptionClose),
                    danger: true,
                    color_dot: None,
                    icon_index: None,
                    icon_atlas: IconAtlasKind::Ui,
                };
                (Some(c_min), Some(c_max), Some(c_close), (cap_x0 - 8.0).max(cursor_x))
            }
            PlatformChrome::MacOs => (None, None, None, (win_w - 8.0).max(cursor_x)),
        };

        let new_tab_x = (right_edge - new_tab_btn_w).max(cursor_x);
        let new_tab_button = ChromeButton {
            rect: RectF::new(new_tab_x, btn_y, new_tab_btn_w, btn_h),
            label: String::new(),
            sublabel: Some(t(lang, StrKey::ChromeNewTab).to_string()),
            target: HitTarget::NewTabButton,
            enabled: true,
            active: state.popover == PopoverKind::SshHosts,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::NewTabButton),
            danger: false,
            color_dot: None,
            icon_index: Some(UiIconId::Plus.index()),
            icon_atlas: IconAtlasKind::Ui,
        };

        // Middle tab strip between settings_button and drag gap / new_tab_button
        let right_cluster_x = new_tab_button.rect.x;
        let strip_left = cursor_x;
        let strip_right = (right_cluster_x - 6.0).max(strip_left);
        let avail_strip_w = (strip_right - strip_left).max(0.0);

        let min_drag_reserve = if avail_strip_w > 240.0 { 36.0 } else { 0.0 };
        let tab_budget_w = (avail_strip_w - min_drag_reserve).max(0.0);

        let mut tabs = Vec::with_capacity(state.tabs.len());
        let mut tab_x = strip_left;
        if !state.tabs.is_empty() && tab_budget_w >= 24.0 {
            let count = state.tabs.len() as f32;
            let total_gaps = (count - 1.0).max(0.0) * CTRL_GAP;
            let raw_tab_w = ((tab_budget_w - total_gaps) / count).clamp(tab_min_w, tab_max_w);
            let tab_w = if raw_tab_w * count + total_gaps > avail_strip_w {
                ((avail_strip_w - total_gaps) / count).max(28.0)
            } else {
                raw_tab_w
            };

            for tab in &state.tabs {
                if tab_x + 24.0 > strip_right {
                    break;
                }
                let actual_w = tab_w.min(strip_right - tab_x).max(0.0);
                let rect = RectF::new(tab_x, btn_y, actual_w, btn_h);
                let close_x = (rect.right() - tab_close_sz - 4.0).max(rect.x + 2.0);
                let close_y = rect.y + (rect.h - tab_close_sz) * 0.5;
                let close_rect = RectF::new(
                    close_x,
                    close_y,
                    tab_close_sz.min((rect.right() - close_x).max(0.0)),
                    tab_close_sz,
                );
                tabs.push(TabChromeItem {
                    tab_id: tab.id.clone(),
                    title: tab.display_title().to_string(),
                    rect,
                    close_rect,
                    active: state.active_tab_id.as_deref() == Some(tab.id.as_str()),
                    attention: tab.attention,
                    exited_abnormal: matches!(tab.exit_state, TabExitState::ExitedAbnormal { .. }),
                    agent_status: tab.agent_status,
                    runtime_status: tab.runtime_status.clone(),
                });
                tab_x = rect.right() + CTRL_GAP;
            }
        }

        let drag_start_x = tabs
            .last()
            .map(|t| t.rect.right())
            .unwrap_or(strip_left)
            .min(right_cluster_x);
        let drag_gap_rect = RectF::new(
            drag_start_x,
            0.0,
            (right_cluster_x - drag_start_x).max(0.0),
            bar_h,
        );

        // Active tab abnormal exit banner (non-zero / signaled exit)
        let active_tab = state
            .active_tab_id
            .as_deref()
            .and_then(|id| state.tabs.iter().find(|t| t.id == id));

        let mut content_y = bar_h;
        let exit_banner = active_tab.and_then(|tab| match &tab.exit_state {
            TabExitState::Running => None,
            TabExitState::ExitedAbnormal { code, signal } => {
                let exit_banner_h = ui.exit_banner_h;
                let banner_rect = RectF::new(0.0, content_y, win_w, exit_banner_h);
                content_y += exit_banner_h;
                let code_str = code.to_string();
                let message = match signal {
                    Some(sig) => {
                        let sig_str = sig.to_string();
                        tf(
                            lang,
                            StrKey::ChromeExitBannerSignal,
                            &[("signal", sig_str.as_str()), ("code", code_str.as_str())],
                        )
                    }
                    None => tf(
                        lang,
                        StrKey::ChromeExitBannerCode,
                        &[("code", code_str.as_str())],
                    ),
                };
                let restart_label = t(lang, StrKey::ChromeRestart);
                let restart_w = measure_button_width_scaled(
                    restart_label,
                    false,
                    84.0,
                    (win_w * 0.35).max(84.0),
                    &ui_font_metrics,
                );
                let restart_h = ui.restart_btn_h;
                let restart_rect = RectF::new(
                    (win_w - restart_w - 12.0).max(8.0),
                    banner_rect.y + (exit_banner_h - restart_h) * 0.5,
                    restart_w,
                    restart_h,
                );
                let restart_target = HitTarget::ExitBannerRestart(tab.id.clone());
                Some(ExitBannerLayout {
                    rect: banner_rect,
                    tab_id: tab.id.clone(),
                    message,
                    restart_button: ChromeButton {
                        rect: restart_rect,
                        label: restart_label.to_string(),
                        sublabel: None,
                        target: restart_target.clone(),
                        enabled: true,
                        active: false,
                        hovered: state.hovered_target.as_ref() == Some(&restart_target),
                        danger: false,
                        color_dot: None,
                        icon_index: None,
                        icon_atlas: IconAtlasKind::Ui,
                    },
                })
            }
        });

        let avail_h = (win_h - content_y).max(0.0);
        let term_top_pad = TERMINAL_TOP_PADDING_PT.min(avail_h);
        let term_y = content_y + term_top_pad;
        let rem_h = (win_h - term_y).max(0.0);
        let term_bottom_pad = TERMINAL_BOTTOM_PADDING_PT.min(rem_h);
        let term_h = (rem_h - term_bottom_pad).max(0.0);
        let term_side_pad = TERMINAL_SIDE_PADDING_PT.min(win_w * 0.5);
        let term_x = term_side_pad;
        let term_w = (win_w - term_side_pad * 2.0).max(0.0);
        let terminal_viewport = RectF::new(term_x, term_y, term_w, term_h);

        // Empty state for 0-tab workspaces (named or unnamed) — suppressed before initial
        // `StateSnapshot` arrives or while a blocking remote lifecycle modal is shown so startup
        // and disconnect overlays never flash a misleading "No open tabs / New Tab".
        let empty_state = if state.initial_sync_complete
            && state.tabs.is_empty()
            && active_tab.is_none()
            && !matches!(
                state.active_modal,
                ActiveModal::RemoteConnecting { .. }
                    | ActiveModal::RemoteConnectFailed { .. }
                    | ActiveModal::RemoteServerStopped { .. }
            ) {
            let msg = match active_ws.and_then(|w| w.name.as_deref()) {
                Some(name) if !name.trim().is_empty() => {
                    tf(lang, StrKey::ChromeWorkspaceHasNoTabs, &[("name", name)])
                }
                _ => t(lang, StrKey::ChromeNoOpenTabs).to_string(),
            };
            let new_tab_label = t(lang, StrKey::ChromeNewTab);
            let btn_w = measure_button_width_scaled(
                new_tab_label,
                true,
                128.0,
                (terminal_viewport.w - 16.0).max(128.0),
                &ui_font_metrics,
            );
            let btn_h = (ui.row_h + 4.0).max(32.0);
            let cx = terminal_viewport.x + (terminal_viewport.w - btn_w) * 0.5;
            let cy = terminal_viewport.y + (terminal_viewport.h - btn_h) * 0.5 + 16.0;
            Some(EmptyStateLayout {
                message: msg,
                new_tab_button: ChromeButton {
                    rect: RectF::new(cx.max(8.0), cy.max(term_y + 24.0), btn_w, btn_h),
                    label: new_tab_label.to_string(),
                    sublabel: None,
                    target: HitTarget::EmptyStateNewTab,
                    enabled: true,
                    active: true,
                    hovered: state.hovered_target.as_ref() == Some(&HitTarget::EmptyStateNewTab),
                    danger: false,
                    color_dot: None,
                    icon_index: Some(UiIconId::Plus.index()),
                    icon_atlas: IconAtlasKind::Ui,
                },
            })
        } else {
            None
        };

        // Popover overlays
        let popover = match state.popover {
            PopoverKind::None => None,
            PopoverKind::Workspace => Some(build_workspace_popover(
                workspace_button.rect.x,
                bar_h + 4.0,
                win_w,
                win_h,
                state,
                lang,
            )),
            PopoverKind::Settings => Some(build_settings_popover(
                settings_button.rect.x,
                bar_h + 4.0,
                win_w,
                win_h,
                state,
                lang,
            )),
            PopoverKind::SshHosts => Some(build_ssh_hosts_popover(
                new_tab_button.rect.right(),
                bar_h + 4.0,
                win_w,
                win_h,
                state,
                lang,
            )),
        };

        // Foreground modal layout (strictly clamped inside win_w x win_h)
        let modal_input = ModalLayoutInput {
            modal: &state.active_modal,
            win_w,
            win_h,
            is_macos: state.is_macos,
            is_remote: state.is_remote,
            remote_host_label: state.remote_host_label.as_deref(),
            remote_listening: state.remote_listening.as_deref(),
            remote_tunnel: &state.remote_tunnel,
            remote_tunnel_logs: &state.remote_tunnel_logs,
            connected_clients: state.connected_clients,
            history_dir_display: &state.history_dir_display,
            history_encryption_paused: state.history_encryption_paused,
            config: &state.config,
            resolved_theme_name: &state.theme_name,
            status_message: state.status_message.as_deref(),
            hovered_target: state.hovered_target.as_ref(),
            ui_char_advance: ui_cell_w,
            ui_line_height: ui_line_h,
            ui_font_metrics: Some(&ui_font_metrics),
            power_tier: state.power_tier,
        };
        let modal = compute_modal_layout(&modal_input);

        // Context menu layout (terminal selection or topbar tab right-click + workspace submenu)
        let context_menu = state.context_menu.as_ref().map(|menu| {
            compute_context_menu_layout(
                menu,
                &state.workspaces,
                win_w,
                win_h,
                state.hovered_target.as_ref(),
                lang,
                &ui_font_metrics,
                ui.row_h,
            )
        });

        let search_bar = state.search_bar.as_ref().map(|sb| {
            let bar_w = 340.0_f32.min((terminal_viewport.w - 16.0).max(200.0));
            let bar_h = 30.0_f32;
            let bar_x = (terminal_viewport.right() - bar_w - 10.0).max(terminal_viewport.x + 4.0);
            let bar_y = terminal_viewport.y + 8.0;
            let rect = RectF::new(bar_x, bar_y, bar_w, bar_h);
            let close_rect = RectF::new(rect.right() - 24.0, bar_y + 4.0, 20.0, 22.0);
            let regex_rect = RectF::new(close_rect.x - 28.0, bar_y + 4.0, 24.0, 22.0);
            let case_rect = RectF::new(regex_rect.x - 28.0, bar_y + 4.0, 24.0, 22.0);
            let count_w = 50.0_f32;
            let input_rect = RectF::new(
                bar_x + 6.0,
                bar_y + 4.0,
                (case_rect.x - count_w - bar_x - 10.0).max(60.0),
                22.0,
            );
            SearchBarLayout {
                rect,
                input_rect,
                case_rect,
                regex_rect,
                close_rect,
                field: sb.field.clone(),
                focused: sb.focused,
                case_sensitive: sb.case_sensitive,
                regex_mode: sb.regex_mode,
                count_label: sb.count_label.clone(),
                has_error: sb.has_error,
            }
        });

        Self {
            platform,
            win_w,
            win_h,
            topbar_rect,
            traffic_lights_rect,
            workspace_button,
            settings_button,
            tabs,
            drag_gap_rect,
            new_tab_button,
            caption_min,
            caption_max,
            caption_close,
            exit_banner,
            empty_state,
            popover,
            modal,
            inline_tab_rename: state.inline_tab_rename.clone(),
            context_menu,
            search_bar,
            hovered_url_spans: state.hovered_url_spans.clone(),
            hovered_url_clickable: state.hovered_url_clickable,
            terminal_viewport,
        }
    }

    /// Returns the terminal viewport rectangle (including top padding below top bar / exit banner).
    pub fn terminal_rect(&self) -> RectF {
        self.terminal_viewport
    }

    /// Finds the topbar tab pill containing `(x, y)` when no blocking foreground modal is open.
    pub fn tab_at(&self, x: f32, y: f32) -> Option<&TabChromeItem> {
        if !x.is_finite() || !y.is_finite() || self.modal.is_some() || !self.topbar_rect.contains(x, y) {
            return None;
        }
        self.tabs.iter().find(|tab| tab.rect.contains(x, y))
    }

    /// Hit-tests window-local coordinates `(x, y)` in logical points matching `compute`.
    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if !x.is_finite() || !y.is_finite() {
            return HitTarget::None;
        }

        // 0. Open selection context menu captures clicks first.
        if let Some(menu) = &self.context_menu {
            return menu.hit_test(x, y);
        }

        // 1. Open foreground modal captures all clicks before popovers/topbar/terminal.
        if let Some(modal) = &self.modal {
            // Keep Windows native-style caption controls usable even while a non-dismissible
            // modal (such as Settings) is open, matching macOS native traffic-light behavior.
            if let Some(btn) = &self.caption_close
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionClose;
            }
            if let Some(btn) = &self.caption_max
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionMax;
            }
            if let Some(btn) = &self.caption_min
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionMin;
            }
            // Allow clicking the top-bar Settings button again to toggle Settings closed
            // while clicks anywhere on the terminal area stay captured (never hiding Settings).
            if self.settings_button.active && self.settings_button.rect.contains(x, y) {
                return HitTarget::SettingsButton;
            }
            return modal.hit_test(x, y);
        }

        // 2. Open popover captures clicks before topbar/terminal.
        if let Some(pop) = &self.popover {
            for item in &pop.items {
                if item.rect.contains(x, y) {
                    if item.enabled {
                        return item.target.clone();
                    }
                    return HitTarget::PopoverBackground;
                }
            }
            if pop.rect.contains(x, y) {
                return HitTarget::PopoverBackground;
            }
        }

        // 3. Top bar controls in exact order.
        if self.topbar_rect.contains(x, y) {
            if let Some(tl) = self.traffic_lights_rect
                && tl.contains(x, y)
            {
                return HitTarget::TrafficLights;
            }
            if self.workspace_button.rect.contains(x, y) {
                return HitTarget::WorkspaceButton;
            }
            if self.settings_button.rect.contains(x, y) {
                return HitTarget::SettingsButton;
            }
            for tab in &self.tabs {
                if let Some(inline) = &self.inline_tab_rename
                    && inline.tab_id == tab.tab_id
                    && tab.rect.contains(x, y)
                {
                    return HitTarget::InlineTabRenameField(tab.tab_id.clone());
                }
                if tab.close_rect.contains(x, y) {
                    return HitTarget::TabClose(tab.tab_id.clone());
                }
                if tab.rect.contains(x, y) {
                    return HitTarget::Tab(tab.tab_id.clone());
                }
            }
            if self.new_tab_button.rect.contains(x, y) {
                return HitTarget::NewTabButton;
            }
            if let Some(btn) = &self.caption_min
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionMin;
            }
            if let Some(btn) = &self.caption_max
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionMax;
            }
            if let Some(btn) = &self.caption_close
                && btn.rect.contains(x, y)
            {
                return HitTarget::CaptionClose;
            }
            return HitTarget::WindowDrag;
        }

        // 4. Exit banner restart button.
        if let Some(banner) = &self.exit_banner {
            if banner.restart_button.rect.contains(x, y) {
                return banner.restart_button.target.clone();
            }
            if banner.rect.contains(x, y) {
                return HitTarget::None;
            }
        }

        // 5. Empty workspace CTA button.
        if let Some(empty) = &self.empty_state
            && empty.new_tab_button.rect.contains(x, y)
        {
            return HitTarget::EmptyStateNewTab;
        }

        // 5b. Non-modal top-right Search Bar overlay.
        if let Some(sb) = &self.search_bar {
            if sb.close_rect.contains(x, y) {
                return HitTarget::SearchBarClose;
            }
            if sb.regex_rect.contains(x, y) {
                return HitTarget::SearchBarToggleRegex;
            }
            if sb.case_rect.contains(x, y) {
                return HitTarget::SearchBarToggleCase;
            }
            if sb.input_rect.contains(x, y) {
                return HitTarget::SearchBarInput;
            }
            if sb.rect.contains(x, y) {
                return HitTarget::SearchBarSurface;
            }
        }

        // 6. Terminal viewport.
        if self.terminal_viewport.contains(x, y) {
            return HitTarget::Terminal;
        }

        HitTarget::None
    }
}

fn build_workspace_popover(
    anchor_x: f32,
    anchor_y: f32,
    win_w: f32,
    win_h: f32,
    state: &ChromeViewState,
    lang: Language,
) -> PopoverLayout {
    let ui = UiMetrics::from_font_size(state.config.ui_font_size);
    let pop_w = (316.0 * ui.scale.clamp(1.0, 1.55)).min((win_w - 16.0).max(200.0));
    let pop_x = anchor_x.clamp(8.0, (win_w - pop_w - 8.0).max(8.0));
    let pad = 10.0_f32;
    let inner_w = (pop_w - pad * 2.0).max(0.0);
    let row_h = ui.row_h;
    let gap = 4.0_f32;
    let mut items = Vec::new();
    let notices = Vec::new();

    let mut y = anchor_y + (ui.cell_h + 14.5).round().max(30.0);

    let icon_btn_w = (row_h * 0.85).clamp(24.0, 44.0);
    let small_w = (row_h * 0.78).clamp(22.0, 40.0);
    let select_w = (inner_w - icon_btn_w - small_w * 2.0 - gap * 3.0).max(56.0);

    for ws in &state.workspaces {
        let is_active = state.active_workspace_id.as_deref() == Some(ws.id.as_str());
        let label = ws
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(DEFAULT_WORKSPACE_NAME)
            .to_string();
        let ws_icon_meta = resolve_workspace_icon(&ws.icon);

        // Workspace preset icon button (clicking opens the foreground icon picker modal)
        let icon_toggle_target =
            HitTarget::PopoverItem(PopoverAction::ToggleWorkspaceIconPicker(ws.id.clone()));
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, icon_btn_w, row_h),
            label: String::new(),
            sublabel: Some(t(lang, StrKey::ChromeChangeIcon).to_string()),
            target: icon_toggle_target.clone(),
            enabled: true,
            active: false,
            hovered: state.hovered_target.as_ref() == Some(&icon_toggle_target),
            danger: false,
            color_dot: None,
            icon_index: Some(ws_icon_meta.index),
            icon_atlas: IconAtlasKind::Workspace,
        });

        let select_x = pop_x + pad + icon_btn_w + gap;
        let select_target = HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws.id.clone()));
        items.push(ChromeButton {
            rect: RectF::new(select_x, y, select_w, row_h),
            label,
            sublabel: None,
            target: select_target.clone(),
            enabled: true,
            active: is_active,
            hovered: state.hovered_target.as_ref() == Some(&select_target),
            danger: false,
            color_dot: None,
            icon_index: None,
            icon_atlas: IconAtlasKind::Workspace,
        });

        // Modern Macintosh UI SVG action buttons: Rename, Trash
        let rename_target = HitTarget::PopoverItem(PopoverAction::RenameWorkspace(ws.id.clone()));
        items.push(ChromeButton {
            rect: RectF::new(select_x + select_w + gap, y, small_w, row_h),
            label: String::new(),
            sublabel: Some(t(lang, StrKey::CommonRename).to_string()),
            target: rename_target.clone(),
            enabled: true,
            active: false,
            hovered: state.hovered_target.as_ref() == Some(&rename_target),
            danger: false,
            color_dot: None,
            icon_index: Some(UiIconId::Rename.index()),
            icon_atlas: IconAtlasKind::Ui,
        });

        let delete_target =
            HitTarget::PopoverItem(PopoverAction::DeleteWorkspaceRequest(ws.id.clone()));
        items.push(ChromeButton {
            rect: RectF::new(select_x + select_w + small_w + gap * 2.0, y, small_w, row_h),
            label: String::new(),
            sublabel: Some(t(lang, StrKey::CommonDelete).to_string()),
            target: delete_target.clone(),
            enabled: true,
            active: false,
            hovered: state.hovered_target.as_ref() == Some(&delete_target),
            danger: true,
            color_dot: None,
            icon_index: Some(UiIconId::Trash.index()),
            icon_atlas: IconAtlasKind::Ui,
        });
        y += row_h + gap;
    }

    // "+ New Workspace" button at bottom (with UI Plus icon)
    y += 4.0;
    let create_target = HitTarget::PopoverItem(PopoverAction::CreateWorkspace);
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, inner_w, row_h),
        label: t(lang, StrKey::ChromeNewWorkspace).to_string(),
        sublabel: None,
        target: create_target.clone(),
        enabled: true,
        active: false,
        hovered: state.hovered_target.as_ref() == Some(&create_target),
        danger: false,
        color_dot: None,
        icon_index: Some(UiIconId::Plus.index()),
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + pad;

    let max_h = (win_h - anchor_y - 8.0).max(80.0);
    let pop_h = (y - anchor_y).min(max_h);

    PopoverLayout {
        kind: PopoverKind::Workspace,
        rect: RectF::new(pop_x, anchor_y, pop_w, pop_h),
        title: t(lang, StrKey::ChromeWorkspaces).to_string(),
        notices,
        items,
    }
}

fn build_settings_popover(
    anchor_x: f32,
    anchor_y: f32,
    win_w: f32,
    win_h: f32,
    state: &ChromeViewState,
    lang: Language,
) -> PopoverLayout {
    let ui = UiMetrics::from_font_size(state.config.ui_font_size);
    let pop_w = (296.0 * ui.scale.clamp(1.0, 1.55)).min((win_w - 16.0).max(180.0));
    let pop_x = anchor_x.clamp(8.0, (win_w - pop_w - 8.0).max(8.0));
    let pad = 10.0_f32;
    let inner_w = pop_w - pad * 2.0;
    let row_h = ui.row_h;
    let gap = 5.0_f32;

    let mut notices = Vec::new();
    let clients_str = state.connected_clients.to_string();
    if state.is_remote {
        let host = state
            .remote_host_label
            .as_deref()
            .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer));
        notices.push(tf(
            lang,
            StrKey::ChromeConnectedToRemoteAppearance,
            &[("host", host)],
        ));
    } else if let Some(addr) = &state.remote_listening {
        notices.push(tf(
            lang,
            StrKey::ChromeRemoteListeningClients,
            &[("addr", addr.as_str()), ("count", clients_str.as_str())],
        ));
    } else {
        notices.push(tf(
            lang,
            StrKey::ChromeLocalServerClients,
            &[("count", clients_str.as_str())],
        ));
    }
    if !state.is_remote
        && (state.remote_enabled || !matches!(state.remote_tunnel, RemoteTunnelState::Disabled))
    {
        let tunnel_line = match &state.remote_tunnel {
            RemoteTunnelState::Disabled => None,
            RemoteTunnelState::Connecting {
                stage,
                progress_pct,
                ..
            } => {
                let pct_str = progress_pct.to_string();
                Some(tf(
                    lang,
                    StrKey::ChromeTunnelProgress,
                    &[
                        ("stage", tunnel_stage_label(*stage, lang)),
                        ("pct", pct_str.as_str()),
                    ],
                ))
            }
            RemoteTunnelState::Connected {
                public_url,
                rtt_ms,
                ..
            } => match rtt_ms {
                Some(ms) => {
                    let ms_str = ms.to_string();
                    Some(tf(
                        lang,
                        StrKey::ChromeTunnelPublicWithRtt,
                        &[("url", public_url.as_str()), ("ms", ms_str.as_str())],
                    ))
                }
                None => Some(tf(
                    lang,
                    StrKey::ChromeTunnelPublic,
                    &[("url", public_url.as_str())],
                )),
            },
            RemoteTunnelState::Reconnecting { attempt, .. } => {
                let attempt_str = attempt.to_string();
                Some(tf(
                    lang,
                    StrKey::ChromeTunnelReconnecting,
                    &[("attempt", attempt_str.as_str())],
                ))
            }
            RemoteTunnelState::Error { .. } => {
                Some(t(lang, StrKey::ChromeTunnelErrorSeeSettings).to_string())
            }
        };
        if let Some(line) = tunnel_line {
            notices.push(line);
        }
    }
    if state.conpty_fallback {
        notices.push(t(lang, StrKey::ChromeConptyFallback).to_string());
    }
    if state.history_encryption_paused {
        notices.push(t(lang, StrKey::SettingsHistoryEncryptPausedWarning).to_string());
    }
    if state.version_skew_notice {
        notices.push(t(lang, StrKey::ChromeNewerVersionAvailable).to_string());
    }
    if let Some(msg) = &state.status_message {
        notices.push(msg.clone());
    }

    let title_h = (ui.cell_h + 12.5).round().max(28.0);
    let notice_h = (ui.cell_h * 0.82 + 5.0).round().max(18.0);
    let mut y = anchor_y + title_h + (notices.len() as f32) * notice_h + 4.0;
    let mut items = Vec::new();

    let step_w = (32.0 * ui.scale.max(1.0)).clamp(32.0, (inner_w * 0.25).max(32.0));
    let mid_w = (inner_w - step_w * 2.0 - gap * 2.0).max(60.0);
    let is_hovered = |t: &HitTarget| state.hovered_target.as_ref() == Some(t);
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "<".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::PrevTheme),
        enabled: true,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::PrevTheme)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: tf(
            lang,
            StrKey::ChromeThemeLabel,
            &[("name", state.theme_name.as_str())],
        ),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::NextTheme),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: ">".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::NextTheme),
        enabled: true,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::NextTheme)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + gap;

    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "A-".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeDecrease),
        enabled: state.font_size > dorat_core::config::MIN_FONT_SIZE,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::FontSizeDecrease)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: format!("{} {:.0}pt", state.font_family, state.font_size),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeReset),
        enabled: true,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::FontSizeReset)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: "A+".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeIncrease),
        enabled: state.font_size < dorat_core::config::MAX_FONT_SIZE,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::FontSizeIncrease)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + gap;

    let opacity_pct = (state.opacity * 100.0).round() as u32;
    let opacity_pct_str = opacity_pct.to_string();
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "-".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpacityDecrease),
        enabled: state.opacity > dorat_core::config::MIN_OPACITY + 0.001,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::OpacityDecrease)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: tf(
            lang,
            StrKey::ChromeOpacityLabel,
            &[("pct", opacity_pct_str.as_str())],
        ),
        sublabel: None,
        target: HitTarget::PopoverBackground,
        enabled: false,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: "+".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpacityIncrease),
        enabled: state.opacity < dorat_core::config::MAX_OPACITY - 0.001,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::OpacityIncrease)),
        danger: false,
        color_dot: None,
        icon_index: None,
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + gap;

    if state.is_remote {
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, inner_w, row_h),
            label: t(lang, StrKey::ChromeFitRemotePty).to_string(),
            sublabel: Some(t(lang, StrKey::ChromeFitRemotePtySub).to_string()),
            target: HitTarget::PopoverItem(PopoverAction::FitRemotePty),
            enabled: true,
            active: true,
            hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::FitRemotePty)),
            danger: false,
            color_dot: None,
            icon_index: None,
            icon_atlas: IconAtlasKind::Ui,
        });
        y += row_h + gap;
    } else {
        let toggle_label = if state.remote_enabled {
            t(lang, StrKey::ChromeRemoteAccessOnToggle).to_string()
        } else {
            t(lang, StrKey::ChromeRemoteAccessOffToggle).to_string()
        };
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, inner_w, row_h),
            label: toggle_label,
            sublabel: if !state.remote_enabled && !state.remote_password_configured {
                Some(t(lang, StrKey::ChromeRemoteAutoPasswordSub).to_string())
            } else {
                None
            },
            target: HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer),
            enabled: true,
            active: state.remote_enabled,
            hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer)),
            danger: false,
            color_dot: None,
            icon_index: None,
            icon_atlas: IconAtlasKind::Ui,
        });
        y += row_h + gap;
    }

    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, inner_w, row_h),
        label: t(lang, StrKey::ChromeOpenConfigToml).to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpenConfigFile),
        enabled: true,
        active: false,
        hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::OpenConfigFile)),
        danger: false,
        color_dot: None,
        icon_index: Some(UiIconId::ExternalLink.index()),
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + gap;

    if !state.is_remote {
        if state.pending_stop_server_confirm {
            let half_w = (inner_w - gap) * 0.5;
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, half_w, row_h),
                label: t(lang, StrKey::ChromeConfirmStopAll).to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerConfirm),
                enabled: true,
                active: false,
                hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::StopServerConfirm)),
                danger: true,
                color_dot: None,
                icon_index: None,
                icon_atlas: IconAtlasKind::Ui,
            });
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad + half_w + gap, y, half_w, row_h),
                label: t(lang, StrKey::CommonCancel).to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerCancel),
                enabled: true,
                active: false,
                hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::StopServerCancel)),
                danger: false,
                color_dot: None,
                icon_index: None,
                icon_atlas: IconAtlasKind::Ui,
            });
        } else {
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, inner_w, row_h),
                label: t(lang, StrKey::ChromeStopBackgroundServerQuit).to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerRequest),
                enabled: true,
                active: false,
                hovered: is_hovered(&HitTarget::PopoverItem(PopoverAction::StopServerRequest)),
                danger: true,
                color_dot: None,
                icon_index: None,
                icon_atlas: IconAtlasKind::Ui,
            });
        }
        y += row_h + gap;
    }

    y += pad - gap;
    let max_h = (win_h - anchor_y - 8.0).max(120.0);
    let pop_h = (y - anchor_y).min(max_h);

    PopoverLayout {
        kind: PopoverKind::Settings,
        rect: RectF::new(pop_x, anchor_y, pop_w, pop_h),
        title: if state.is_remote {
            t(lang, StrKey::ChromeSettingsRemote).to_string()
        } else {
            t(lang, StrKey::ChromeSettings).to_string()
        },
        notices,
        items,
    }
}

/// Computes the maximum number of SSH host rows that fit inside the `SshHosts` popover
/// above the pinned bottom "Manage SSH Hosts..." button within `win_h`.
pub fn max_visible_ssh_hosts(win_h: f32, anchor_y: f32, ui: &UiMetrics) -> usize {
    let max_h = (win_h - anchor_y - 8.0).max(80.0);
    let title_h = (ui.cell_h + 14.5).round().max(30.0);
    let pad = 10.0_f32;
    let gap = 4.0_f32;
    let row_h = ui.row_h;
    // Reserve space for title, divider gap before Manage button, Manage button row, and bottom pad.
    let reserved = title_h + 4.0 + row_h + pad;
    let avail = (max_h - reserved).max(0.0);
    let per_row = (row_h + gap).max(1.0);
    (avail / per_row).floor().max(1.0) as usize
}

fn build_ssh_hosts_popover(
    new_tab_right_x: f32,
    anchor_y: f32,
    win_w: f32,
    win_h: f32,
    state: &ChromeViewState,
    lang: Language,
) -> PopoverLayout {
    let ui = UiMetrics::from_font_size(state.config.ui_font_size);
    let pop_w = (260.0 * ui.scale.clamp(1.0, 1.55)).min((win_w - 16.0).max(180.0));
    let pop_x = (new_tab_right_x - pop_w).clamp(8.0, (win_w - pop_w - 8.0).max(8.0));
    let pad = 10.0_f32;
    let inner_w = (pop_w - pad * 2.0).max(0.0);
    let row_h = ui.row_h;
    let gap = 4.0_f32;
    let title_h = (ui.cell_h + 14.5).round().max(30.0);
    let notice_h = (ui.cell_h * 0.82 + 5.0).round().max(18.0);

    let hosts = &state.config.ssh_hosts;
    let selected = state.ssh_popover_selected_index.min(hosts.len());

    let mut notices = Vec::new();
    let mut items = Vec::new();
    let mut y = anchor_y + title_h;

    if hosts.is_empty() {
        notices.push(t(lang, StrKey::ChromeSshEmptyHint).to_string());
        y += notice_h + 4.0;
    } else {
        let max_vis = max_visible_ssh_hosts(win_h, anchor_y, &ui);
        let max_offset = hosts.len().saturating_sub(max_vis);
        let offset = state.ssh_popover_scroll_offset.min(max_offset);
        let end = (offset + max_vis).min(hosts.len());
        for (idx, host) in hosts.iter().enumerate().take(end).skip(offset) {
            let target = HitTarget::PopoverItem(PopoverAction::ConnectSshHost(idx));
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, inner_w, row_h),
                label: host.title.clone(),
                sublabel: None,
                target: target.clone(),
                enabled: true,
                active: selected == idx,
                hovered: state.hovered_target.as_ref() == Some(&target),
                danger: false,
                color_dot: None,
                icon_index: Some(UiIconId::ExternalLink.index()),
                icon_atlas: IconAtlasKind::Ui,
            });
            y += row_h + gap;
        }
    }

    y += 4.0;
    let manage_target = HitTarget::PopoverItem(PopoverAction::OpenSshSettings);
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, inner_w, row_h),
        label: t(lang, StrKey::ChromeSshManageHosts).to_string(),
        sublabel: None,
        target: manage_target.clone(),
        enabled: true,
        active: selected == hosts.len(),
        hovered: state.hovered_target.as_ref() == Some(&manage_target),
        danger: false,
        color_dot: None,
        icon_index: Some(UiIconId::Plus.index()),
        icon_atlas: IconAtlasKind::Ui,
    });
    y += row_h + pad;

    let max_h = (win_h - anchor_y - 8.0).max(80.0);
    let pop_h = (y - anchor_y).min(max_h);

    PopoverLayout {
        kind: PopoverKind::SshHosts,
        rect: RectF::new(pop_x, anchor_y, pop_w, pop_h),
        title: t(lang, StrKey::ChromeSshQuickConnect).to_string(),
        notices,
        items,
    }
}
