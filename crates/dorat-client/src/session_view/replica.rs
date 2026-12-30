use std::time::Instant;

use dorat_core::config::{Config, CursorBlinkMode};
use dorat_vt::{
    AnchorId, KeyEncoder, MouseEncoder, RenderFrame, RenderState, SelectionGranularity,
    SnapshotRestore, Terminal, VtError,
};

use super::search::{ReplicaSearchCache, TerminalSearch};
use super::selection_mode::SelectionMode;
use super::{
    SMOOTH_SCROLL_DIRTY_THRESHOLD_PX, SMOOTH_SCROLL_EASE_HALF_LIFE_MS, WindowSessionView,
    map_cursor_style_config, map_macos_option_as_alt,
};
use crate::local_echo::LocalEchoState;

pub(super) fn sync_replica_cursor_and_overscan(replica: &mut TabReplica, cfg: &Config) {
    let term = replica.vt.terminal_mut();
    let _ = term.set_default_cursor_style(map_cursor_style_config(cfg.cursor_style));
    let _ = term.set_default_cursor_blink(cfg.cursor_blink != CursorBlinkMode::Off);
    let overscan = if cfg.smooth_scroll { 1 } else { 0 };
    let _ = replica.render_state.set_overscan(overscan, overscan);
    if !cfg.smooth_scroll {
        replica.clear_smooth_scroll();
    }
    replica
        .key_encoder
        .set_macos_option_as_alt(map_macos_option_as_alt(
            cfg.macos_option_as_alt,
            cfg!(target_os = "macos"),
        ));
    replica.render_dirty = true;
}

pub(super) enum ReplicaVt {
    Restoring(SnapshotRestore),
    Live(Terminal),
    Transitioning,
}

impl ReplicaVt {
    pub(super) fn terminal(&self) -> &Terminal {
        match self {
            Self::Restoring(r) => r.terminal(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }

    pub(super) fn terminal_mut(&mut self) -> &mut Terminal {
        match self {
            Self::Restoring(r) => r.terminal_mut(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }
}


pub(super) struct TabReplica {
    pub(super) vt: ReplicaVt,
    pub(super) render_state: RenderState,
    pub(super) key_encoder: KeyEncoder,
    pub(super) mouse_encoder: MouseEncoder,
    pub(super) last_seq: u64,
    pub(super) active_sync_id: Option<u64>,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) cell_w_px: u32,
    pub(super) cell_h_px: u32,
    pub(super) selecting_drag: bool,
    pub(super) selection_granularity: SelectionGranularity,
    pub(super) selection_gesture_changed: bool,
    pub(super) selection_shift_extended: bool,
    pub(super) viewport_scroll_offset: usize,
    pub(super) scroll_offset_px: f32,
    pub(super) scroll_offset_rendered_px: f32,
    pub(super) smooth_scroll_target_rem_px: f32,
    pub(super) smooth_scroll_last_tick: Option<Instant>,
    pub(super) smooth_scroll_cell_h_px: f32,
    pub(super) viewport_gen: u64,
    pub(super) last_frame: Option<RenderFrame>,
    pub(super) render_dirty: bool,
    pub(super) local_echo: LocalEchoState,
    pub(super) overlay: ReplicaOverlay,
}

impl TabReplica {
    pub(super) fn from_snapshot_restore(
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
            selecting_drag: false,
            selection_granularity: SelectionGranularity::Cell,
            selection_gesture_changed: false,
            selection_shift_extended: false,
            viewport_scroll_offset: 0,
            scroll_offset_px: 0.0,
            scroll_offset_rendered_px: 0.0,
            smooth_scroll_target_rem_px: 0.0,
            smooth_scroll_last_tick: None,
            smooth_scroll_cell_h_px: cell_h_px.max(1) as f32,
            viewport_gen: 1,
            last_frame: None,
            render_dirty: true,
            local_echo: LocalEchoState::new(),
            overlay: ReplicaOverlay::default(),
        })
    }

    pub(super) fn from_live_terminal(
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
            selecting_drag: false,
            selection_granularity: SelectionGranularity::Cell,
            selection_gesture_changed: false,
            selection_shift_extended: false,
            viewport_scroll_offset: 0,
            scroll_offset_px: 0.0,
            scroll_offset_rendered_px: 0.0,
            smooth_scroll_target_rem_px: 0.0,
            smooth_scroll_last_tick: None,
            smooth_scroll_cell_h_px: cell_h_px.max(1) as f32,
            viewport_gen: 1,
            last_frame: None,
            render_dirty: true,
            local_echo: LocalEchoState::new(),
            overlay: ReplicaOverlay::default(),
        })
    }

    pub(super) fn clear_search_cache(&mut self) {
        TerminalSearch::clear(self.vt.terminal_mut(), &mut self.overlay.search);
    }

    pub(super) fn clear_selection_mode(&mut self, clear_selection: bool) {
        let Some(sm) = self.overlay.selection_mode.take() else {
            return;
        };
        sm.release(self.vt.terminal_mut(), clear_selection);
        self.render_dirty = true;
    }

    pub(super) fn scroll_viewport_to_row(&mut self, row: u32) {
        let _ = self.vt.terminal_mut().scroll_viewport_row(row as usize);
        let _ = self.sync_viewport_scroll_from_vt();
        self.viewport_gen = self.viewport_gen.saturating_add(1);
        self.render_dirty = true;
    }

    pub(super) fn reconcile_selection_after_mutation(&mut self, prev_alt: bool) {
        let Some(sm) = self.overlay.selection_mode.take() else {
            return;
        };
        self.overlay.selection_mode = sm.reconcile_after_mutation(self.vt.terminal_mut(), prev_alt);
        self.render_dirty = true;
    }

    pub(super) fn clear_smooth_scroll(&mut self) -> bool {
        let had = self.scroll_offset_px != 0.0
            || self.scroll_offset_rendered_px != 0.0
            || self.smooth_scroll_target_rem_px != 0.0
            || self.smooth_scroll_last_tick.is_some();
        self.scroll_offset_px = 0.0;
        self.scroll_offset_rendered_px = 0.0;
        self.smooth_scroll_target_rem_px = 0.0;
        self.smooth_scroll_last_tick = None;
        had
    }

    /// Synchronizes `viewport_scroll_offset` from `libghostty-vt`'s authoritative `scrollbar()`
    /// and clears/clamps sub-row smooth-scroll offsets whenever a hard scrollback boundary or
    /// alt-screen/mouse-tracking mode is active.
    pub(super) fn sync_viewport_scroll_from_vt(&mut self) -> bool {
        let term = self.vt.terminal();
        if term.is_alt_screen() || term.is_mouse_tracking_enabled() {
            self.viewport_scroll_offset = 0;
            return self.clear_smooth_scroll();
        }
        let sb = term.scrollbar();
        let max_scroll = sb.total.saturating_sub(sb.len) as usize;
        let real_offset = max_scroll.saturating_sub(sb.offset as usize);
        self.viewport_scroll_offset = real_offset;
        if max_scroll == 0 {
            return self.clear_smooth_scroll();
        }
        let mut changed = false;
        if self.scroll_offset_px > 0.0 && (sb.at_top() || real_offset >= max_scroll) {
            self.scroll_offset_px = 0.0;
            self.scroll_offset_rendered_px = 0.0;
            if self.smooth_scroll_target_rem_px > 0.0 {
                self.smooth_scroll_target_rem_px = 0.0;
                self.smooth_scroll_last_tick = None;
            }
            changed = true;
        }
        if self.scroll_offset_px < 0.0 && (sb.at_bottom() || real_offset == 0) {
            self.scroll_offset_px = 0.0;
            self.scroll_offset_rendered_px = 0.0;
            if self.smooth_scroll_target_rem_px < 0.0 {
                self.smooth_scroll_target_rem_px = 0.0;
                self.smooth_scroll_last_tick = None;
            }
            changed = true;
        }
        changed
    }

    pub(super) fn promote_to_live_if_restoring(&mut self) {
        if matches!(self.vt, ReplicaVt::Restoring(_)) {
            let prev = std::mem::replace(&mut self.vt, ReplicaVt::Transitioning);
            if let ReplicaVt::Restoring(mut sr) = prev {
                sr.finish_history();
                self.vt = ReplicaVt::Live(sr.into_terminal());
            }
        }
    }

    pub(super) fn ensure_frame_fresh(&mut self) -> Result<(), VtError> {
        if self.render_dirty || self.last_frame.is_none() {
            let frame = self.render_state.update(self.vt.terminal())?;
            self.last_frame = Some(frame);
            self.render_dirty = false;
        }
        Ok(())
    }

    pub(super) fn render_frame(&mut self) -> Result<&RenderFrame, VtError> {
        self.ensure_frame_fresh()?;
        Ok(self.last_frame.as_ref().expect("last_frame populated"))
    }
}

pub(super) fn pin_or_update(term: &mut Terminal, slot: &mut Option<AnchorId>, pos: (u16, u32)) {
    if let Some(id) = *slot {
        if !term.update_screen_anchor(id, pos) {
            term.untrack_anchor(id);
            *slot = term.track_screen_anchor(pos);
        }
    } else {
        *slot = term.track_screen_anchor(pos);
    }
}

#[derive(Default)]

pub(super) struct ReplicaOverlay {
    pub(super) selection_mode: Option<SelectionMode>,
    pub(super) search: ReplicaSearchCache,
}

impl WindowSessionView {
    pub fn viewed_tab_scroll_offset(&self) -> usize {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .map(|r| r.viewport_scroll_offset)
            .unwrap_or(0)
    }

    pub fn scroll_to_top(&mut self) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        let max_scroll = replica.vt.terminal().scrollback_rows();
        if max_scroll == 0 || replica.viewport_scroll_offset >= max_scroll {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_top();
        let _ = replica.sync_viewport_scroll_from_vt();
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        if replica.viewport_scroll_offset == 0 {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
        let _ = replica.sync_viewport_scroll_from_vt();
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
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
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        let max_scroll = replica.vt.terminal().scrollback_rows();
        if max_scroll == 0 {
            replica.viewport_scroll_offset = 0;
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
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
        if new_offset == old_offset {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_delta(delta_lines);
        let _ = replica.sync_viewport_scroll_from_vt();
        if replica.selecting_drag
            && let Some(cell) = self.last_mouse_cell
            && replica
                .vt
                .terminal_mut()
                .update_selection_drag_viewport_with_granularity(
                    cell,
                    false,
                    replica.selection_granularity,
                )
                .unwrap_or(false)
        {
            replica.selection_gesture_changed = true;
        }
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
    }

    /// Applies a sub-row physical-pixel scroll delta (`delta_px > 0` scrolls up into scrollback,
    /// shifting content downward to reveal `overscan_above`; `delta_px < 0` scrolls down toward
    /// the bottom, revealing `overscan_below`). Returns `true` and bumps `dirty_gen` only when
    /// integer rows stepped or sub-row offset crossed `SMOOTH_SCROLL_DIRTY_THRESHOLD_PX` (0.25px).
    pub fn on_scroll_px(&mut self, delta_px: f32, cell_h_px: f32) -> bool {
        if !delta_px.is_finite() || !cell_h_px.is_finite() || cell_h_px <= 0.0 || delta_px == 0.0 {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return false;
        };
        if !self.local_config.smooth_scroll
            || replica.vt.terminal().is_alt_screen()
            || replica.vt.terminal().is_mouse_tracking_enabled()
        {
            replica.viewport_scroll_offset = 0;
            if replica.clear_smooth_scroll() {
                self.mark_dirty();
                return true;
            }
            return false;
        }

        let mut sb = replica.vt.terminal().scrollbar();
        let max_scroll = sb.total.saturating_sub(sb.len) as usize;
        if max_scroll == 0 {
            replica.viewport_scroll_offset = 0;
            if replica.clear_smooth_scroll() {
                self.mark_dirty();
                return true;
            }
            return false;
        }

        replica.viewport_scroll_offset = max_scroll.saturating_sub(sb.offset as usize);
        let mut offset = replica.scroll_offset_px + delta_px;
        let mut scrolled_rows = false;

        while offset >= cell_h_px {
            if sb.at_top() || replica.viewport_scroll_offset >= max_scroll {
                offset = 0.0;
                break;
            }
            let _ = replica.vt.terminal_mut().scroll_viewport_delta(-1);
            offset -= cell_h_px;
            scrolled_rows = true;
            sb = replica.vt.terminal().scrollbar();
            let cur_max = sb.total.saturating_sub(sb.len) as usize;
            replica.viewport_scroll_offset = cur_max.saturating_sub(sb.offset as usize);
        }
        while offset <= -cell_h_px {
            if sb.at_bottom() || replica.viewport_scroll_offset == 0 {
                offset = 0.0;
                break;
            }
            let _ = replica.vt.terminal_mut().scroll_viewport_delta(1);
            offset += cell_h_px;
            scrolled_rows = true;
            sb = replica.vt.terminal().scrollbar();
            let cur_max = sb.total.saturating_sub(sb.len) as usize;
            replica.viewport_scroll_offset = cur_max.saturating_sub(sb.offset as usize);
        }

        // Hard boundary clamp: never overscroll past top or bottom of scrollback.
        let cur_max = sb.total.saturating_sub(sb.len) as usize;
        if offset > 0.0 && (sb.at_top() || replica.viewport_scroll_offset >= cur_max) {
            offset = 0.0;
        }
        if offset < 0.0 && (sb.at_bottom() || replica.viewport_scroll_offset == 0) {
            offset = 0.0;
        }
        if offset == 0.0 {
            offset = 0.0;
        }
        replica.scroll_offset_px = offset;
        replica.smooth_scroll_cell_h_px = cell_h_px;

        let crossed_threshold =
            (offset - replica.scroll_offset_rendered_px).abs() >= SMOOTH_SCROLL_DIRTY_THRESHOLD_PX
                || (offset == 0.0 && replica.scroll_offset_rendered_px != 0.0);

        if scrolled_rows {
            if replica.selecting_drag
                && let Some(cell) = self.last_mouse_cell
                && replica
                    .vt
                    .terminal_mut()
                    .update_selection_drag_viewport_with_granularity(
                        cell,
                        false,
                        replica.selection_granularity,
                    )
                    .unwrap_or(false)
            {
                replica.selection_gesture_changed = true;
            }
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
            replica.render_dirty = true;
            replica.local_echo.reset_to_probing();
            self.hovered_url = None;
            self.hovered_url_clickable = false;
            self.url_mouse_down = None;
            self.left_click_tracker.reset();
        }

        if scrolled_rows || crossed_threshold {
            replica.scroll_offset_rendered_px = offset;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    /// Snaps residual sub-half-pixel float drift onto an exact integer row boundary once a
    /// discrete mouse-wheel smooth-scroll impulse finishes easing, preventing the viewport from
    /// resting permanently near `±cell_h_px`.
    pub(super) fn finalize_smooth_wheel_boundary_snap(&mut self, tab_id: &str, cell_h_px: f32) -> bool {
        enum WheelSnap {
            None,
            Zero,
            Step(f32),
        }
        let action = {
            let Some(replica) = self.replicas.get_mut(tab_id) else {
                return false;
            };
            if replica.smooth_scroll_target_rem_px.abs() >= 0.01 {
                return false;
            }
            let off = replica.scroll_offset_px;
            if off == 0.0 {
                WheelSnap::None
            } else if off > 0.0 && (cell_h_px - off) <= 0.5 {
                WheelSnap::Step(cell_h_px - off)
            } else if off < 0.0 && (cell_h_px + off) <= 0.5 {
                WheelSnap::Step(-(cell_h_px + off))
            } else if off.abs() <= 0.5 {
                replica.scroll_offset_px = 0.0;
                replica.scroll_offset_rendered_px = 0.0;
                WheelSnap::Zero
            } else {
                WheelSnap::None
            }
        };
        match action {
            WheelSnap::None => false,
            WheelSnap::Zero => {
                self.mark_dirty();
                true
            }
            WheelSnap::Step(delta) => {
                let stepped = self.on_scroll_px(delta, cell_h_px);
                let zeroed = if let Some(replica) = self.replicas.get_mut(tab_id)
                    && replica.scroll_offset_px != 0.0
                    && replica.scroll_offset_px.abs() <= 0.5
                {
                    replica.scroll_offset_px = 0.0;
                    replica.scroll_offset_rendered_px = 0.0;
                    true
                } else {
                    false
                };
                if zeroed {
                    self.mark_dirty();
                }
                stepped || zeroed
            }
        }
    }

    /// Queues a discrete mouse-wheel scroll impulse (`delta_px > 0` up, `< 0` down) to be
    /// smoothly eased out across frames via [`Self::tick_smooth_scroll_at`].
    pub fn on_scroll_wheel_smooth(
        &mut self,
        delta_px: f32,
        cell_h_px: f32,
        now: Instant,
    ) -> bool {
        if !self.local_config.smooth_scroll
            || !delta_px.is_finite()
            || !cell_h_px.is_finite()
            || cell_h_px <= 0.0
            || delta_px == 0.0
            || self.is_active_mouse_or_alt_screen()
        {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let (initial_step, finished) = {
            let Some(replica) = self.replicas.get_mut(&tab_id) else {
                return false;
            };
            if replica.vt.terminal().scrollback_rows() == 0 {
                replica.clear_smooth_scroll();
                return false;
            }
            let max_backlog = cell_h_px * 30.0;
            let total = (replica.smooth_scroll_target_rem_px + delta_px)
                .clamp(-max_backlog, max_backlog);
            let raw_step = if total.abs() <= 0.5 {
                total
            } else {
                total * 0.25
            };
            let (step, rem) = if (total - raw_step).abs() < 0.5 {
                (total, 0.0)
            } else {
                (raw_step, total - raw_step)
            };
            replica.smooth_scroll_cell_h_px = cell_h_px;
            if rem == 0.0 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
            } else {
                replica.smooth_scroll_target_rem_px = rem;
                replica.smooth_scroll_last_tick = Some(now);
            }
            (step, rem == 0.0)
        };
        let mut changed = self.on_scroll_px(initial_step, cell_h_px);
        if finished && self.finalize_smooth_wheel_boundary_snap(&tab_id, cell_h_px) {
            changed = true;
        }
        if !changed
            && let Some(replica) = self.replicas.get_mut(&tab_id)
            && replica.scroll_offset_px == 0.0
        {
            // At a hard boundary: do not keep spinning the easing timer.
            replica.smooth_scroll_target_rem_px = 0.0;
            replica.smooth_scroll_last_tick = None;
        }
        changed
    }

    /// Idempotently advances any active discrete-wheel smooth-scroll easing against `now`.
    /// Safe to invoke at both `make_render_key_at` and `prepare_scene_at` with the same `now`.
    pub fn tick_smooth_scroll_at(&mut self, now: Instant) -> bool {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let step_info = {
            let Some(replica) = self.replicas.get_mut(&tab_id) else {
                return false;
            };
            if !self.local_config.smooth_scroll
                || replica.vt.terminal().is_alt_screen()
                || replica.vt.terminal().is_mouse_tracking_enabled()
            {
                let cleared = replica.clear_smooth_scroll();
                if cleared {
                    self.mark_dirty();
                }
                return cleared;
            }
            let rem = replica.smooth_scroll_target_rem_px;
            if rem.abs() < 0.01 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
                return false;
            }
            let Some(last_tick) = replica.smooth_scroll_last_tick else {
                replica.smooth_scroll_last_tick = Some(now);
                return false;
            };
            let dt_ms = now.saturating_duration_since(last_tick).as_secs_f32() * 1000.0;
            if dt_ms <= 0.0 {
                return false;
            }
            replica.smooth_scroll_last_tick = Some(now);
            let frac = 1.0 - (-dt_ms / SMOOTH_SCROLL_EASE_HALF_LIFE_MS).exp();
            let raw_step = if rem.abs() <= 0.5 {
                rem
            } else {
                rem * frac.clamp(0.12, 1.0)
            };
            let (step, next_rem) = if (rem - raw_step).abs() < 0.5 {
                (rem, 0.0)
            } else {
                (raw_step, rem - raw_step)
            };
            if next_rem == 0.0 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
            } else {
                replica.smooth_scroll_target_rem_px = next_rem;
            }
            Some((step, replica.smooth_scroll_cell_h_px.max(1.0), next_rem == 0.0))
        };

        let Some((step, cell_h_px, finished)) = step_info else {
            return false;
        };
        let mut changed = self.on_scroll_px(step, cell_h_px);
        if finished && self.finalize_smooth_wheel_boundary_snap(&tab_id, cell_h_px) {
            changed = true;
        }
        if !changed
            && let Some(replica) = self.replicas.get_mut(&tab_id)
            && replica.scroll_offset_px == 0.0
        {
            replica.smooth_scroll_target_rem_px = 0.0;
            replica.smooth_scroll_last_tick = None;
        }
        changed
    }

}
