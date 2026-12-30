//! Private mutual-exclusion state machine owning all transient window overlays.

use std::time::Instant;

use dorat_core::keybindings::KeyCode;
use dorat_core::workspace::{Workspace, WorkspaceId};

use super::NewTabPressState;
use crate::chrome::{HitTarget, PopoverKind};
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuKind, ContextMenuState, InlineTabRename,
};
use crate::text_field::TextFieldState;

/// Private mutual-exclusion coordinator owning all transient window overlays.
#[derive(Debug, Default)]
pub(crate) struct OverlayState {
    active_modal: ActiveModal,
    active_popover: PopoverKind,
    context_menu: Option<ContextMenuState>,
    inline_tab_rename: Option<InlineTabRename>,
    pending_delete_workspace: Option<WorkspaceId>,
    icon_picker_workspace: Option<WorkspaceId>,
    pending_stop_server_confirm: bool,
    new_tab_press: Option<NewTabPressState>,
    ssh_popover_selected_index: usize,
    ssh_popover_scroll_offset: usize,
}

impl OverlayState {
    pub(crate) fn with_modal(active_modal: ActiveModal) -> Self {
        Self {
            active_modal,
            ..Self::default()
        }
    }

    pub(crate) fn modal(&self) -> &ActiveModal {
        &self.active_modal
    }

    /// Scoped mutation seam for an already-open modal. Returns `None` when closed so
    /// `ActiveModal::None -> Open` transitions must flow through [`Self::replace_modal`].
    pub(crate) fn open_modal_mut(&mut self) -> Option<&mut ActiveModal> {
        self.active_modal.is_open().then_some(&mut self.active_modal)
    }

    pub(crate) fn replace_modal(&mut self, next: ActiveModal) -> ActiveModal {
        if next.is_open() {
            self.active_popover = PopoverKind::None;
            self.context_menu = None;
            self.inline_tab_rename = None;
            self.clear_workspace_companions();
            self.new_tab_press = None;
        }
        std::mem::replace(&mut self.active_modal, next)
    }

    pub(crate) fn popover(&self) -> PopoverKind {
        self.active_popover
    }

    pub(crate) fn set_popover(&mut self, kind: PopoverKind) {
        self.active_popover = kind;
        if kind != PopoverKind::None {
            self.context_menu = None;
            self.inline_tab_rename = None;
        }
        if kind != PopoverKind::Workspace {
            self.clear_workspace_companions();
        }
    }

    pub(crate) fn toggle_workspace_popover(&mut self) -> PopoverKind {
        self.context_menu = None;
        let next = if self.active_popover == PopoverKind::Workspace {
            PopoverKind::None
        } else {
            PopoverKind::Workspace
        };
        self.set_popover(next);
        self.clear_workspace_companions();
        next
    }

    /// Opens `PopoverKind::SshHosts` while preserving `new_tab_press` so long-press release
    /// over an SSH item fires normally.
    pub(crate) fn open_ssh_popover(&mut self) {
        self.context_menu = None;
        self.inline_tab_rename = None;
        self.clear_workspace_companions();
        self.active_popover = PopoverKind::SshHosts;
        self.ssh_popover_selected_index = 0;
        self.ssh_popover_scroll_offset = 0;
    }

    pub(crate) fn close_ssh_popover(&mut self) {
        self.active_popover = PopoverKind::None;
        self.new_tab_press = None;
    }

    pub(crate) fn ssh_popover_selected_index(&self) -> usize {
        self.ssh_popover_selected_index
    }

    pub(crate) fn ssh_popover_scroll_offset(&self) -> usize {
        self.ssh_popover_scroll_offset
    }

    pub(crate) fn clamp_ssh_popover(&mut self, host_count: usize, max_visible: usize) {
        if self.ssh_popover_selected_index > host_count {
            self.ssh_popover_selected_index = host_count;
        }
        let max_off = host_count.saturating_sub(max_visible);
        if self.ssh_popover_scroll_offset > max_off {
            self.ssh_popover_scroll_offset = max_off;
        }
    }

    pub(crate) fn move_ssh_popover_selection(
        &mut self,
        delta: isize,
        host_count: usize,
        max_visible: usize,
    ) {
        let total = host_count + 1;
        let cur = self.ssh_popover_selected_index.min(host_count) as isize;
        let next = (cur + delta).rem_euclid(total as isize) as usize;
        self.ssh_popover_selected_index = next;
        if next < host_count {
            if next < self.ssh_popover_scroll_offset {
                self.ssh_popover_scroll_offset = next;
            } else if next >= self.ssh_popover_scroll_offset.saturating_add(max_visible) {
                self.ssh_popover_scroll_offset = next + 1 - max_visible;
            }
        }
        self.clamp_ssh_popover(host_count, max_visible);
    }

    pub(crate) fn scroll_ssh_popover(
        &mut self,
        step: isize,
        host_count: usize,
        max_visible: usize,
    ) -> bool {
        if host_count == 0 || step == 0 {
            return false;
        }
        let max_off = host_count.saturating_sub(max_visible);
        let next = if step > 0 {
            self.ssh_popover_scroll_offset
                .saturating_add(step as usize)
                .min(max_off)
        } else {
            self.ssh_popover_scroll_offset
                .saturating_sub(step.unsigned_abs())
        };
        if next != self.ssh_popover_scroll_offset {
            self.ssh_popover_scroll_offset = next;
            true
        } else {
            false
        }
    }

    pub(crate) fn context_menu(&self) -> Option<&ContextMenuState> {
        self.context_menu.as_ref()
    }

    pub(crate) fn open_context_menu(&mut self, menu: ContextMenuState) {
        self.active_popover = PopoverKind::None;
        self.inline_tab_rename = None;
        self.clear_workspace_companions();
        self.new_tab_press = None;
        self.context_menu = Some(menu);
    }

    pub(crate) fn take_context_menu(&mut self) -> Option<ContextMenuState> {
        self.context_menu.take()
    }

    pub(crate) fn hover_context_menu(&mut self, target: Option<&HitTarget>) -> bool {
        let Some(menu) = self.context_menu.as_mut() else {
            return false;
        };
        if !matches!(menu.kind, ContextMenuKind::Tab { .. }) {
            return false;
        }
        match target {
            Some(HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToSubmenu)) => {
                if !menu.submenu_open
                    || menu.hovered_idx.is_some()
                    || menu.submenu_hovered_idx.is_some()
                {
                    menu.submenu_open = true;
                    menu.hovered_idx = None;
                    menu.submenu_hovered_idx = None;
                    true
                } else {
                    false
                }
            }
            Some(HitTarget::ContextMenuItem(
                ContextMenuAction::TabNew | ContextMenuAction::TabRename,
            )) => {
                if menu.submenu_open
                    || menu.hovered_idx.is_some()
                    || menu.submenu_hovered_idx.is_some()
                {
                    menu.submenu_open = false;
                    menu.hovered_idx = None;
                    menu.submenu_hovered_idx = None;
                    menu.submenu_scroll_y = 0.0;
                    true
                } else {
                    false
                }
            }
            Some(HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToWorkspace(_)))
                if menu.hovered_idx.is_some() || menu.submenu_hovered_idx.is_some() =>
            {
                menu.hovered_idx = None;
                menu.submenu_hovered_idx = None;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn step_context_menu_focus(
        &mut self,
        key: KeyCode,
        workspaces: &[Workspace],
    ) -> bool {
        let Some(menu) = self.context_menu.as_mut() else {
            return false;
        };
        menu.step_focus(key, workspaces)
    }

    pub(crate) fn open_context_menu_submenu(&mut self, first_ws: Option<usize>) -> bool {
        let Some(menu) = self.context_menu.as_mut() else {
            return false;
        };
        let changed =
            !menu.submenu_open || (first_ws.is_some() && menu.submenu_hovered_idx != first_ws);
        menu.submenu_open = true;
        if first_ws.is_some() {
            menu.submenu_hovered_idx = first_ws;
        }
        changed
    }

    pub(crate) fn scroll_context_menu_submenu(&mut self, delta_y_pt: f32, max_scroll: f32) -> bool {
        if !delta_y_pt.is_finite()
            || delta_y_pt == 0.0
            || !max_scroll.is_finite()
            || max_scroll < 0.0
        {
            return false;
        }
        let Some(menu) = self.context_menu.as_mut() else {
            return false;
        };
        let next = (menu.submenu_scroll_y + delta_y_pt).clamp(0.0, max_scroll);
        if (next - menu.submenu_scroll_y).abs() > 0.01 {
            menu.submenu_scroll_y = next;
            true
        } else {
            false
        }
    }

    pub(crate) fn enter_context_menu_action(
        &self,
        workspaces: &[Workspace],
    ) -> Option<ContextMenuAction> {
        self.context_menu
            .as_ref()
            .and_then(|menu| menu.enter_action(workspaces))
    }

    pub(crate) fn inline_tab_rename(&self) -> Option<&InlineTabRename> {
        self.inline_tab_rename.as_ref()
    }

    pub(crate) fn edit_inline_rename_field<R>(
        &mut self,
        f: impl FnOnce(&mut TextFieldState) -> R,
    ) -> Option<R> {
        self.inline_tab_rename.as_mut().map(|inline| f(&mut inline.field))
    }

    pub(crate) fn open_inline_rename(&mut self, rename: InlineTabRename) {
        self.active_popover = PopoverKind::None;
        self.context_menu = None;
        self.clear_workspace_companions();
        self.inline_tab_rename = Some(rename);
    }

    pub(crate) fn take_inline_rename(&mut self) -> Option<InlineTabRename> {
        self.inline_tab_rename.take()
    }

    pub(crate) fn pending_delete_workspace(&self) -> Option<&str> {
        self.pending_delete_workspace.as_deref()
    }

    pub(crate) fn set_pending_delete_workspace(&mut self, ws: Option<WorkspaceId>) {
        self.pending_delete_workspace = ws;
    }

    pub(crate) fn icon_picker_workspace(&self) -> Option<&str> {
        self.icon_picker_workspace.as_deref()
    }

    pub(crate) fn set_icon_picker_workspace(&mut self, ws: Option<WorkspaceId>) {
        self.icon_picker_workspace = ws;
    }

    pub(crate) fn pending_stop_server_confirm(&self) -> bool {
        self.pending_stop_server_confirm
    }

    pub(crate) fn set_pending_stop_server_confirm(&mut self, pending: bool) {
        self.pending_stop_server_confirm = pending;
    }

    pub(crate) fn new_tab_press(&self) -> Option<&NewTabPressState> {
        self.new_tab_press.as_ref()
    }

    pub(crate) fn has_new_tab_press(&self) -> bool {
        self.new_tab_press.is_some()
    }

    pub(crate) fn begin_new_tab_press(&mut self, deadline: Instant) -> (bool, bool) {
        if self.active_popover == PopoverKind::SshHosts {
            self.close_ssh_popover();
            return (false, true);
        }
        let had_overlay = self.dismiss_transient_overlays();
        self.new_tab_press = Some(NewTabPressState {
            deadline,
            triggered_long_press: false,
        });
        (true, had_overlay)
    }

    pub(crate) fn cancel_pre_threshold_new_tab_press_if_left(
        &mut self,
        hit: Option<&HitTarget>,
    ) -> Option<bool> {
        let press = self.new_tab_press.as_ref()?;
        if press.triggered_long_press {
            return None;
        }
        if !matches!(hit, Some(HitTarget::NewTabButton)) {
            self.new_tab_press = None;
            Some(true)
        } else {
            Some(false)
        }
    }

    pub(crate) fn poll_new_tab_long_press(&mut self, now: Instant) -> bool {
        let Some(press) = &mut self.new_tab_press else {
            return false;
        };
        if press.triggered_long_press || now < press.deadline {
            return false;
        }
        press.triggered_long_press = true;
        self.open_ssh_popover();
        true
    }

    pub(crate) fn take_new_tab_press(&mut self) -> Option<NewTabPressState> {
        self.new_tab_press.take()
    }

    pub(crate) fn cancel_new_tab_press(&mut self) -> bool {
        self.new_tab_press.take().is_some()
    }

    /// Clears all non-modal transient overlays while preserving `active_modal` and `new_tab_press`.
    pub(crate) fn dismiss_transient_overlays(&mut self) -> bool {
        let had = self.active_popover != PopoverKind::None
            || self.context_menu.is_some()
            || self.inline_tab_rename.is_some()
            || self.pending_delete_workspace.is_some()
            || self.icon_picker_workspace.is_some()
            || self.pending_stop_server_confirm;
        self.active_popover = PopoverKind::None;
        self.context_menu = None;
        self.inline_tab_rename = None;
        self.clear_workspace_companions();
        had
    }

    pub(crate) fn reset_for_disconnect(&mut self) {
        let _ = self.dismiss_transient_overlays();
        self.new_tab_press = None;
        self.ssh_popover_selected_index = 0;
        self.ssh_popover_scroll_offset = 0;
    }

    pub(crate) fn prune_missing_entities(
        &mut self,
        has_workspace: impl Fn(&str) -> bool,
        has_tab: impl Fn(&str) -> bool,
    ) {
        if let Some(picker_ws) = self.icon_picker_workspace.as_deref()
            && !has_workspace(picker_ws)
        {
            self.icon_picker_workspace = None;
        }
        if let Some(del_ws) = self.pending_delete_workspace.as_deref()
            && !has_workspace(del_ws)
        {
            self.pending_delete_workspace = None;
        }
        if let Some(inline) = self.inline_tab_rename.as_ref()
            && !has_tab(&inline.tab_id)
        {
            self.inline_tab_rename = None;
        }
    }

    fn clear_workspace_companions(&mut self) {
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.pending_stop_server_confirm = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample_ws(id: &str) -> Workspace {
        Workspace {
            id: id.to_string(),
            name: Some(id.to_string()),
            color: "#3b82f6".to_string(),
            icon: "terminal".to_string(),
            tab_ids: Vec::new(),
            last_active_tab_id: None,
        }
    }

    fn notice_modal(title: &str) -> ActiveModal {
        ActiveModal::Notice {
            title: title.to_string(),
            message: "msg".to_string(),
        }
    }

    fn tab_menu(tab_id: &str, ws_id: &str) -> ContextMenuState {
        ContextMenuState::tab(10.0, 20.0, tab_id.to_string(), ws_id.to_string())
    }

    fn inline_rename(tab_id: &str, text: &str) -> InlineTabRename {
        InlineTabRename {
            tab_id: tab_id.to_string(),
            field: TextFieldState::new(text.to_string()),
        }
    }

    #[test]
    fn open_modal_clears_all_transient_overlays_and_new_tab_press() {
        let mut s = OverlayState::default();
        s.set_popover(PopoverKind::Workspace);
        s.set_pending_delete_workspace(Some("ws-1".into()));
        s.set_icon_picker_workspace(Some("ws-1".into()));
        s.set_pending_stop_server_confirm(true);
        s.open_context_menu(tab_menu("t1", "ws-1"));
        s.open_inline_rename(inline_rename("t1", "hello"));
        let (entered, _) = s.begin_new_tab_press(Instant::now() + Duration::from_millis(350));
        assert!(entered);

        let prev = s.replace_modal(notice_modal("Open"));
        assert!(!prev.is_open());
        assert!(s.modal().is_open());
        assert_eq!(s.popover(), PopoverKind::None);
        assert!(s.context_menu().is_none());
        assert!(s.inline_tab_rename().is_none());
        assert_eq!(s.pending_delete_workspace(), None);
        assert_eq!(s.icon_picker_workspace(), None);
        assert!(!s.pending_stop_server_confirm());
        assert!(!s.has_new_tab_press());
    }

    #[test]
    fn popover_transitions_and_toggle_workspace_enforce_mutual_exclusion() {
        let mut s = OverlayState::default();
        s.open_inline_rename(inline_rename("t1", "abc"));
        s.open_context_menu(tab_menu("t1", "ws-1"));

        let next = s.toggle_workspace_popover();
        assert_eq!(next, PopoverKind::Workspace);
        assert_eq!(s.popover(), PopoverKind::Workspace);
        assert!(s.context_menu().is_none());
        assert!(s.inline_tab_rename().is_none());

        s.set_pending_delete_workspace(Some("ws-1".into()));
        s.set_icon_picker_workspace(Some("ws-1".into()));
        s.set_pending_stop_server_confirm(true);

        s.set_popover(PopoverKind::SshHosts);
        assert_eq!(s.pending_delete_workspace(), None);
        assert_eq!(s.icon_picker_workspace(), None);
        assert!(!s.pending_stop_server_confirm());

        s.set_popover(PopoverKind::Workspace);
        s.set_pending_delete_workspace(Some("ws-2".into()));
        s.set_icon_picker_workspace(Some("ws-2".into()));
        s.set_pending_stop_server_confirm(true);
        let closed = s.toggle_workspace_popover();
        assert_eq!(closed, PopoverKind::None);
        assert_eq!(s.pending_delete_workspace(), None);
        assert_eq!(s.icon_picker_workspace(), None);
        assert!(!s.pending_stop_server_confirm());
    }

    #[test]
    fn dismiss_transient_overlays_reports_dirty_and_preserves_modal_and_new_tab_press() {
        let mut s = OverlayState::default();
        assert!(!s.dismiss_transient_overlays());

        let _ = s.replace_modal(notice_modal("Stay"));
        let _ = s.begin_new_tab_press(Instant::now() + Duration::from_millis(350));
        assert!(!s.dismiss_transient_overlays());
        assert!(s.modal().is_open());
        assert!(s.has_new_tab_press());

        s.set_pending_stop_server_confirm(true);
        assert!(s.dismiss_transient_overlays());
        assert!(!s.pending_stop_server_confirm());
        assert!(s.modal().is_open());
        assert!(s.has_new_tab_press());
        assert!(!s.dismiss_transient_overlays());
    }

    #[test]
    fn context_menu_hover_focus_submenu_open_and_scroll_clamp() {
        let mut s = OverlayState::default();
        let workspaces = vec![sample_ws("ws-1"), sample_ws("ws-2"), sample_ws("ws-3")];
        s.open_context_menu(tab_menu("t1", "ws-1"));

        assert!(s.hover_context_menu(Some(&HitTarget::ContextMenuItem(
            ContextMenuAction::TabMoveToSubmenu
        ))));
        assert!(s.context_menu().unwrap().submenu_open);
        assert!(!s.hover_context_menu(Some(&HitTarget::ContextMenuItem(
            ContextMenuAction::TabMoveToSubmenu
        ))));

        assert!(s.scroll_context_menu_submenu(12.5, 40.0));
        assert!((s.context_menu().unwrap().submenu_scroll_y - 12.5).abs() < 1e-4);
        assert!(!s.scroll_context_menu_submenu(f32::NAN, 40.0));
        assert!(!s.scroll_context_menu_submenu(0.0, 40.0));
        assert!(!s.scroll_context_menu_submenu(0.005, 40.0));
        assert!(s.scroll_context_menu_submenu(100.0, 40.0));
        assert!((s.context_menu().unwrap().submenu_scroll_y - 40.0).abs() < 1e-4);

        assert!(s.hover_context_menu(Some(&HitTarget::ContextMenuItem(
            ContextMenuAction::TabRename
        ))));
        let m = s.context_menu().unwrap();
        assert!(!m.submenu_open);
        assert_eq!(m.submenu_scroll_y, 0.0);

        assert!(s.step_context_menu_focus(KeyCode::ArrowDown, &workspaces));
        assert!(s.open_context_menu_submenu(Some(1)));
        assert!(s.context_menu().unwrap().submenu_open);
        assert_eq!(s.context_menu().unwrap().submenu_hovered_idx, Some(1));

        assert!(s.hover_context_menu(Some(&HitTarget::ContextMenuItem(
            ContextMenuAction::TabMoveToWorkspace("ws-2".into())
        ))));
        assert_eq!(s.context_menu().unwrap().hovered_idx, None);
        assert_eq!(s.context_menu().unwrap().submenu_hovered_idx, None);

        assert!(s.step_context_menu_focus(KeyCode::ArrowDown, &workspaces));
        assert!(s.enter_context_menu_action(&workspaces).is_some());
    }

    #[test]
    fn ssh_popover_preserves_new_tab_press_wraps_scrolls_and_clamps() {
        let mut s = OverlayState::default();
        let t0 = Instant::now();
        let _ = s.begin_new_tab_press(t0 + Duration::from_millis(350));
        s.open_ssh_popover();
        assert_eq!(s.popover(), PopoverKind::SshHosts);
        assert!(s.has_new_tab_press());
        assert_eq!(s.ssh_popover_selected_index(), 0);
        assert_eq!(s.ssh_popover_scroll_offset(), 0);

        // Wrap upward from 0 across 5 hosts + 1 manage item = 6 total -> index 5.
        s.move_ssh_popover_selection(-1, 5, 3);
        assert_eq!(s.ssh_popover_selected_index(), 5);
        // Wrap forward -> 0 and scroll returns to 0.
        s.move_ssh_popover_selection(1, 5, 3);
        assert_eq!(s.ssh_popover_selected_index(), 0);
        assert_eq!(s.ssh_popover_scroll_offset(), 0);

        // Step down into overflow region so scroll follows selection.
        for _ in 0..4 {
            s.move_ssh_popover_selection(1, 5, 3);
        }
        assert_eq!(s.ssh_popover_selected_index(), 4);
        assert_eq!(s.ssh_popover_scroll_offset(), 2);

        assert!(!s.scroll_ssh_popover(1, 5, 3));
        assert!(s.scroll_ssh_popover(-1, 5, 3));
        assert_eq!(s.ssh_popover_scroll_offset(), 1);

        s.clamp_ssh_popover(1, 3);
        assert_eq!(s.ssh_popover_selected_index(), 1);
        assert_eq!(s.ssh_popover_scroll_offset(), 0);

        s.close_ssh_popover();
        assert_eq!(s.popover(), PopoverKind::None);
        assert!(!s.has_new_tab_press());
    }

    #[test]
    fn new_tab_press_lifecycle_toggle_cancel_and_single_fire() {
        let mut s = OverlayState::default();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(350);

        assert_eq!(s.begin_new_tab_press(deadline), (true, false));
        assert_eq!(
            s.cancel_pre_threshold_new_tab_press_if_left(Some(&HitTarget::NewTabButton)),
            Some(false)
        );
        assert_eq!(
            s.cancel_pre_threshold_new_tab_press_if_left(Some(&HitTarget::WindowDrag)),
            Some(true)
        );
        assert!(!s.has_new_tab_press());
        assert!(!s.cancel_new_tab_press());

        assert_eq!(s.begin_new_tab_press(deadline), (true, false));
        assert!(!s.poll_new_tab_long_press(t0 + Duration::from_millis(349)));
        assert!(s.poll_new_tab_long_press(deadline));
        assert_eq!(s.popover(), PopoverKind::SshHosts);
        assert!(s.new_tab_press().unwrap().triggered_long_press);
        assert!(!s.poll_new_tab_long_press(deadline + Duration::from_millis(50)));

        // Beginning again while SSH popover is open closes it and clears press.
        assert_eq!(
            s.begin_new_tab_press(deadline + Duration::from_secs(1)),
            (false, true)
        );
        assert_eq!(s.popover(), PopoverKind::None);
        assert!(!s.has_new_tab_press());
    }

    #[test]
    fn prune_missing_entities_prunes_only_deleted_ids() {
        let mut s = OverlayState::default();
        s.set_icon_picker_workspace(Some("ws-dead".into()));
        s.set_pending_delete_workspace(Some("ws-live".into()));

        s.prune_missing_entities(|id| id == "ws-live", |id| id == "t-live");
        assert_eq!(s.icon_picker_workspace(), None);
        assert_eq!(s.pending_delete_workspace(), Some("ws-live"));

        s.open_inline_rename(inline_rename("t-dead", "tmp"));
        s.prune_missing_entities(|id| id == "ws-live", |id| id == "t-live");
        assert!(s.inline_tab_rename().is_none());

        s.open_inline_rename(inline_rename("t-live", "keep"));
        s.prune_missing_entities(|id| id == "ws-live", |id| id == "t-live");
        assert!(s.inline_tab_rename().is_some());
    }

    #[test]
    fn scoped_mutators_return_none_when_inactive() {
        let mut s = OverlayState::default();
        assert!(s.open_modal_mut().is_none());
        assert!(s.edit_inline_rename_field(|f| f.text.clone()).is_none());

        let _ = s.replace_modal(notice_modal("Active"));
        assert!(s.open_modal_mut().is_some());

        s.open_inline_rename(inline_rename("t1", "old"));
        let updated = s.edit_inline_rename_field(|f| {
            f.text = "new".to_string();
            f.text.clone()
        });
        assert_eq!(updated.as_deref(), Some("new"));
        assert_eq!(s.inline_tab_rename().unwrap().field.text, "new");
    }
}
