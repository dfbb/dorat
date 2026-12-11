//! Shared UI Chrome layout and hit-testing for macOS and Windows desktop windows.
//!
//! Enforces the locked left-to-right top bar order:
//! - macOS:   `[● ● ●] [ ◈ Work ▾ ] [ ⚙ ] [ Tab 1 × ] [ Tab 2 × ] ... [WindowDrag gap] [ + ]`
//! - Windows: `[ ◈ Work ▾ ] [ ⚙ ] [ Tab 1 × ] [ Tab 2 × ] ... [WindowDrag gap] [ + ] [ — ][ □ ][ × ]`

use dorat_core::Rgb;
use dorat_core::theme::parse_color;
use dorat_core::workspace::{TabExitState, TabId, TabMeta, Workspace, WorkspaceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformChrome {
    MacOs,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarMetrics {
    pub height_pt: f32,
    pub traffic_lights_w_pt: f32,
    pub caption_btns_w_pt: f32,
}

impl Default for TopBarMetrics {
    fn default() -> Self {
        Self {
            height_pt: 36.0,
            traffic_lights_w_pt: 72.0,
            caption_btns_w_pt: 138.0,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopoverAction {
    // Workspace popover actions
    SelectWorkspace(WorkspaceId),
    CreateWorkspace,
    RenameWorkspace(WorkspaceId),
    CycleWorkspaceColor(WorkspaceId),
    DeleteWorkspaceRequest(WorkspaceId),
    DeleteWorkspaceConfirm(WorkspaceId),
    DeleteWorkspaceCancel,
    // Settings popover actions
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    None,
    TrafficLights,
    WorkspaceButton,
    SettingsButton,
    Tab(TabId),
    TabClose(TabId),
    NewTabButton,
    WindowDrag,
    CaptionMin,
    CaptionMax,
    CaptionClose,
    ExitBannerRestart(TabId),
    EmptyStateNewTab,
    PopoverBackground,
    PopoverItem(PopoverAction),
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

/// Snapshot of state required to compute the pure UI Chrome layout.
#[derive(Debug, Clone, PartialEq)]
pub struct ChromeViewState {
    pub workspaces: Vec<Workspace>,
    pub active_workspace_id: Option<WorkspaceId>,
    pub tabs: Vec<TabMeta>,
    pub active_tab_id: Option<TabId>,
    pub popover: PopoverKind,
    pub is_remote: bool,
    pub remote_host_label: Option<String>,
    pub remote_listening: Option<String>,
    pub remote_enabled: bool,
    pub remote_password_configured: bool,
    pub connected_clients: usize,
    pub version_skew_notice: bool,
    pub conpty_fallback: bool,
    pub theme_name: String,
    pub available_themes: Vec<String>,
    pub font_family: String,
    pub font_size: f32,
    pub opacity: f32,
    pub pending_delete_workspace: Option<WorkspaceId>,
    pub pending_stop_server_confirm: bool,
    pub status_message: Option<String>,
    pub hovered_target: Option<HitTarget>,
    pub metrics: TopBarMetrics,
}

impl Default for ChromeViewState {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            active_workspace_id: None,
            tabs: Vec::new(),
            active_tab_id: None,
            popover: PopoverKind::None,
            is_remote: false,
            remote_host_label: None,
            remote_listening: None,
            remote_enabled: false,
            remote_password_configured: false,
            connected_clients: 0,
            version_skew_notice: false,
            conpty_fallback: false,
            theme_name: "Catppuccin Mocha".to_string(),
            available_themes: Vec::new(),
            font_family: dorat_core::config::default_font_family().to_string(),
            font_size: dorat_core::config::DEFAULT_FONT_SIZE,
            opacity: dorat_core::config::DEFAULT_OPACITY,
            pending_delete_workspace: None,
            pending_stop_server_confirm: false,
            status_message: None,
            hovered_target: None,
            metrics: TopBarMetrics::default(),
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
    pub terminal_viewport: RectF,
}

/// Comfortable top padding (logical pt) between the top bar divider / exit banner
/// and the first terminal row.
pub const TERMINAL_TOP_PADDING_PT: f32 = 6.0;

const EXIT_BANNER_HEIGHT: f32 = 34.0;
const NEW_TAB_BTN_W: f32 = 30.0;
const SETTINGS_BTN_W: f32 = 30.0;
const BTN_H: f32 = 26.0;
const TAB_MAX_W: f32 = 176.0;
const TAB_MIN_W: f32 = 68.0;
const TAB_CLOSE_SZ: f32 = 18.0;
const CTRL_GAP: f32 = 4.0;

impl ChromeLayout {
    pub fn compute(
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        state: &ChromeViewState,
    ) -> Self {
        let win_w = if win_w.is_finite() { win_w.max(0.0) } else { 0.0 };
        let win_h = if win_h.is_finite() { win_h.max(0.0) } else { 0.0 };
        let bar_h = state.metrics.height_pt.max(24.0);
        let topbar_rect = RectF::new(0.0, 0.0, win_w, bar_h);
        let btn_y = ((bar_h - BTN_H) * 0.5).max(0.0);

        let mut cursor_x = 6.0_f32;
        let traffic_lights_rect = match platform {
            PlatformChrome::MacOs => {
                let w = state.metrics.traffic_lights_w_pt.min(win_w);
                cursor_x = w + CTRL_GAP;
                Some(RectF::new(0.0, 0.0, w, bar_h))
            }
            PlatformChrome::Windows => None,
        };

        // Active workspace badge/button: [ ◈ Work ▾ ]
        let active_ws = state
            .active_workspace_id
            .as_deref()
            .and_then(|id| state.workspaces.iter().find(|w| w.id == id))
            .or_else(|| state.workspaces.first());
        let ws_label_text = active_ws
            .and_then(|w| w.name.as_deref())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or("Workspace");
        let ws_dot = active_ws
            .and_then(|w| parse_color(&w.color))
            .unwrap_or(Rgb::new(0x89, 0xB4, 0xFA));
        let ws_label = format!("\u{25C8} {ws_label_text} \u{25BE}");
        let ws_btn_w = ((ws_label_text.chars().count() as f32) * 7.5 + 52.0).clamp(104.0, 168.0);
        let workspace_button = ChromeButton {
            rect: RectF::new(cursor_x, btn_y, ws_btn_w, BTN_H),
            label: ws_label,
            sublabel: None,
            target: HitTarget::WorkspaceButton,
            enabled: true,
            active: state.popover == PopoverKind::Workspace,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::WorkspaceButton),
            danger: false,
            color_dot: Some(ws_dot),
        };
        cursor_x = workspace_button.rect.right() + CTRL_GAP;

        // Settings button: [ ⚙ ]
        let settings_button = ChromeButton {
            rect: RectF::new(cursor_x, btn_y, SETTINGS_BTN_W, BTN_H),
            label: "\u{2699}".to_string(),
            sublabel: None,
            target: HitTarget::SettingsButton,
            enabled: true,
            active: state.popover == PopoverKind::Settings,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::SettingsButton),
            danger: false,
            color_dot: None,
        };
        cursor_x = settings_button.rect.right() + 8.0;

        // Right-anchored controls: Windows caption buttons ([—][□][×]) + [ + ] NewTabButton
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
                };
                (Some(c_min), Some(c_max), Some(c_close), cap_x0 - 6.0)
            }
            PlatformChrome::MacOs => (None, None, None, (win_w - 8.0).max(cursor_x)),
        };

        let new_tab_x = (right_edge - NEW_TAB_BTN_W).max(cursor_x);
        let new_tab_button = ChromeButton {
            rect: RectF::new(new_tab_x, btn_y, NEW_TAB_BTN_W, BTN_H),
            label: "+".to_string(),
            sublabel: None,
            target: HitTarget::NewTabButton,
            enabled: true,
            active: false,
            hovered: state.hovered_target.as_ref() == Some(&HitTarget::NewTabButton),
            danger: false,
            color_dot: None,
        };

        // Middle tab strip between settings_button and drag gap / new_tab_button
        let strip_left = cursor_x;
        let strip_right = (new_tab_button.rect.x - 6.0).max(strip_left);
        let avail_strip_w = (strip_right - strip_left).max(0.0);

        // Leave a minimum drag gap when space permits, while giving tabs generous room.
        let min_drag_reserve = if avail_strip_w > 240.0 { 36.0 } else { 0.0 };
        let tab_budget_w = (avail_strip_w - min_drag_reserve).max(0.0);

        let mut tabs = Vec::with_capacity(state.tabs.len());
        let mut tab_x = strip_left;
        if !state.tabs.is_empty() && tab_budget_w >= 24.0 {
            let count = state.tabs.len() as f32;
            let total_gaps = (count - 1.0).max(0.0) * CTRL_GAP;
            let raw_tab_w = ((tab_budget_w - total_gaps) / count).clamp(TAB_MIN_W, TAB_MAX_W);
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
                let rect = RectF::new(tab_x, btn_y, actual_w, BTN_H);
                let close_x = (rect.right() - TAB_CLOSE_SZ - 4.0).max(rect.x + 2.0);
                let close_y = rect.y + (rect.h - TAB_CLOSE_SZ) * 0.5;
                let close_rect = RectF::new(
                    close_x,
                    close_y,
                    TAB_CLOSE_SZ.min((rect.right() - close_x).max(0.0)),
                    TAB_CLOSE_SZ,
                );
                tabs.push(TabChromeItem {
                    tab_id: tab.id.clone(),
                    title: tab.display_title().to_string(),
                    rect,
                    close_rect,
                    active: state.active_tab_id.as_deref() == Some(tab.id.as_str()),
                    attention: tab.attention,
                    exited_abnormal: matches!(tab.exit_state, TabExitState::ExitedAbnormal { .. }),
                });
                tab_x = rect.right() + CTRL_GAP;
            }
        }

        let drag_start_x = tabs
            .last()
            .map(|t| t.rect.right())
            .unwrap_or(strip_left)
            .min(new_tab_button.rect.x);
        let drag_gap_rect = RectF::new(
            drag_start_x,
            0.0,
            (new_tab_button.rect.x - drag_start_x).max(0.0),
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
                let banner_rect = RectF::new(0.0, content_y, win_w, EXIT_BANNER_HEIGHT);
                content_y += EXIT_BANNER_HEIGHT;
                let message = match signal {
                    Some(sig) => format!("Process terminated by signal {sig} (exit code {code})"),
                    None => format!("Process exited with code {code}"),
                };
                let restart_w = 84.0_f32;
                let restart_h = 24.0_f32;
                let restart_rect = RectF::new(
                    (win_w - restart_w - 12.0).max(8.0),
                    banner_rect.y + (EXIT_BANNER_HEIGHT - restart_h) * 0.5,
                    restart_w,
                    restart_h,
                );
                Some(ExitBannerLayout {
                    rect: banner_rect,
                    tab_id: tab.id.clone(),
                    message,
                    restart_button: ChromeButton {
                        rect: restart_rect,
                        label: "Restart".to_string(),
                        sublabel: None,
                        target: HitTarget::ExitBannerRestart(tab.id.clone()),
                        enabled: true,
                        active: false,
                        hovered: false,
                        danger: false,
                        color_dot: None,
                    },
                })
            }
        });

        let term_top_pad = TERMINAL_TOP_PADDING_PT.min((win_h - content_y).max(0.0));
        let term_y = content_y + term_top_pad;
        let terminal_viewport = RectF::new(0.0, term_y, win_w, (win_h - term_y).max(0.0));

        // Empty state for named empty workspaces (or remote with 0 tabs)
        let empty_state = if state.tabs.is_empty() && active_tab.is_none() {
            let msg = match active_ws.and_then(|w| w.name.as_deref()) {
                Some(name) if !name.trim().is_empty() => format!("Workspace \"{name}\" has no tabs"),
                _ => "No open tabs".to_string(),
            };
            let btn_w = 120.0_f32;
            let btn_h = 32.0_f32;
            let cx = terminal_viewport.x + (terminal_viewport.w - btn_w) * 0.5;
            let cy = terminal_viewport.y + (terminal_viewport.h - btn_h) * 0.5 + 16.0;
            Some(EmptyStateLayout {
                message: msg,
                new_tab_button: ChromeButton {
                    rect: RectF::new(cx.max(8.0), cy.max(term_y + 24.0), btn_w, btn_h),
                    label: "+ New Tab".to_string(),
                    sublabel: None,
                    target: HitTarget::EmptyStateNewTab,
                    enabled: true,
                    active: true,
                    hovered: false,
                    danger: false,
                    color_dot: None,
                },
            })
        } else {
            None
        };

        // Popover overlays
        let popover = match state.popover {
            PopoverKind::None => None,
            PopoverKind::Workspace => {
                Some(build_workspace_popover(workspace_button.rect.x, bar_h + 4.0, win_w, win_h, state))
            }
            PopoverKind::Settings => {
                Some(build_settings_popover(settings_button.rect.x, bar_h + 4.0, win_w, win_h, state))
            }
        };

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
            terminal_viewport,
        }
    }

    /// Returns the terminal viewport rectangle (including top padding below top bar / exit banner).
    pub fn terminal_rect(&self) -> RectF {
        self.terminal_viewport
    }

    /// Hit-tests window-local coordinates `(x, y)` in logical points/pixels matching `compute`.
    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if !x.is_finite() || !y.is_finite() {
            return HitTarget::None;
        }

        // 1. Open popover captures clicks first.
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

        // 2. Top bar controls in exact order.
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

        // 3. Exit banner restart button.
        if let Some(banner) = &self.exit_banner {
            if banner.restart_button.rect.contains(x, y) {
                return banner.restart_button.target.clone();
            }
            if banner.rect.contains(x, y) {
                return HitTarget::None;
            }
        }

        // 4. Empty workspace CTA button.
        if let Some(empty) = &self.empty_state
            && empty.new_tab_button.rect.contains(x, y)
        {
            return HitTarget::EmptyStateNewTab;
        }

        // 5. Terminal viewport.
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
) -> PopoverLayout {
    let pop_w = 272.0_f32.min((win_w - 16.0).max(160.0));
    let pop_x = anchor_x.clamp(8.0, (win_w - pop_w - 8.0).max(8.0));
    let pad = 10.0_f32;
    let row_h = 28.0_f32;
    let gap = 4.0_f32;
    let mut y = anchor_y + 30.0;
    let mut items = Vec::new();
    let mut notices = Vec::new();

    for ws in &state.workspaces {
        let is_active = state.active_workspace_id.as_deref() == Some(ws.id.as_str());
        let name = ws
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or("(Unnamed)");
        let label = format!("{name} ({})", ws.tab_ids.len());
        let dot = parse_color(&ws.color).unwrap_or(Rgb::new(0x89, 0xB4, 0xFA));

        let inner_w = pop_w - pad * 2.0;
        let small_w = 24.0_f32;
        let select_w = (inner_w - small_w * 3.0 - gap * 3.0).max(80.0);

        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, select_w, row_h),
            label,
            sublabel: None,
            target: HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws.id.clone())),
            enabled: true,
            active: is_active,
            hovered: false,
            danger: false,
            color_dot: Some(dot),
        });
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad + select_w + gap, y, small_w, row_h),
            label: "R".to_string(),
            sublabel: Some("Rename".to_string()),
            target: HitTarget::PopoverItem(PopoverAction::RenameWorkspace(ws.id.clone())),
            enabled: true,
            active: false,
            hovered: false,
            danger: false,
            color_dot: None,
        });
        items.push(ChromeButton {
            rect: RectF::new(
                pop_x + pad + select_w + small_w + gap * 2.0,
                y,
                small_w,
                row_h,
            ),
            label: "\u{25CF}".to_string(),
            sublabel: Some("Color".to_string()),
            target: HitTarget::PopoverItem(PopoverAction::CycleWorkspaceColor(ws.id.clone())),
            enabled: true,
            active: false,
            hovered: false,
            danger: false,
            color_dot: Some(dot),
        });
        items.push(ChromeButton {
            rect: RectF::new(
                pop_x + pad + select_w + small_w * 2.0 + gap * 3.0,
                y,
                small_w,
                row_h,
            ),
            label: "\u{00D7}".to_string(),
            sublabel: Some("Delete".to_string()),
            target: HitTarget::PopoverItem(PopoverAction::DeleteWorkspaceRequest(ws.id.clone())),
            enabled: true,
            active: false,
            hovered: false,
            danger: true,
            color_dot: None,
        });
        y += row_h + gap;

        if state.pending_delete_workspace.as_deref() == Some(ws.id.as_str()) {
            notices.push(format!("Confirm deleting \"{name}\" and its live tabs?"));
            let half_w = (inner_w - gap) * 0.5;
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, half_w, row_h),
                label: "Confirm Delete".to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::DeleteWorkspaceConfirm(ws.id.clone())),
                enabled: true,
                active: false,
                hovered: false,
                danger: true,
                color_dot: None,
            });
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad + half_w + gap, y, half_w, row_h),
                label: "Cancel".to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::DeleteWorkspaceCancel),
                enabled: true,
                active: false,
                hovered: false,
                danger: false,
                color_dot: None,
            });
            y += row_h + gap;
        }
    }

    // "+ New Workspace" button at bottom
    y += 4.0;
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, pop_w - pad * 2.0, row_h),
        label: "+ New Workspace".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::CreateWorkspace),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    y += row_h + pad;

    let max_h = (win_h - anchor_y - 8.0).max(80.0);
    let pop_h = (y - anchor_y).min(max_h);

    PopoverLayout {
        kind: PopoverKind::Workspace,
        rect: RectF::new(pop_x, anchor_y, pop_w, pop_h),
        title: "Workspaces".to_string(),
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
) -> PopoverLayout {
    let pop_w = 296.0_f32.min((win_w - 16.0).max(180.0));
    let pop_x = anchor_x.clamp(8.0, (win_w - pop_w - 8.0).max(8.0));
    let pad = 10.0_f32;
    let inner_w = pop_w - pad * 2.0;
    let row_h = 28.0_f32;
    let gap = 5.0_f32;

    let mut notices = Vec::new();
    if state.is_remote {
        let host = state
            .remote_host_label
            .as_deref()
            .unwrap_or("remote server");
        notices.push(format!("Connected to {host} (local appearance)"));
    } else if let Some(addr) = &state.remote_listening {
        notices.push(format!(
            "Remote: {addr} ({} client(s))",
            state.connected_clients
        ));
    } else {
        notices.push(format!("Local server ({} client(s))", state.connected_clients));
    }
    if state.conpty_fallback {
        notices.push("Using system kernel32 ConPTY fallback".to_string());
    }
    if state.version_skew_notice {
        notices.push("Newer dorat available — restart server when idle".to_string());
    }
    if let Some(msg) = &state.status_message {
        notices.push(msg.clone());
    }

    let mut y = anchor_y + 28.0 + (notices.len() as f32) * 18.0 + 4.0;
    let mut items = Vec::new();

    // Theme prev / label / next
    let step_w = 32.0_f32;
    let mid_w = (inner_w - step_w * 2.0 - gap * 2.0).max(60.0);
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "<".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::PrevTheme),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: format!("Theme: {}", state.theme_name),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::NextTheme),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: ">".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::NextTheme),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    y += row_h + gap;

    // Font size - / reset / +
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "A-".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeDecrease),
        enabled: state.font_size > dorat_core::config::MIN_FONT_SIZE,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: format!("{} {:.0}pt", state.font_family, state.font_size),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeReset),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: "A+".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::FontSizeIncrease),
        enabled: state.font_size < dorat_core::config::MAX_FONT_SIZE,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    y += row_h + gap;

    // Opacity - / display / +
    let opacity_pct = (state.opacity * 100.0).round() as u32;
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, step_w, row_h),
        label: "-".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpacityDecrease),
        enabled: state.opacity > dorat_core::config::MIN_OPACITY + 0.001,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + gap, y, mid_w, row_h),
        label: format!("Opacity: {opacity_pct}%"),
        sublabel: None,
        target: HitTarget::PopoverBackground,
        enabled: false,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad + step_w + mid_w + gap * 2.0, y, step_w, row_h),
        label: "+".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpacityIncrease),
        enabled: state.opacity < dorat_core::config::MAX_OPACITY - 0.001,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    y += row_h + gap;

    if state.is_remote {
        // Remote mode: Fit Remote PTY button, NO Stop Server / Remote Toggle
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, inner_w, row_h),
            label: "Fit Remote PTY".to_string(),
            sublabel: Some("Resize remote PTY to this window".to_string()),
            target: HitTarget::PopoverItem(PopoverAction::FitRemotePty),
            enabled: true,
            active: true,
            hovered: false,
            danger: false,
            color_dot: None,
        });
        y += row_h + gap;
    } else {
        // Local mode: Remote access toggle (disabled with hint if remote.password unset/short)
        let toggle_label = if !state.remote_password_configured {
            "Remote Access: Set password in config.toml".to_string()
        } else if state.remote_enabled {
            "Remote Access: On (Click to disable)".to_string()
        } else {
            "Remote Access: Off (Click to enable)".to_string()
        };
        items.push(ChromeButton {
            rect: RectF::new(pop_x + pad, y, inner_w, row_h),
            label: toggle_label,
            sublabel: if !state.remote_password_configured {
                Some("Requires remote.password >= 12 chars".to_string())
            } else {
                None
            },
            target: HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer),
            enabled: state.remote_password_configured,
            active: state.remote_enabled && state.remote_password_configured,
            hovered: false,
            danger: false,
            color_dot: None,
        });
        y += row_h + gap;
    }

    // Open config.toml
    items.push(ChromeButton {
        rect: RectF::new(pop_x + pad, y, inner_w, row_h),
        label: "Open config.toml".to_string(),
        sublabel: None,
        target: HitTarget::PopoverItem(PopoverAction::OpenConfigFile),
        enabled: true,
        active: false,
        hovered: false,
        danger: false,
        color_dot: None,
    });
    y += row_h + gap;

    // Local mode ONLY: Stop Background Server & Quit (2-step confirmation)
    if !state.is_remote {
        if state.pending_stop_server_confirm {
            let half_w = (inner_w - gap) * 0.5;
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, half_w, row_h),
                label: "Confirm Stop All".to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerConfirm),
                enabled: true,
                active: false,
                hovered: false,
                danger: true,
                color_dot: None,
            });
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad + half_w + gap, y, half_w, row_h),
                label: "Cancel".to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerCancel),
                enabled: true,
                active: false,
                hovered: false,
                danger: false,
                color_dot: None,
            });
        } else {
            items.push(ChromeButton {
                rect: RectF::new(pop_x + pad, y, inner_w, row_h),
                label: "Stop Background Server & Quit".to_string(),
                sublabel: None,
                target: HitTarget::PopoverItem(PopoverAction::StopServerRequest),
                enabled: true,
                active: false,
                hovered: false,
                danger: true,
                color_dot: None,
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
            "Settings (Remote)".to_string()
        } else {
            "Settings".to_string()
        },
        notices,
        items,
    }
}
