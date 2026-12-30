use dorat_core::i18n::{Language, StrKey, t};
use dorat_core::icons::UiIconId;
use dorat_core::keybindings::KeyCode;
use dorat_core::workspace::{TabId, Workspace, WorkspaceId};

use crate::chrome::{HitTarget, RectF};
use crate::render_scene::{IconAtlasKind, UiFontMetrics};

/// Target kind for the self-drawn right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContextMenuKind {
    /// Terminal right-click menu (`Copy` / `Paste` / `Search`, depending on selection and clipboard).
    #[default]
    Selection,
    /// Topbar tab right-click menu (`New`, `Rename`, `Move to` -> hover workspace list).
    Tab {
        tab_id: TabId,
        source_workspace_id: WorkspaceId,
    },
}

/// Actions offered by the right-click context menu (terminal or topbar tab).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuAction {
    Copy,
    Paste,
    Search,
    TabNew,
    TabRename,
    TabMoveToSubmenu,
    TabMoveToWorkspace(WorkspaceId),
}

/// State of the self-drawn right-click context menu.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub selected_text: String,
    pub can_paste: bool,
    pub hovered_idx: Option<usize>,
    pub kind: ContextMenuKind,
    pub submenu_open: bool,
    pub submenu_hovered_idx: Option<usize>,
    pub submenu_scroll_y: f32,
}

impl ContextMenuState {
    pub fn selection(x: f32, y: f32, selected_text: String, can_paste: bool) -> Self {
        Self {
            x,
            y,
            selected_text,
            can_paste,
            hovered_idx: None,
            kind: ContextMenuKind::Selection,
            submenu_open: false,
            submenu_hovered_idx: None,
            submenu_scroll_y: 0.0,
        }
    }

    pub fn tab(x: f32, y: f32, tab_id: TabId, source_workspace_id: WorkspaceId) -> Self {
        Self {
            x,
            y,
            selected_text: String::new(),
            can_paste: false,
            hovered_idx: None,
            kind: ContextMenuKind::Tab {
                tab_id,
                source_workspace_id,
            },
            submenu_open: false,
            submenu_hovered_idx: None,
            submenu_scroll_y: 0.0,
        }
    }

    /// Ordered `(action, enabled)` items for either Selection or Tab context menu.
    pub fn items(&self) -> Vec<(ContextMenuAction, bool)> {
        match &self.kind {
            ContextMenuKind::Selection => {
                if self.selected_text.is_empty() {
                    vec![(ContextMenuAction::Paste, self.can_paste)]
                } else {
                    vec![
                        (ContextMenuAction::Copy, true),
                        (ContextMenuAction::Paste, self.can_paste),
                        (ContextMenuAction::Search, true),
                    ]
                }
            }
            ContextMenuKind::Tab { .. } => vec![
                (ContextMenuAction::TabNew, true),
                (ContextMenuAction::TabRename, true),
                (ContextMenuAction::TabMoveToSubmenu, true),
            ],
        }
    }

    /// Steps keyboard focus for the arrow keys routed to this menu kind. Returns `true` if state
    /// changed (caller should mark dirty).
    pub fn step_focus(&mut self, key: KeyCode, workspaces: &[Workspace]) -> bool {
        match &self.kind {
            ContextMenuKind::Selection => {
                if !matches!(key, KeyCode::ArrowUp | KeyCode::ArrowDown) {
                    return false;
                }
                let items = self.items();
                let enabled_indices: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, enabled))| enabled.then_some(i))
                    .collect();
                if enabled_indices.is_empty() {
                    return false;
                }
                let next = match self
                    .hovered_idx
                    .and_then(|cur| enabled_indices.iter().position(|&i| i == cur))
                {
                    Some(pos) => {
                        let len = enabled_indices.len();
                        let next_pos = if key == KeyCode::ArrowDown {
                            (pos + 1) % len
                        } else {
                            (pos + len - 1) % len
                        };
                        enabled_indices[next_pos]
                    }
                    None => {
                        if key == KeyCode::ArrowUp {
                            *enabled_indices.last().expect("non-empty")
                        } else {
                            enabled_indices[0]
                        }
                    }
                };
                self.hovered_idx = Some(next);
                true
            }
            ContextMenuKind::Tab {
                source_workspace_id,
                ..
            } => {
                let enabled_ws_indices: Vec<usize> = workspaces
                    .iter()
                    .enumerate()
                    .filter_map(|(i, ws)| (ws.id != *source_workspace_id).then_some(i))
                    .collect();
                match key {
                    KeyCode::ArrowUp | KeyCode::ArrowDown => {
                        let step: isize = if key == KeyCode::ArrowDown { 1 } else { -1 };
                        if self.submenu_open && self.submenu_hovered_idx.is_some() {
                            if !enabled_ws_indices.is_empty() {
                                let cur_pos = self
                                    .submenu_hovered_idx
                                    .and_then(|idx| {
                                        enabled_ws_indices.iter().position(|&e| e == idx)
                                    })
                                    .unwrap_or(0);
                                let len = enabled_ws_indices.len() as isize;
                                let next_pos =
                                    ((cur_pos as isize + step).rem_euclid(len)) as usize;
                                self.submenu_hovered_idx = Some(enabled_ws_indices[next_pos]);
                            }
                        } else {
                            let next = match self.hovered_idx {
                                Some(i) => ((i as isize + step).rem_euclid(3)) as usize,
                                None => {
                                    if step > 0 {
                                        0
                                    } else {
                                        2
                                    }
                                }
                            };
                            self.hovered_idx = Some(next);
                            if next != 2 {
                                self.submenu_open = false;
                                self.submenu_hovered_idx = None;
                            }
                        }
                        true
                    }
                    KeyCode::ArrowRight => {
                        self.hovered_idx = Some(2);
                        self.submenu_open = true;
                        self.submenu_hovered_idx = enabled_ws_indices.first().copied();
                        true
                    }
                    KeyCode::ArrowLeft if self.submenu_open => {
                        self.submenu_open = false;
                        self.submenu_hovered_idx = None;
                        self.hovered_idx = Some(2);
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    /// Resolves the action triggered by `Enter` on the current menu state.
    pub fn enter_action(&self, workspaces: &[Workspace]) -> Option<ContextMenuAction> {
        match &self.kind {
            ContextMenuKind::Selection => {
                let items = self.items();
                if let Some(idx) = self.hovered_idx
                    && let Some((action, true)) = items.get(idx)
                {
                    return Some(action.clone());
                }
                items
                    .into_iter()
                    .find_map(|(action, enabled)| enabled.then_some(action))
            }
            ContextMenuKind::Tab { .. } => {
                if self.submenu_open
                    && let Some(ws_idx) = self.submenu_hovered_idx
                {
                    return workspaces
                        .get(ws_idx)
                        .map(|ws| ContextMenuAction::TabMoveToWorkspace(ws.id.clone()));
                }
                match self.hovered_idx.unwrap_or(0) {
                    2 => Some(ContextMenuAction::TabMoveToSubmenu),
                    1 => Some(ContextMenuAction::TabRename),
                    _ => Some(ContextMenuAction::TabNew),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuItemLayout {
    pub rect: RectF,
    pub label: String,
    pub trailing_label: Option<String>,
    pub ui_icon: UiIconId,
    pub icon_index: u8,
    pub icon_atlas: IconAtlasKind,
    pub action: ContextMenuAction,
    pub enabled: bool,
    pub hovered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuLayout {
    pub rect: RectF,
    pub items: Vec<ContextMenuItemLayout>,
    pub submenu_rect: Option<RectF>,
    pub submenu_bridge_rect: Option<RectF>,
    pub submenu_items: Vec<ContextMenuItemLayout>,
    pub submenu_scroll_y: f32,
    pub submenu_content_h: f32,
}

impl ContextMenuLayout {
    pub fn max_submenu_scroll(&self) -> f32 {
        match self.submenu_rect {
            Some(sub) => (self.submenu_content_h - sub.h).max(0.0),
            None => 0.0,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if let Some(sub_rect) = self.submenu_rect
            && sub_rect.contains(x, y)
        {
            for item in &self.submenu_items {
                if item.rect.contains(x, y) {
                    if item.enabled {
                        return HitTarget::ContextMenuItem(item.action.clone());
                    }
                    return HitTarget::ModalSurface;
                }
            }
            return HitTarget::ModalSurface;
        }
        for item in &self.items {
            if item.rect.contains(x, y) {
                if item.enabled {
                    return HitTarget::ContextMenuItem(item.action.clone());
                }
                return HitTarget::ModalSurface;
            }
        }
        if let Some(bridge) = self.submenu_bridge_rect
            && bridge.contains(x, y)
        {
            return HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToSubmenu);
        }
        if self.rect.contains(x, y) {
            HitTarget::ModalSurface
        } else {
            HitTarget::ContextMenuBackdrop
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_context_menu_layout(
    menu: &ContextMenuState,
    workspaces: &[Workspace],
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
    lang: Language,
    ui_font: &UiFontMetrics,
    ui_row_h: f32,
) -> ContextMenuLayout {
    let item_h = if ui_row_h.is_finite() {
        ui_row_h.max(28.0)
    } else {
        28.0
    };
    let pad = 6.0_f32;
    let gap = 4.0_f32;
    let specs = menu.items();

    match &menu.kind {
        ContextMenuKind::Selection => {
            let count = specs.len().max(1);
            let mut max_lbl_w = 0.0_f32;
            for (action, _) in &specs {
                let lbl = match action {
                    ContextMenuAction::Copy => t(lang, StrKey::CommonCopy),
                    ContextMenuAction::Paste => t(lang, StrKey::KeyActionPaste),
                    ContextMenuAction::Search => t(lang, StrKey::CommonSearch),
                    _ => "",
                };
                max_lbl_w = max_lbl_w.max(ui_font.measure_text(lbl, false, 0.9));
            }
            let desired_w = (max_lbl_w + 56.0).max(176.0);
            let w = desired_w.min((win_w - 16.0).max(120.0));
            let h = pad * 2.0 + item_h * (count as f32) + gap * ((count - 1) as f32);

            let x = if menu.x + w + 8.0 > win_w {
                (menu.x - w).max(8.0).min((win_w - w - 8.0).max(0.0))
            } else {
                menu.x.max(8.0)
            };
            let y = if menu.y + h + 8.0 > win_h {
                (menu.y - h).max(8.0).min((win_h - h - 8.0).max(0.0))
            } else {
                menu.y.max(8.0)
            };

            let inner_w = (w - pad * 2.0).max(0.0);
            let mut items = Vec::with_capacity(specs.len());
            for (idx, (action, enabled)) in specs.into_iter().enumerate() {
                let (label, ui_icon, icon_index, icon_atlas) = match &action {
                    ContextMenuAction::Copy => (
                        t(lang, StrKey::CommonCopy),
                        UiIconId::Copy,
                        UiIconId::Copy.index(),
                        IconAtlasKind::Ui,
                    ),
                    ContextMenuAction::Paste => (
                        t(lang, StrKey::KeyActionPaste),
                        UiIconId::Copy,
                        dorat_core::icons::workspace_icon_index("clipboard"),
                        IconAtlasKind::Workspace,
                    ),
                    ContextMenuAction::Search => (
                        t(lang, StrKey::CommonSearch),
                        UiIconId::Search,
                        UiIconId::Search.index(),
                        IconAtlasKind::Ui,
                    ),
                    _ => continue,
                };
                let row_y = y + pad + (idx as f32) * (item_h + gap);
                let hovered = enabled
                    && (menu.hovered_idx == Some(idx)
                        || hovered_target == Some(&HitTarget::ContextMenuItem(action.clone())));
                items.push(ContextMenuItemLayout {
                    rect: RectF::new(x + pad, row_y, inner_w, item_h),
                    label: label.to_string(),
                    trailing_label: None,
                    ui_icon,
                    icon_index,
                    icon_atlas,
                    action,
                    enabled,
                    hovered,
                });
            }

            ContextMenuLayout {
                rect: RectF::new(x, y, w, h),
                items,
                submenu_rect: None,
                submenu_bridge_rect: None,
                submenu_items: Vec::new(),
                submenu_scroll_y: 0.0,
                submenu_content_h: 0.0,
            }
        }
        ContextMenuKind::Tab {
            source_workspace_id,
            ..
        } => {
            let new_label = t(lang, StrKey::TabMenuNew);
            let rename_label = t(lang, StrKey::TabMenuRename);
            let move_label = t(lang, StrKey::TabMenuMoveTo);
            let max_lbl_w = ui_font
                .measure_text(new_label, false, 0.9)
                .max(ui_font.measure_text(rename_label, false, 0.9))
                .max(ui_font.measure_text(move_label, false, 0.9) + 16.0);
            let desired_w = (max_lbl_w + 56.0).max(168.0);
            let w = desired_w.min((win_w - 16.0).max(120.0));
            let h = pad * 2.0 + item_h * (specs.len() as f32) + gap * (specs.len().saturating_sub(1) as f32);

            let x = if menu.x + w + 8.0 > win_w {
                (menu.x - w).max(8.0).min((win_w - w - 8.0).max(0.0))
            } else {
                menu.x.max(8.0)
            };
            let y = if menu.y + h + 8.0 > win_h {
                (menu.y - h).max(8.0).min((win_h - h - 8.0).max(0.0))
            } else {
                menu.y.max(8.0)
            };

            let inner_w = (w - pad * 2.0).max(0.0);
            let mut move_rect = RectF::new(x + pad, y + pad, inner_w, item_h);
            let mut items = Vec::with_capacity(specs.len());
            for (idx, (action, enabled)) in specs.into_iter().enumerate() {
                let row_y = y + pad + (idx as f32) * (item_h + gap);
                let rect = RectF::new(x + pad, row_y, inner_w, item_h);
                let (label, trailing_label, ui_icon, icon_index, hovered) = match &action {
                    ContextMenuAction::TabNew => (
                        new_label,
                        None,
                        UiIconId::Plus,
                        UiIconId::Plus.index(),
                        menu.hovered_idx == Some(idx)
                            || hovered_target
                                == Some(&HitTarget::ContextMenuItem(ContextMenuAction::TabNew)),
                    ),
                    ContextMenuAction::TabRename => (
                        rename_label,
                        None,
                        UiIconId::Rename,
                        UiIconId::Rename.index(),
                        menu.hovered_idx == Some(idx)
                            || hovered_target
                                == Some(&HitTarget::ContextMenuItem(ContextMenuAction::TabRename)),
                    ),
                    ContextMenuAction::TabMoveToSubmenu => {
                        move_rect = rect;
                        (
                            move_label,
                            Some("›".to_string()),
                            UiIconId::ExternalLink,
                            UiIconId::ExternalLink.index(),
                            menu.submenu_open
                                || menu.hovered_idx == Some(idx)
                                || hovered_target
                                    == Some(&HitTarget::ContextMenuItem(
                                        ContextMenuAction::TabMoveToSubmenu,
                                    )),
                        )
                    }
                    _ => continue,
                };
                items.push(ContextMenuItemLayout {
                    rect,
                    label: label.to_string(),
                    trailing_label,
                    ui_icon,
                    icon_index,
                    icon_atlas: IconAtlasKind::Ui,
                    action,
                    enabled,
                    hovered,
                });
            }

            let main_rect = RectF::new(x, y, w, h);
            if !menu.submenu_open || workspaces.is_empty() {
                return ContextMenuLayout {
                    rect: main_rect,
                    items,
                    submenu_rect: None,
                    submenu_bridge_rect: None,
                    submenu_items: Vec::new(),
                    submenu_scroll_y: 0.0,
                    submenu_content_h: 0.0,
                };
            }

            let mut max_ws_w = 0.0_f32;
            for ws in workspaces {
                let label = ws
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(dorat_core::workspace::DEFAULT_WORKSPACE_NAME);
                max_ws_w = max_ws_w.max(ui_font.measure_text(label, false, 0.9));
            }
            let sub_w = (max_ws_w + 68.0)
                .clamp(168.0, 280.0)
                .min((win_w - 16.0).max(120.0));
            let count = workspaces.len();
            let sub_content_h = pad * 2.0
                + item_h * (count as f32)
                + gap * (count.saturating_sub(1) as f32);
            let max_sub_h = (win_h - 16.0).max(item_h + pad * 2.0);
            let sub_h = sub_content_h.min(max_sub_h);

            let bridge_gap = 4.0_f32;
            let right_x = main_rect.right() + bridge_gap;
            let (sub_x, bridge_x) = if right_x + sub_w + 8.0 <= win_w {
                (right_x, main_rect.right())
            } else {
                let lx = (main_rect.x - sub_w - bridge_gap).max(8.0);
                (lx, (main_rect.x - bridge_gap).max(0.0))
            };
            let desired_sub_y = move_rect.y - pad;
            let sub_y = desired_sub_y.clamp(8.0, (win_h - sub_h - 8.0).max(8.0));
            let sub_rect = RectF::new(sub_x, sub_y, sub_w, sub_h);
            let bridge_top = main_rect.y.min(sub_rect.y);
            let bridge_bottom = main_rect.bottom().max(sub_rect.bottom());
            let bridge_rect = RectF::new(
                bridge_x,
                bridge_top,
                bridge_gap,
                (bridge_bottom - bridge_top).max(item_h),
            );

            let max_scroll = (sub_content_h - sub_h).max(0.0);
            let scroll_y = if menu.submenu_scroll_y.is_finite() {
                menu.submenu_scroll_y.clamp(0.0, max_scroll)
            } else {
                0.0
            };
            let sub_inner_w = (sub_w - pad * 2.0).max(0.0);

            let mut submenu_items = Vec::with_capacity(count);
            for (idx, ws) in workspaces.iter().enumerate() {
                let label = ws
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(dorat_core::workspace::DEFAULT_WORKSPACE_NAME)
                    .to_string();
                let is_current = ws.id == *source_workspace_id;
                let enabled = !is_current;
                let action = ContextMenuAction::TabMoveToWorkspace(ws.id.clone());
                let row_y = sub_y + pad + (idx as f32) * (item_h + gap) - scroll_y;
                let row_rect = RectF::new(sub_x + pad, row_y, sub_inner_w, item_h);
                let hovered = enabled
                    && (menu.submenu_hovered_idx == Some(idx)
                        || hovered_target == Some(&HitTarget::ContextMenuItem(action.clone())));
                submenu_items.push(ContextMenuItemLayout {
                    rect: row_rect,
                    label,
                    trailing_label: if is_current {
                        Some("✓".to_string())
                    } else {
                        None
                    },
                    ui_icon: UiIconId::IconGrid,
                    icon_index: dorat_core::icons::workspace_icon_index(&ws.icon),
                    icon_atlas: IconAtlasKind::Workspace,
                    action,
                    enabled,
                    hovered,
                });
            }

            ContextMenuLayout {
                rect: main_rect,
                items,
                submenu_rect: Some(sub_rect),
                submenu_bridge_rect: Some(bridge_rect),
                submenu_items,
                submenu_scroll_y: scroll_y,
                submenu_content_h: sub_content_h,
            }
        }
    }
}

#[cfg(test)]
mod context_menu_layout_tests {
    use super::*;

    fn sample_workspaces() -> Vec<Workspace> {
        vec![
            Workspace {
                id: "ws1".to_string(),
                name: Some("Alpha".to_string()),
                color: "#89b4fa".to_string(),
                icon: "terminal".to_string(),
                tab_ids: vec!["t1".to_string()],
                last_active_tab_id: Some("t1".to_string()),
            },
            Workspace {
                id: "ws2".to_string(),
                name: Some("Beta".to_string()),
                color: "#a6e3a1".to_string(),
                icon: "rocket".to_string(),
                tab_ids: Vec::new(),
                last_active_tab_id: None,
            },
            Workspace {
                id: "ws3".to_string(),
                name: Some("Gamma".to_string()),
                color: "#f9e2af".to_string(),
                icon: "folder".to_string(),
                tab_ids: Vec::new(),
                last_active_tab_id: None,
            },
        ]
    }

    #[test]
    fn selection_and_tab_context_menu_layout_clamps_within_window_and_builds_submenu() {
        let ui_font = UiFontMetrics::fallback(7.5, 15.5);
        let sel = ContextMenuState::selection(990.0, 690.0, "hello".to_string(), false);
        let sel_layout =
            compute_context_menu_layout(&sel, &[], 1000.0, 700.0, None, Language::En, &ui_font, 28.0);
        assert_eq!(sel_layout.items.len(), 3);
        assert_eq!(sel_layout.items[0].action, ContextMenuAction::Copy);
        assert!(sel_layout.items[0].enabled);
        assert_eq!(sel_layout.items[1].action, ContextMenuAction::Paste);
        assert!(!sel_layout.items[1].enabled);
        assert_eq!(
            sel_layout.hit_test(
                sel_layout.items[1].rect.x + 8.0,
                sel_layout.items[1].rect.y + 8.0,
            ),
            HitTarget::ModalSurface
        );
        assert_eq!(sel_layout.items[2].action, ContextMenuAction::Search);
        assert!(sel_layout.items[2].enabled);
        assert!(sel_layout.rect.right() <= 1000.0);
        assert!(sel_layout.rect.bottom() <= 700.0);
        assert!(sel_layout.submenu_rect.is_none());

        let paste_only_empty = ContextMenuState::selection(120.0, 120.0, String::new(), false);
        let paste_empty_layout = compute_context_menu_layout(
            &paste_only_empty,
            &[],
            1000.0,
            700.0,
            None,
            Language::En,
            &ui_font,
            28.0,
        );
        assert_eq!(paste_empty_layout.items.len(), 1);
        assert_eq!(paste_empty_layout.items[0].action, ContextMenuAction::Paste);
        assert!(!paste_empty_layout.items[0].enabled);

        let paste_only_ready = ContextMenuState::selection(120.0, 120.0, String::new(), true);
        let paste_ready_layout = compute_context_menu_layout(
            &paste_only_ready,
            &[],
            1000.0,
            700.0,
            None,
            Language::En,
            &ui_font,
            28.0,
        );
        assert_eq!(paste_ready_layout.items.len(), 1);
        assert_eq!(paste_ready_layout.items[0].action, ContextMenuAction::Paste);
        assert!(paste_ready_layout.items[0].enabled);
        assert_eq!(
            paste_ready_layout.hit_test(
                paste_ready_layout.items[0].rect.x + 8.0,
                paste_ready_layout.items[0].rect.y + 8.0,
            ),
            HitTarget::ContextMenuItem(ContextMenuAction::Paste)
        );

        let wss = sample_workspaces();
        let mut tab_menu = ContextMenuState::tab(100.0, 30.0, "t1".to_string(), "ws1".to_string());
        tab_menu.submenu_open = true;
        let tab_layout = compute_context_menu_layout(
            &tab_menu,
            &wss[..2],
            800.0,
            600.0,
            None,
            Language::En,
            &ui_font,
            28.0,
        );
        assert_eq!(tab_layout.items.len(), 3);
        assert!(tab_layout.submenu_rect.is_some());
        assert_eq!(tab_layout.submenu_items.len(), 2);
        assert!(!tab_layout.submenu_items[0].enabled);
        assert!(tab_layout.submenu_items[1].enabled);
    }

    #[test]
    fn items_and_selection_focus_skip_disabled_wrap_and_resolve_enter() {
        let mut empty_disabled = ContextMenuState::selection(0.0, 0.0, String::new(), false);
        assert_eq!(empty_disabled.items(), vec![(ContextMenuAction::Paste, false)]);
        assert!(!empty_disabled.step_focus(KeyCode::ArrowDown, &[]));
        assert_eq!(empty_disabled.enter_action(&[]), None);

        let mut sel = ContextMenuState::selection(0.0, 0.0, "hi".to_string(), false);
        assert_eq!(
            sel.items(),
            vec![
                (ContextMenuAction::Copy, true),
                (ContextMenuAction::Paste, false),
                (ContextMenuAction::Search, true),
            ]
        );
        assert!(sel.step_focus(KeyCode::ArrowDown, &[]));
        assert_eq!(sel.hovered_idx, Some(0));
        assert!(sel.step_focus(KeyCode::ArrowDown, &[]));
        assert_eq!(sel.hovered_idx, Some(2));
        assert_eq!(sel.enter_action(&[]), Some(ContextMenuAction::Search));
        assert!(sel.step_focus(KeyCode::ArrowDown, &[]));
        assert_eq!(sel.hovered_idx, Some(0));
        assert!(sel.step_focus(KeyCode::ArrowUp, &[]));
        assert_eq!(sel.hovered_idx, Some(2));
    }

    #[test]
    fn tab_focus_manages_submenu_skips_source_workspace_and_resolves_enter() {
        let wss = sample_workspaces();
        let mut tab = ContextMenuState::tab(0.0, 0.0, "t1".to_string(), "ws1".to_string());
        assert_eq!(
            tab.items(),
            vec![
                (ContextMenuAction::TabNew, true),
                (ContextMenuAction::TabRename, true),
                (ContextMenuAction::TabMoveToSubmenu, true),
            ]
        );
        // None -> Enter defaults to TabNew; ArrowLeft with submenu closed returns false.
        assert_eq!(tab.enter_action(&wss), Some(ContextMenuAction::TabNew));
        assert!(!tab.step_focus(KeyCode::ArrowLeft, &wss));

        // ArrowRight opens submenu on first eligible workspace (ws2, skipping source ws1).
        assert!(tab.step_focus(KeyCode::ArrowRight, &wss));
        assert!(tab.submenu_open);
        assert_eq!(tab.hovered_idx, Some(2));
        assert_eq!(tab.submenu_hovered_idx, Some(1));
        assert_eq!(
            tab.enter_action(&wss),
            Some(ContextMenuAction::TabMoveToWorkspace("ws2".to_string()))
        );
        assert!(tab.step_focus(KeyCode::ArrowDown, &wss));
        assert_eq!(tab.submenu_hovered_idx, Some(2));
        assert!(tab.step_focus(KeyCode::ArrowDown, &wss));
        assert_eq!(tab.submenu_hovered_idx, Some(1));

        // ArrowLeft closes submenu back to row 2; ArrowDown leaves row 2 -> closes submenu.
        assert!(tab.step_focus(KeyCode::ArrowLeft, &wss));
        assert!(!tab.submenu_open);
        assert_eq!(tab.hovered_idx, Some(2));
        assert_eq!(tab.enter_action(&wss), Some(ContextMenuAction::TabMoveToSubmenu));
        assert!(tab.step_focus(KeyCode::ArrowDown, &wss));
        assert_eq!(tab.hovered_idx, Some(0));
        assert_eq!(tab.enter_action(&wss), Some(ContextMenuAction::TabNew));
        assert!(tab.step_focus(KeyCode::ArrowDown, &wss));
        assert_eq!(tab.hovered_idx, Some(1));
        assert_eq!(tab.enter_action(&wss), Some(ContextMenuAction::TabRename));
    }
}
