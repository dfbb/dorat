use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::config::UrlClickMode;
use dorat_core::grid::{ViewportTransform, compute_viewport_transform, inverse_map_point};
use dorat_core::keybindings::KeyMods;
use dorat_core::protocol::{ClientControl, WireFrame};
use dorat_core::workspace::TabId;
use dorat_vt::{Mods, MouseAction, MouseButton, MouseInput, SelectionGranularity};

use super::{
    ActiveTabDrag, PendingLinkClick, PointerGestureState, ViewEffects, WindowSessionView,
};
use crate::chrome::{HitTarget, ViewportGeometry};
use crate::content_processor::{
    ContentAction, ContentMatch, LocalFileContext, is_safe_external_url, match_at_with_context,
};
use crate::modals::ContextMenuState;
use crate::runtime::ClientAction;
use crate::view_input::{
    PointerButtonEvent, PointerCapture, PointerDirective, PointerScrollEvent, PointerWindowOp,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct TerminalPointerSpace {
    scale: f32,
    origin_pt: (f32, f32),
    view_px: (f32, f32),
    cell_px: (f32, f32),
}

/// Maximum interval between consecutive left-button presses to count as a double- or
/// triple-click (matches Ghostty's default `click-repeat-interval = 500ms` and WispTerm's
/// `MULTI_CLICK_INTERVAL_MS = 500`).
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Pure monotonic time + distance multi-click tracker (cycles `1 -> 2 -> 3 -> 1`).
/// Modeled on Ghostty's `SelectionGesture` and WispTerm's `ClickTracker` so macOS,
/// Windows, and unit tests share identical double-/triple-click detection.
#[derive(Debug, Default)]
pub(super) struct LeftClickTracker {
    count: u8,
    last_time: Option<Instant>,
    last_x: f32,
    last_y: f32,
    last_tab_id: TabId,
    last_viewport_gen: u64,
    last_is_alt_screen: bool,
    last_shift: bool,
}

impl LeftClickTracker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn register(
        &mut self,
        x: f32,
        y: f32,
        now: Instant,
        max_distance: f32,
        tab_id: &str,
        viewport_gen: u64,
        is_alt_screen: bool,
        shift: bool,
    ) -> u8 {
        let within_interval = self.count > 0
            && self
                .last_time
                .and_then(|prev| now.checked_duration_since(prev))
                .is_some_and(|d| d <= MULTI_CLICK_INTERVAL);
        let within_distance =
            self.count > 0 && (x - self.last_x).hypot(y - self.last_y) <= max_distance;
        let same_context = self.last_tab_id == tab_id
            && self.last_viewport_gen == viewport_gen
            && self.last_is_alt_screen == is_alt_screen
            && self.last_shift == shift;

        let next = if within_interval && within_distance && same_context {
            (self.count % 3) + 1
        } else {
            1
        };

        self.count = next;
        self.last_time = Some(now);
        self.last_x = x;
        self.last_y = y;
        if self.last_tab_id != tab_id {
            self.last_tab_id = tab_id.to_string();
        }
        self.last_viewport_gen = viewport_gen;
        self.last_is_alt_screen = is_alt_screen;
        self.last_shift = shift;
        next
    }

    pub(super) fn reset(&mut self) {
        self.count = 0;
        self.last_time = None;
    }
}

pub(super) fn content_match_viewport_span(m: &ContentMatch) -> Option<((u16, u16), (u16, u16))> {
    let first = m.segments.first()?;
    let last = m.segments.last()?;
    if first.col_end <= first.col_start || last.col_end <= last.col_start {
        return None;
    }
    Some(((first.col_start, first.row), (last.col_end - 1, last.row)))
}


pub(super) fn clamped_cell_from_point(x: f32, y: f32, tf: &ViewportTransform) -> Option<(u16, u16)> {
    if !x.is_finite()
        || !y.is_finite()
        || tf.cols == 0
        || tf.rows == 0
        || !tf.scale.is_finite()
        || tf.scale <= 0.0
        || !tf.cell_w.is_finite()
        || !tf.cell_h.is_finite()
        || tf.cell_w <= 0.0
        || tf.cell_h <= 0.0
        || !tf.scaled_w.is_finite()
        || !tf.scaled_h.is_finite()
        || tf.scaled_w <= 0.0
        || tf.scaled_h <= 0.0
    {
        return None;
    }
    let lx = (x as f64 - tf.offset_x as f64).clamp(0.0, (tf.scaled_w as f64 - 0.01).max(0.0));
    let ly = (y as f64 - tf.offset_y as f64).clamp(0.0, (tf.scaled_h as f64 - 0.01).max(0.0));
    let scaled_cell_w = tf.cell_w as f64 * tf.scale as f64;
    let scaled_cell_h = tf.cell_h as f64 * tf.scale as f64;
    let col = ((lx / scaled_cell_w).floor() as u64).min((tf.cols - 1) as u64) as u16;
    let row = ((ly / scaled_cell_h).floor() as u64).min((tf.rows - 1) as u64) as u16;
    Some((col, row))
}


pub(super) fn url_click_allowed(mode: UrlClickMode, is_explicit_underline: bool, mod_held: bool) -> bool {
    match mode {
        UrlClickMode::Direct => true,
        UrlClickMode::Smart => is_explicit_underline || mod_held,
        UrlClickMode::Modifier => mod_held,
    }
}


impl WindowSessionView {
    /// Inverse-maps viewport-local mouse coordinates through `ViewportTransform` before
    /// handling on-demand URL hover/clicks, terminal mouse reporting, or local drag selection.
    /// Does not open the self-drawn context menu (use [`Self::pointer_down`] /
    /// [`Self::pointer_down_at`] for terminal right-click menus).
    pub fn encode_mouse(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Option<WireFrame> {
        self.encode_mouse_with_effects(input, view_px, cell_px)
            .outbound
            .into_iter()
            .next()
    }

    /// Full mouse state machine returning both outbound PTY frames and UI side effects
    /// (`SetCursorHand`, `OpenExternalUrl`, `Redraw`). Does not open the self-drawn context menu
    /// (use [`Self::pointer_down`] / [`Self::pointer_down_at`]).
    pub fn encode_mouse_with_effects(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> ViewEffects {
        self.encode_mouse_with_effects_at(input, view_px, cell_px, Instant::now())
    }

    pub(super) fn terminal_pointer_space(&mut self) -> Option<TerminalPointerSpace> {
        let (platform, win_w, win_h) = self.chrome_layout_size();
        let vp = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .terminal_viewport;
        if vp.w <= 0.0 || vp.h <= 0.0 {
            return None;
        }
        let (scale, origin_pt, cell_px) = if let Some(grid) = self.last_snapped_grid
            && grid.scale > 0.0
            && grid.cell_w_px > 0.0
            && grid.cell_h_px > 0.0
        {
            (grid.scale, grid.origin_pt(), (grid.cell_w_px, grid.cell_h_px))
        } else {
            let geom = self.viewport_geometry.unwrap_or(ViewportGeometry {
                window_size_pt: (win_w, win_h),
                cell_size_pt: (8.0, 16.0),
                dpi_scale: 1.0,
            });
            let s = if geom.dpi_scale.is_finite() && geom.dpi_scale > 0.0 {
                geom.dpi_scale
            } else {
                1.0
            };
            (
                s,
                (vp.x, vp.y),
                (geom.cell_size_pt.0 * s, geom.cell_size_pt.1 * s),
            )
        };
        Some(TerminalPointerSpace {
            scale,
            origin_pt,
            view_px: (vp.w * scale, vp.h * scale),
            cell_px,
        })
    }

    pub(super) fn try_open_terminal_context_menu(
        &mut self,
        ev: PointerButtonEvent,
        eff: &mut ViewEffects,
    ) -> bool {
        let Some(space) = self.terminal_pointer_space() else {
            return false;
        };
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            self.left_click_tracker.reset();
            return false;
        }
        if self.is_selection_mode_active() {
            self.exit_selection_mode(false);
        }
        if self.is_search_bar_focused() {
            self.unfocus_search_bar();
        }
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let Some((mouse_tracking, has_selection)) = self.replicas.get(&tab_id).map(|r| {
            (
                r.vt.terminal().is_mouse_tracking_enabled(),
                r.vt.terminal().has_selection(),
            )
        }) else {
            return false;
        };
        self.last_mouse_mods = KeyMods::from_ghostty_bits(ev.mods.0);
        let shift_bypass = (ev.mods.0 & Mods::SHIFT) != 0;
        let x_px = (ev.x_pt - space.origin_pt.0) * space.scale;
        let y_px = (ev.y_pt - space.origin_pt.1) * space.scale;
        if ev.button == MouseButton::Right
            && (!mouse_tracking || shift_bypass)
            && x_px >= 0.0
            && y_px >= 0.0
            && x_px < space.view_px.0
            && y_px < space.view_px.1
        {
            let selected_text = if has_selection {
                self.copy_selection().unwrap_or_default()
            } else {
                String::new()
            };
            self.clear_url_hover_into(&mut eff.actions);
            self.left_click_tracker.reset();
            self.overlays.open_context_menu(ContextMenuState::selection(
                ev.x_pt,
                ev.y_pt,
                selected_text,
                ev.clipboard_has_content == Some(true),
            ));
            self.mark_dirty();
            eff.actions.push(ClientAction::Redraw);
            return true;
        }
        false
    }

    pub(super) fn encode_terminal_mouse_internal(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: Mods,
        pt: (f32, f32),
        any_button_pressed: bool,
        now: Instant,
    ) -> (bool, ViewEffects) {
        let Some(space) = self.terminal_pointer_space() else {
            return (false, ViewEffects::default());
        };
        let input = MouseInput {
            action,
            button,
            mods,
            x_px: (pt.0 - space.origin_pt.0) * space.scale,
            y_px: (pt.1 - space.origin_pt.1) * space.scale,
            screen_w_px: space.view_px.0.round().max(1.0) as u32,
            screen_h_px: space.view_px.1.round().max(1.0) as u32,
            cell_w_px: space.cell_px.0.round().max(1.0) as u32,
            cell_h_px: space.cell_px.1.round().max(1.0) as u32,
            any_button_pressed,
        };
        let eff = self.encode_mouse_with_effects_inner(input, space.view_px, space.cell_px, now);
        let consumed = eff
            .outbound
            .iter()
            .any(|f| matches!(f, WireFrame::PtyInput { .. }));
        (consumed, eff)
    }

    pub(super) fn mouse_button_bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 4,
            _ => 0,
        }
    }

    pub fn pointer_down(&mut self, ev: PointerButtonEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_down_at(ev, Instant::now())
    }

    pub fn pointer_down_at(
        &mut self,
        ev: PointerButtonEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.buttons_down |= Self::mouse_button_bit(ev.button);
        self.pointer.last_mouse_pt = Some((ev.x_pt, ev.y_pt));
        self.pointer.drag_tab = None;

        let (platform, win_w, win_h) = self.chrome_layout_size();
        let (hit, tab_at, has_terminal_vp, has_popover_or_rename) = {
            let chrome = self.ensure_chrome_layout(platform, win_w, win_h);
            (
                chrome.hit_test(ev.x_pt, ev.y_pt),
                chrome.tab_at(ev.x_pt, ev.y_pt).map(|t| t.tab_id.clone()),
                chrome.terminal_viewport.contains(ev.x_pt, ev.y_pt),
                chrome.popover.is_some() || chrome.inline_tab_rename.is_some(),
            )
        };

        let macos_ctrl_left = self.is_macos
            && ev.button == MouseButton::Left
            && (ev.mods.0 & (Mods::CTRL | Mods::ALT | Mods::SUPER | Mods::SHIFT)) == Mods::CTRL;
        if ev.button == MouseButton::Right || macos_ctrl_left {
            let tab_id = match &hit {
                HitTarget::Tab(t) => Some(t.clone()),
                _ => tab_at,
            };
            if let Some(tid) = tab_id {
                let _ = self.open_tab_context_menu(&tid, ev.x_pt, ev.y_pt);
                return (dir, eff);
            }
        }

        if ev.button == MouseButton::Left {
            match hit {
                HitTarget::TrafficLights => {}
                HitTarget::WindowDrag => {
                    self.pointer.buttons_down &= !Self::mouse_button_bit(ev.button);
                    eff.merge(self.handle_hit_target_at(HitTarget::WindowDrag, now));
                    if self.is_macos {
                        dir.window_op = Some(if ev.click_count == 2 {
                            PointerWindowOp::ZoomWindow
                        } else {
                            PointerWindowOp::BeginWindowDrag
                        });
                    }
                }
                HitTarget::Tab(tab_id) => {
                    if ev.click_count == 2 {
                        let _ = self.begin_inline_tab_rename(&tab_id);
                    } else {
                        if let Some(ws_id) = self.viewed_workspace_id.clone() {
                            self.pointer.drag_tab = Some(ActiveTabDrag {
                                workspace_id: ws_id,
                                tab_id: tab_id.clone(),
                                last_target_idx: None,
                            });
                            dir.capture = PointerCapture::Capture;
                        }
                        eff.merge(self.handle_hit_target_at(HitTarget::Tab(tab_id), now));
                    }
                }
                HitTarget::NewTabButton => {
                    if self.begin_new_tab_press_at(now) {
                        self.pointer.new_tab_captured = true;
                        dir.capture = PointerCapture::Capture;
                    }
                    dir.wake_animation = true;
                    eff.actions.push(ClientAction::Redraw);
                }
                HitTarget::Terminal => {
                    if has_popover_or_rename
                        || self.is_search_bar_focused()
                        || self.is_selection_mode_active()
                    {
                        eff.merge(self.handle_hit_target_at(HitTarget::Terminal, now));
                    }
                    self.pointer.terminal_captured = true;
                    dir.capture = PointerCapture::Capture;
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Press,
                        Some(ev.button),
                        ev.mods,
                        (ev.x_pt, ev.y_pt),
                        true,
                        now,
                    );
                    eff.merge(meff);
                }
                other => {
                    eff.merge(self.handle_hit_target_at(other, now));
                }
            }
            return (dir, eff);
        }

        match hit {
            HitTarget::ContextMenuBackdrop => {
                eff.merge(self.handle_hit_target_at(HitTarget::ContextMenuBackdrop, now));
                if ev.button == MouseButton::Right
                    && has_terminal_vp
                    && !self.try_open_terminal_context_menu(ev, &mut eff)
                {
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Press,
                        Some(ev.button),
                        ev.mods,
                        (ev.x_pt, ev.y_pt),
                        true,
                        now,
                    );
                    eff.merge(meff);
                    self.pointer.terminal_captured = true;
                    dir.capture = PointerCapture::Capture;
                }
            }
            HitTarget::Terminal => {
                if has_popover_or_rename
                    || self.is_search_bar_focused()
                    || self.is_selection_mode_active()
                {
                    eff.merge(self.handle_hit_target_at(HitTarget::Terminal, now));
                }
                if !self.try_open_terminal_context_menu(ev, &mut eff) {
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Press,
                        Some(ev.button),
                        ev.mods,
                        (ev.x_pt, ev.y_pt),
                        true,
                        now,
                    );
                    eff.merge(meff);
                    self.pointer.terminal_captured = true;
                    dir.capture = PointerCapture::Capture;
                }
            }
            _ => {}
        }
        (dir, eff)
    }

    pub fn pointer_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        mods: Mods,
    ) -> (PointerDirective, ViewEffects) {
        self.pointer_move_at(x_pt, y_pt, mods, Instant::now())
    }

    pub fn pointer_move_at(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        mods: Mods,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.last_mouse_pt = Some((x_pt, y_pt));
        let (platform, win_w, win_h) = self.chrome_layout_size();

        if let Some(mut drag) = self.pointer.drag_tab.take() {
            let target = self
                .ensure_chrome_layout(platform, win_w, win_h)
                .tabs
                .iter()
                .enumerate()
                .find(|(_, t)| t.rect.contains(x_pt, y_pt))
                .map(|(i, t)| (i, t.tab_id.clone()));
            if let Some((new_idx, target_tab_id)) = target
                && target_tab_id != drag.tab_id
                && drag.last_target_idx != Some(new_idx)
            {
                if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == drag.workspace_id)
                    && let Some(cur_idx) = ws.tab_ids.iter().position(|id| id == &drag.tab_id)
                {
                    let moved = ws.tab_ids.remove(cur_idx);
                    let insert_at = new_idx.min(ws.tab_ids.len());
                    ws.tab_ids.insert(insert_at, moved);
                }
                drag.last_target_idx = Some(new_idx);
                self.mark_dirty();
                if let Ok(f) = WireFrame::client_control(&ClientControl::ReorderTab {
                    workspace_id: drag.workspace_id.clone(),
                    tab_id: drag.tab_id.clone(),
                    new_index: new_idx,
                }) {
                    eff.outbound.push(f);
                }
                eff.actions.push(ClientAction::Redraw);
            }
            self.pointer.drag_tab = Some(drag);
            return (dir, eff);
        }

        let hit = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(x_pt, y_pt);
        let hovered = match &hit {
            HitTarget::None
            | HitTarget::Terminal
            | HitTarget::WindowDrag
            | HitTarget::TrafficLights
            | HitTarget::PopoverBackground
            | HitTarget::ModalBackdrop
            | HitTarget::ModalSurface
            | HitTarget::ContextMenuBackdrop => None,
            _ => Some(hit.clone()),
        };
        let _ = self.set_hovered_target(hovered);

        if self.overlays.has_new_tab_press() {
            if self.update_new_tab_press_hover(Some(hit)) {
                dir.wake_animation = true;
                eff.actions.push(ClientAction::Redraw);
            }
            return (dir, eff);
        }

        if self.pointer.terminal_captured || hit == HitTarget::Terminal {
            let active_btn = if (self.pointer.buttons_down & 1) != 0 {
                Some(MouseButton::Left)
            } else if (self.pointer.buttons_down & 2) != 0 {
                Some(MouseButton::Right)
            } else if (self.pointer.buttons_down & 4) != 0 {
                Some(MouseButton::Middle)
            } else {
                None
            };
            let (_, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Motion,
                active_btn,
                mods,
                (x_pt, y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            eff.merge(meff);
        } else {
            eff.actions.extend(self.clear_url_hover());
        }
        (dir, eff)
    }

    pub fn pointer_up(&mut self, ev: PointerButtonEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_up_at(ev, Instant::now())
    }

    pub fn pointer_up_at(
        &mut self,
        ev: PointerButtonEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.buttons_down &= !Self::mouse_button_bit(ev.button);
        self.pointer.last_mouse_pt = Some((ev.x_pt, ev.y_pt));
        let (platform, win_w, win_h) = self.chrome_layout_size();
        let hit = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(ev.x_pt, ev.y_pt);

        if ev.button == MouseButton::Left {
            if self.pointer.new_tab_captured || self.overlays.has_new_tab_press() {
                let was_captured = self.pointer.new_tab_captured;
                self.pointer.new_tab_captured = false;
                let (_, peff) = self.end_new_tab_press_at(hit, now);
                eff.merge(peff);
                dir.wake_animation = true;
                if was_captured {
                    dir.capture = PointerCapture::Release;
                }
                return (dir, eff);
            }
            if self.pointer.drag_tab.take().is_some() {
                dir.capture = PointerCapture::Release;
                return (dir, eff);
            }
        }

        if self.pointer.terminal_captured {
            let (_, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Release,
                Some(ev.button),
                ev.mods,
                (ev.x_pt, ev.y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            eff.merge(meff);
            if self.pointer.buttons_down == 0 {
                self.pointer.terminal_captured = false;
                dir.capture = PointerCapture::Release;
            }
        }
        (dir, eff)
    }

    pub fn pointer_scroll(&mut self, ev: PointerScrollEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_scroll_at(ev, Instant::now())
    }

    pub fn pointer_scroll_at(
        &mut self,
        ev: PointerScrollEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();

        if self.handle_modal_scroll(ev.x_pt, ev.y_pt, ev.modal_delta_y_pt) {
            self.pointer.wheel_notch_accum = 0.0;
            return (dir, eff);
        }
        let (platform, win_w, win_h) = self.chrome_layout_size();
        if self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(ev.x_pt, ev.y_pt)
            != HitTarget::Terminal
        {
            self.pointer.wheel_notch_accum = 0.0;
            return (dir, eff);
        }

        if self.local_config.smooth_scroll
            && !self.is_active_mouse_or_alt_screen()
            && let Some((delta_px, precise)) = ev.smooth_delta_px
        {
            self.pointer.wheel_notch_accum = 0.0;
            let cell_h_px = self
                .last_snapped_grid
                .filter(|g| g.cell_h_px > 0.0)
                .map(|g| g.cell_h_px)
                .unwrap_or_else(|| {
                    self.viewport_geometry
                        .map(|g| (g.cell_size_pt.1 * g.dpi_scale).max(1.0))
                        .unwrap_or(16.0)
                });
            let changed = if precise {
                delta_px.abs() > 0.0 && self.on_scroll_px(delta_px, cell_h_px)
            } else {
                delta_px.abs() > 0.001 && self.on_scroll_wheel_smooth(delta_px, cell_h_px, now)
            };
            if changed {
                dir.wake_animation = true;
                eff.actions.push(ClientAction::Redraw);
            }
            return (dir, eff);
        }

        self.pointer.wheel_notch_accum += ev.discrete_notches_delta;
        let notches = self.pointer.wheel_notch_accum.trunc() as isize;
        if notches == 0 {
            return (dir, eff);
        }
        self.pointer.wheel_notch_accum -= notches as f32;

        let btn = if notches > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let mut consumed = false;
        for _ in 0..notches.unsigned_abs().min(12) {
            let (c, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Press,
                Some(btn),
                ev.mods,
                (ev.x_pt, ev.y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            if c {
                consumed = true;
            }
            eff.merge(meff);
        }
        if !consumed {
            let _ = self.on_scroll(-notches * (ev.lines_per_notch.max(1) as isize));
        }
        (dir, eff)
    }

    pub fn pointer_leave(&mut self) -> (PointerDirective, ViewEffects) {
        let mut eff = ViewEffects::default();
        let _ = self.set_hovered_target(None);
        eff.actions.extend(self.clear_url_hover());
        (PointerDirective::default(), eff)
    }

    pub fn pointer_cancel(&mut self) -> (PointerDirective, ViewEffects) {
        self.pointer_cancel_at(Instant::now())
    }

    pub fn pointer_cancel_at(&mut self, now: Instant) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        let was_terminal = self.pointer.terminal_captured;
        let buttons_down = self.pointer.buttons_down;
        let last_pt = self.pointer.last_mouse_pt.unwrap_or((-1.0, -1.0));
        let had_capture =
            was_terminal || self.pointer.new_tab_captured || self.pointer.drag_tab.is_some();
        let cancelling_active = had_capture || self.overlays.has_new_tab_press();
        self.pointer = PointerGestureState::default();
        if cancelling_active {
            self.url_mouse_down = None;
            self.left_click_tracker.reset();
        }
        if self.cancel_new_tab_press() {
            dir.wake_animation = true;
            eff.actions.push(ClientAction::Redraw);
        }
        if was_terminal {
            let mut remaining = buttons_down;
            for btn in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
                let bit = Self::mouse_button_bit(btn);
                if (buttons_down & bit) != 0 {
                    remaining &= !bit;
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Release,
                        Some(btn),
                        Mods(0),
                        last_pt,
                        remaining != 0,
                        now,
                    );
                    eff.merge(meff);
                }
            }
        }
        if had_capture {
            dir.capture = PointerCapture::Release;
        }
        (dir, eff)
    }

    /// Deterministic timestamp-parameterized entry point for [`Self::encode_mouse_with_effects`].
    /// Does not open the self-drawn context menu (use [`Self::pointer_down_at`]).
    pub fn encode_mouse_with_effects_at(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        now: Instant,
    ) -> ViewEffects {
        self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
        self.encode_mouse_with_effects_inner(input, view_px, cell_px, now)
    }

    pub(super) fn encode_mouse_with_effects_inner(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        now: Instant,
    ) -> ViewEffects {
        let mut effects = ViewEffects::default();

        // While a foreground modal or context menu is open, never forward mouse to terminal.
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            self.left_click_tracker.reset();
            return effects;
        }
        if input.action == MouseAction::Press {
            if self.is_selection_mode_active() {
                self.exit_selection_mode(false);
            }
            if self.is_search_bar_focused() {
                self.unfocus_search_bar();
            }
        }

        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return effects;
        };
        let is_desktop = self.client_kind.is_desktop();
        let Some((
            pty_cols,
            pty_rows,
            mouse_tracking,
            viewport_gen,
            is_alt_screen,
            has_selection,
            selecting_drag,
            scroll_offset_px,
            scroll_cell_h_px,
        )) = self.replicas.get(&tab_id).map(|r| {
            let (c, rr) = r.vt.terminal().size();
            (
                c,
                rr,
                r.vt.terminal().is_mouse_tracking_enabled(),
                r.viewport_gen,
                r.vt.terminal().is_alt_screen(),
                r.vt.terminal().has_selection(),
                r.selecting_drag,
                r.scroll_offset_px,
                r.smooth_scroll_cell_h_px,
            )
        }) else {
            return effects;
        };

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
        let subrow_shift_y = if scroll_offset_px.is_finite()
            && scroll_offset_px != 0.0
            && scroll_cell_h_px > 0.0
        {
            (scroll_offset_px.round() / scroll_cell_h_px) * tf.cell_h * tf.scale
        } else {
            0.0
        };
        let map_point = |x_px: f32, y_px: f32| -> Option<(u16, u16)> {
            if subrow_shift_y == 0.0 {
                return inverse_map_point(x_px, y_px, &tf);
            }
            if x_px < tf.offset_x
                || y_px < tf.offset_y
                || x_px >= tf.offset_x + tf.scaled_w
                || y_px >= tf.offset_y + tf.scaled_h
            {
                return None;
            }
            let adjusted_y = y_px - subrow_shift_y;
            if adjusted_y < tf.offset_y || adjusted_y >= tf.offset_y + tf.scaled_h {
                // Audit P3-02: pointer is over a scrolled-in overscan strip (outside the main
                // viewport grid). Return `None` so normal hover/click never hits a link from the
                // clamped edge row, while drag selection still falls through to clamped extension.
                return None;
            }
            inverse_map_point(x_px, adjusted_y, &tf)
        };

        let key_mods = KeyMods::from_ghostty_bits(input.mods.0);
        self.last_mouse_mods = key_mods;

        // 1. Always finish paired TUI-URL release suppression EVEN if Cmd/Ctrl was released
        //    before mouse-up OR the pointer moved outside the grid!
        if self.suppressed_url_mouse_down {
            match (input.action, input.button) {
                (MouseAction::Release, Some(MouseButton::Left)) => {
                    self.suppressed_url_mouse_down = false;
                    if let Some((dx, dy, pending)) = self.url_mouse_down.take() {
                        let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                        if dist <= 3.0 {
                            match pending {
                                PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                                    effects.actions.push(ClientAction::OpenExternalUrl(url));
                                }
                                PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                                    effects.actions.push(ClientAction::OpenLocalPath(path));
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some((col, row)) = map_point(input.x_px, input.y_px) {
                        self.last_mouse_cell = Some((col, row));
                        self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
                    } else {
                        self.clear_url_hover_into(&mut effects.actions);
                    }
                    return effects;
                }
                (MouseAction::Motion, _) => {
                    if let Some((dx, dy, _)) = &self.url_mouse_down {
                        let dist = ((input.x_px - *dx).powi(2) + (input.y_px - *dy).powi(2)).sqrt();
                        if dist > 3.0 {
                            self.url_mouse_down = None;
                        }
                    }
                    return effects;
                }
                _ => {}
            }
        }

        // 1b. Always finish an active local drag or Shift+Click selection on Left Release EVEN if
        //     the pointer moved outside the viewport OR Shift was released before mouse-up!
        if selecting_drag
            && input.action == MouseAction::Release
            && input.button == Some(MouseButton::Left)
        {
            let mut visual_changed = false;
            let mut had_drag_selection = false;
            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                let gesture_changed = replica.selection_gesture_changed;
                let shift_extended = replica.selection_shift_extended;
                let granularity = replica.selection_granularity;
                replica.selecting_drag = false;
                replica.selection_granularity = SelectionGranularity::Cell;
                replica.selection_gesture_changed = false;
                replica.selection_shift_extended = false;
                if gesture_changed {
                    if !shift_extended
                        && granularity == SelectionGranularity::Cell
                        && replica.vt.terminal().active_selection_is_single_cell()
                    {
                        let _ = replica.vt.terminal_mut().clear_selection();
                        replica.render_dirty = true;
                        visual_changed = true;
                    } else if replica.vt.terminal().has_selection() {
                        had_drag_selection = true;
                        replica.render_dirty = true;
                        visual_changed = true;
                    }
                } else if granularity != SelectionGranularity::Cell
                    && !replica.vt.terminal().has_selection()
                {
                    replica.vt.terminal_mut().clear_selection_anchor();
                }
            }
            if had_drag_selection
                && let Some(selected_text) = self.copy_selection()
                && !selected_text.is_empty()
            {
                effects
                    .actions
                    .push(ClientAction::CopyClipboard(selected_text));
            }
            if let Some((dx, dy, pending)) = self.url_mouse_down.take()
                && !had_drag_selection
            {
                let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                if dist <= 3.0 {
                    match pending {
                        PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenExternalUrl(url));
                        }
                        PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenLocalPath(path));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((col, row)) = map_point(input.x_px, input.y_px) {
                self.last_mouse_cell = Some((col, row));
                self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
            } else {
                self.last_mouse_cell = None;
                self.clear_url_hover_into(&mut effects.actions);
            }
            if visual_changed {
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            return effects;
        }

        let mod_held = self.is_url_modifier_held(key_mods);
        let shift_bypass = (input.mods.0 & Mods::SHIFT) != 0;

        let in_bounds_cell = map_point(input.x_px, input.y_px);
        let cell = in_bounds_cell.or_else(|| {
            if (selecting_drag && input.action == MouseAction::Motion && input.any_button_pressed)
                || (mouse_tracking
                    && !shift_bypass
                    && !selecting_drag
                    && (input.action == MouseAction::Release
                        || (input.action == MouseAction::Motion && input.any_button_pressed)))
                || (is_desktop
                    && shift_bypass
                    && input.action == MouseAction::Press
                    && input.button == Some(MouseButton::Left)
                    && input.x_px >= 0.0
                    && input.y_px >= 0.0
                    && input.x_px < view_px.0
                    && input.y_px < view_px.1)
            {
                clamped_cell_from_point(input.x_px, input.y_px - subrow_shift_y, &tf)
            } else {
                None
            }
        });
        let Some((col, row)) = cell else {
            self.last_mouse_cell = None;
            self.clear_url_hover_into(&mut effects.actions);
            return effects;
        };
        self.last_mouse_cell = in_bounds_cell;

        // 3. On-demand URL hover & click evaluation.
        if mouse_tracking {
            if mod_held && in_bounds_cell.is_some() {
                let hit = self.query_url_at(&tab_id, viewport_gen, col, row);
                if let Some(m) = hit {
                    self.set_url_hover_state(Some(m.clone()), true, &mut effects.actions);
                    if input.action == MouseAction::Press && input.button == Some(MouseButton::Left)
                    {
                        self.suppressed_url_mouse_down = true;
                        self.url_mouse_down = match m.action {
                            ContentAction::OpenUrl { url, .. } => {
                                Some((input.x_px, input.y_px, PendingLinkClick::OpenUrl(url)))
                            }
                            ContentAction::OpenLocalFile { path, .. } if !self.is_remote => Some((
                                input.x_px,
                                input.y_px,
                                PendingLinkClick::OpenLocalFile(path),
                            )),
                            ContentAction::OpenLocalFile { .. } => None,
                        };
                        return effects;
                    }
                    if input.action == MouseAction::Motion {
                        return effects;
                    }
                } else {
                    self.set_url_hover_state(None, false, &mut effects.actions);
                }
            } else {
                // Under TUI mouse tracking without Cmd/Ctrl, plain hover & click ALWAYS
                // pass straight through to the TUI!
                self.set_url_hover_state(None, false, &mut effects.actions);
            }
        } else if input.action == MouseAction::Motion && !selecting_drag {
            self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
        }

        // 4. Terminal mouse reporting protocol (when active and not Shift-bypassed).
        let grid_w = (f32::from(tf.cols) * tf.cell_w).max(1.0);
        let grid_h = (f32::from(tf.rows) * tf.cell_h).max(1.0);
        let unscaled_x =
            ((input.x_px - tf.offset_x) / tf.scale).clamp(0.0, (grid_w - 0.01).max(0.0));
        let unscaled_y =
            ((input.y_px - tf.offset_y) / tf.scale).clamp(0.0, (grid_h - 0.01).max(0.0));

        if !shift_bypass
            && !selecting_drag
            && let Some(replica) = self.replicas.get_mut(&tab_id)
        {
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
                if input.action == MouseAction::Press {
                    self.left_click_tracker.reset();
                }
                effects.outbound.push(WireFrame::PtyInput {
                    tab_id,
                    data: Bytes::from(bytes),
                });
                return effects;
            }
        }

        // 5. Local viewport/scrollback selection + normal-mode URL click handling.
        let mut visual_changed = false;
        let mut extended_existing = false;
        let mut suppress_url_open = false;
        let mut dragged = false;
        let mut left_press_click_count: u8 = 1;
        let mut double_click_url_span: Option<((u16, u16), (u16, u16))> = None;
        if input.action == MouseAction::Press {
            match input.button {
                Some(MouseButton::Left) => {
                    if shift_bypass && !mouse_tracking {
                        self.left_click_tracker.reset();
                        left_press_click_count = 1;
                    } else {
                        let max_click_dist = cell_px.0.min(cell_px.1).max(4.0);
                        left_press_click_count = self.left_click_tracker.register(
                            input.x_px,
                            input.y_px,
                            now,
                            max_click_dist,
                            &tab_id,
                            viewport_gen,
                            is_alt_screen,
                            shift_bypass,
                        );
                    }
                    if left_press_click_count == 2 {
                        double_click_url_span = self
                            .query_url_at(&tab_id, viewport_gen, col, row)
                            .and_then(|m| content_match_viewport_span(&m));
                    }
                }
                Some(MouseButton::Right | MouseButton::Middle) => {
                    self.left_click_tracker.reset();
                }
                _ => {}
            }
        }

        if let Some(replica) = self.replicas.get_mut(&tab_id) {
            match (input.action, input.button) {
                (MouseAction::Press, Some(MouseButton::Left)) => {
                    match left_press_click_count {
                        2 => {
                            let selected = if let Some((start, end)) = double_click_url_span {
                                replica
                                    .vt
                                    .terminal_mut()
                                    .select_viewport_range_with_anchor(
                                        start,
                                        end,
                                        (col, row),
                                        false,
                                    )
                                    .is_ok()
                            } else {
                                replica
                                    .vt
                                    .terminal_mut()
                                    .select_word_viewport((col, row))
                                    .unwrap_or(false)
                            };
                            replica.selecting_drag = true;
                            replica.selection_granularity = SelectionGranularity::Word;
                            replica.selection_gesture_changed = selected;
                            replica.selection_shift_extended = false;
                            suppress_url_open = true;
                        }
                        3 => {
                            let selected = replica
                                .vt
                                .terminal_mut()
                                .select_line_viewport((col, row))
                                .unwrap_or(false);
                            replica.selecting_drag = true;
                            replica.selection_granularity = SelectionGranularity::Line;
                            replica.selection_gesture_changed = selected;
                            replica.selection_shift_extended = false;
                            suppress_url_open = true;
                        }
                        _ => {
                            let can_extend = shift_bypass && (!mouse_tracking || has_selection);
                            if can_extend
                                && replica
                                    .vt
                                    .terminal_mut()
                                    .extend_selection_viewport((col, row), false)
                                    .unwrap_or(false)
                            {
                                extended_existing = true;
                                replica.selecting_drag = true;
                                replica.selection_granularity = SelectionGranularity::Cell;
                                replica.selection_gesture_changed = true;
                                replica.selection_shift_extended = true;
                            } else {
                                let _ = replica
                                    .vt
                                    .terminal_mut()
                                    .begin_selection_viewport((col, row));
                                replica.selecting_drag = true;
                                replica.selection_granularity = SelectionGranularity::Cell;
                                replica.selection_gesture_changed = false;
                                replica.selection_shift_extended = false;
                            }
                        }
                    }
                    replica.render_dirty = true;
                    visual_changed = true;
                }
                (MouseAction::Motion, _) if replica.selecting_drag && input.any_button_pressed => {
                    if replica
                        .vt
                        .terminal_mut()
                        .update_selection_drag_viewport_with_granularity(
                            (col, row),
                            false,
                            replica.selection_granularity,
                        )
                        .unwrap_or(false)
                    {
                        replica.selection_gesture_changed = true;
                        replica.render_dirty = true;
                        visual_changed = true;
                        dragged = true;
                    }
                }
                (MouseAction::Release, Some(MouseButton::Left)) => {
                    replica.selecting_drag = false;
                    replica.selection_granularity = SelectionGranularity::Cell;
                    replica.selection_gesture_changed = false;
                    replica.selection_shift_extended = false;
                }
                _ => {}
            }
        }
        if extended_existing || dragged {
            self.left_click_tracker.reset();
        }

        if input.action == MouseAction::Press && input.button == Some(MouseButton::Left) {
            if extended_existing || suppress_url_open {
                self.url_mouse_down = None;
            } else {
                let click_mode = self.local_config.content.url_click_mode;
                let allow_local = !self.is_remote;
                self.url_mouse_down = self
                    .query_url_at(&tab_id, viewport_gen, col, row)
                    .and_then(|m| {
                        let explicit = m.action.is_explicit_underline();
                        if !url_click_allowed(click_mode, explicit, mod_held) {
                            return None;
                        }
                        match m.action {
                            ContentAction::OpenUrl { url, .. } => {
                                Some((input.x_px, input.y_px, PendingLinkClick::OpenUrl(url)))
                            }
                            ContentAction::OpenLocalFile { path, .. } if allow_local => Some((
                                input.x_px,
                                input.y_px,
                                PendingLinkClick::OpenLocalFile(path),
                            )),
                            ContentAction::OpenLocalFile { .. } => None,
                        }
                    });
            }
        }

        if input.action == MouseAction::Release && input.button == Some(MouseButton::Left) {
            if let Some((dx, dy, pending)) = self.url_mouse_down.take() {
                let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                if dist <= 3.0 {
                    match pending {
                        PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenExternalUrl(url));
                        }
                        PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenLocalPath(path));
                        }
                        _ => {}
                    }
                }
            }
            self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
        }

        if visual_changed {
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
        }

        effects
    }

    pub(super) fn is_url_modifier_held(&self, mods: KeyMods) -> bool {
        if self.is_macos {
            mods.super_key
        } else {
            mods.ctrl
        }
    }

    pub(super) fn query_url_at(
        &mut self,
        tab_id: &str,
        viewport_gen: u64,
        col: u16,
        row: u16,
    ) -> Option<ContentMatch> {
        let allow_local_files = !self.is_remote;
        let meta_cwd = if allow_local_files {
            self.tabs
                .get(tab_id)
                .and_then(|t| t.cwd.as_deref())
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let replica = self.replicas.get(tab_id)?;
        let effective_cwd = if allow_local_files {
            meta_cwd.or_else(|| replica.vt.terminal().pwd())
        } else {
            None
        };
        match_at_with_context(
            replica.vt.terminal(),
            &mut self.url_line_cache,
            tab_id,
            viewport_gen,
            col,
            row,
            LocalFileContext {
                cwd: effective_cwd.as_deref(),
                allow_local_files,
            },
        )
    }

    pub(super) fn refresh_url_hover_at(
        &mut self,
        tab_id: &str,
        viewport_gen: u64,
        col: u16,
        row: u16,
        actions: &mut Vec<ClientAction>,
    ) {
        let Some(replica) = self.replicas.get(tab_id) else {
            self.set_url_hover_state(None, false, actions);
            return;
        };
        let mouse_tracking = replica.vt.terminal().is_mouse_tracking_enabled();
        let mod_held = self.is_url_modifier_held(self.last_mouse_mods);
        if mouse_tracking && !mod_held {
            self.set_url_hover_state(None, false, actions);
            return;
        }
        let click_mode = self.local_config.content.url_click_mode;
        let matched = self.query_url_at(tab_id, viewport_gen, col, row);
        let clickable = matched.as_ref().is_some_and(|m| {
            let explicit = m.action.is_explicit_underline();
            if mouse_tracking {
                mod_held
            } else {
                url_click_allowed(click_mode, explicit, mod_held)
            }
        });
        self.set_url_hover_state(matched, clickable, actions);
    }

    pub(super) fn set_url_hover_state(
        &mut self,
        next: Option<ContentMatch>,
        clickable: bool,
        actions: &mut Vec<ClientAction>,
    ) {
        let next_hand = next.is_some() && clickable;
        let visual_changed = self.hovered_url != next || self.hovered_url_clickable != next_hand;
        let hand_changed = self.cursor_hand_active != next_hand;
        if visual_changed {
            self.hovered_url = next;
            self.hovered_url_clickable = next_hand;
            self.mark_dirty();
            actions.push(ClientAction::Redraw);
        }
        if hand_changed {
            self.cursor_hand_active = next_hand;
            actions.push(ClientAction::SetCursorHand(next_hand));
        }
    }

    pub(super) fn clear_url_hover_into(&mut self, actions: &mut Vec<ClientAction>) {
        self.last_mouse_cell = None;
        self.url_mouse_down = None;
        self.set_url_hover_state(None, false, actions);
    }

    /// Clears stale hovered URL underline and hand cursor when the active tab's viewport content
    /// changes (PTY output, resize, `FormatterSync`, `SnapshotChunk`) without scanning the grid.
    pub(super) fn clear_active_url_hover_on_content_change(&mut self, actions: &mut Vec<ClientAction>) {
        if self.hovered_url.is_some() || self.hovered_url_clickable || self.cursor_hand_active {
            self.hovered_url = None;
            self.hovered_url_clickable = false;
            self.url_mouse_down = None;
            if self.cursor_hand_active {
                self.cursor_hand_active = false;
                actions.push(ClientAction::SetCursorHand(false));
            }
        }
    }

    /// Resets hovered URL underline and hand cursor (e.g., on `mouseExited:` / `WM_MOUSELEAVE`).
    pub fn clear_url_hover(&mut self) -> Vec<ClientAction> {
        let mut actions = Vec::new();
        self.clear_url_hover_into(&mut actions);
        actions
    }

    /// Re-evaluates stationary URL hover highlight & hand cursor when modifier keys change
    /// (`flagsChanged:` on macOS, modifier `WM_KEYDOWN`/`WM_KEYUP` on Windows).
    pub fn on_modifiers_changed(&mut self, mods: KeyMods) -> Vec<ClientAction> {
        let mut actions = Vec::new();
        self.last_mouse_mods = mods;
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            return actions;
        }
        let Some((col, row)) = self.last_mouse_cell else {
            return actions;
        };
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return actions;
        };
        let Some(viewport_gen) = self.replicas.get(&tab_id).map(|r| r.viewport_gen) else {
            return actions;
        };
        self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut actions);
        actions
    }

    pub fn hovered_url(&self) -> Option<&ContentMatch> {
        self.hovered_url.as_ref()
    }

    pub fn cursor_hand_active(&self) -> bool {
        self.cursor_hand_active
    }

}
