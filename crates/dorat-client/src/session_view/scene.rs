use std::sync::Arc;
use std::time::Instant;

use dorat_core::config::CursorBlinkMode;
use dorat_core::grid::{
    MIN_COLS, MIN_ROWS, ViewportTransform, compute_desktop_target_grid, compute_viewport_transform,
};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::workspace::TabMeta;
use dorat_vt::RenderFrame;

use super::{
    ChromeLayoutCacheKey, ClientViewError, SYNC_OUTPUT_MAX_HOLD, SyncOutputHold,
    WindowSessionView,
};
use crate::chrome::{
    ChromeLayout, ChromeViewState, EXIT_BANNER_HEIGHT, PlatformChrome, PopoverKind,
    SearchBarChrome, TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT,
    TopBarMetrics, ViewportGeometry,
};
use crate::modals::{ActiveModal, confirm_quit_remaining_secs};
use crate::render_scene::{
    SceneFrame, SceneRenderOpts, build_scene_with_opts, cursor_alpha_at,
    effective_cursor_step_ms, tab_status_anim_frame_at_elapsed_scaled,
    tab_status_anim_step_ms_scaled,
};

impl WindowSessionView {
    #[inline]
    pub(super) fn status_anim_elapsed_ms_at(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.anim_epoch)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    /// Returns the demand-only animation interval (ms) for tabs visible in the currently
    /// viewed workspace, scaled by the active [`PowerTier`].
    pub fn active_animation_interval_ms(&self) -> Option<u64> {
        let scale = self.power_tier.targets().status_anim_scale;
        let renaming_id = self.overlays.inline_tab_rename().map(|r| r.tab_id.as_str());
        let mut min_step: Option<u64> = None;
        for tab in self.viewed_workspace_tab_metas() {
            if renaming_id == Some(tab.id.as_str()) {
                continue;
            }
            if let Some(icon) =
                dorat_core::workspace::TabStatusIcon::resolve(tab.agent_status, &tab.runtime_status)
                && let Some(step) = tab_status_anim_step_ms_scaled(icon, scale)
            {
                min_step = Some(match min_step {
                    Some(cur) => cur.min(step),
                    None => step,
                });
            }
        }
        min_step
    }

    /// Returns `true` when cursor blink/breathing timers and alpha modulation are actively
    /// required (focused window, blink enabled, no open modal/popover/context-menu/inline-rename,
    /// active tab has visible DECTCEM cursor on the active viewport).
    pub(super) fn cursor_blink_active(&self) -> bool {
        if self.local_config.cursor_blink == CursorBlinkMode::Off
            || !self.focused
            || self.overlays.modal().is_open()
            || self.overlays.popover() != PopoverKind::None
            || self.overlays.context_menu().is_some()
            || self.overlays.inline_tab_rename().is_some()
        {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get(tab_id) else {
            return false;
        };
        let term = replica.vt.terminal();
        term.is_mode_enabled(25, false) && term.is_viewport_active()
    }

    pub(super) fn effective_cursor_alpha_at(&self, now: Instant) -> f32 {
        if !self.focused || !self.cursor_blink_active() {
            return 1.0;
        }
        let elapsed_ms = now
            .saturating_duration_since(self.cursor_blink_epoch)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        cursor_alpha_at(self.local_config.cursor_blink, self.power_tier, elapsed_ms)
    }


    /// Returns milliseconds remaining until the next active modal countdown or `+` long-press
    /// threshold tick at `now`, independent of tab animations.
    pub fn next_modal_timer_delay_ms_at(&self, now: Instant) -> Option<u64> {
        let quit_delay = match *self.overlays.modal() {
            ActiveModal::ConfirmQuit { deadline, .. } => {
                let rem_ms = deadline.saturating_duration_since(now).as_millis() as u64;
                if rem_ms == 0 {
                    Some(1)
                } else {
                    let to_tick = ((rem_ms - 1) % 1000) + 1;
                    Some(to_tick.saturating_add(1).min(rem_ms.saturating_add(1)))
                }
            }
            _ => None,
        };
        let press_delay = self
            .overlays
            .new_tab_press()
            .filter(|p| !p.triggered_long_press)
            .map(|p| {
                let rem_ms = p.deadline.saturating_duration_since(now).as_millis() as u64;
                rem_ms.saturating_add(1).max(1)
            });
        let toast_delay = self.reload_toast.as_ref().map(|t| {
            let rem_ms = t.deadline.saturating_duration_since(now).as_millis() as u64;
            rem_ms.saturating_add(1).max(1)
        });
        let search_delay = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .and_then(|r| r.overlay.search.dirty_after)
            .map(|d| {
                let rem_ms = d.saturating_duration_since(now).as_millis() as u64;
                rem_ms.saturating_add(1).max(1)
            });
        [quit_delay, press_delay, toast_delay, search_delay]
            .into_iter()
            .flatten()
            .min()
    }

    /// Returns milliseconds remaining until the next animation frame boundary, cursor blink/
    /// breathing tick, smooth scroll step, or active modal/long-press timer (+1ms guard),
    /// or `None` when completely idle (zero idle timers).
    pub fn next_animation_delay_ms_at(&self, now: Instant) -> Option<u64> {
        let mut best: Option<u64> = self.active_animation_interval_ms().map(|step_ms| {
            let elapsed_ms = self.status_anim_elapsed_ms_at(now);
            let remaining = step_ms - (elapsed_ms % step_ms);
            remaining.saturating_add(1).clamp(1, step_ms)
        });
        let merge_min = |best: &mut Option<u64>, cand: Option<u64>| {
            if let Some(c) = cand {
                *best = Some(match *best {
                    Some(cur) => cur.min(c),
                    None => c,
                });
            }
        };
        merge_min(&mut best, self.next_modal_timer_delay_ms_at(now));

        if self.cursor_blink_active()
            && let Some(step_ms) =
                effective_cursor_step_ms(self.local_config.cursor_blink, self.power_tier)
        {
            let elapsed_ms = now
                .saturating_duration_since(self.cursor_blink_epoch)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            let remaining = step_ms - (elapsed_ms % step_ms);
            merge_min(&mut best, Some(remaining.saturating_add(1).clamp(1, step_ms)));
        }

        if self.has_active_smooth_scroll() {
            merge_min(&mut best, Some(self.power_tier.targets().smooth_scroll_frame_ms));
        }

        best
    }

    pub fn next_animation_delay_ms(&self) -> Option<u64> {
        self.next_animation_delay_ms_at(Instant::now())
    }

    /// Computes a deterministic signature of currently visible tabs' `(status, frame_index)`,
    /// any live modal countdown, and active cursor blink/breathing phase at `now`.
    /// Always returns `0` when completely idle.
    pub fn status_anim_signature_at(&self, now: Instant) -> u64 {
        let scale = self.power_tier.targets().status_anim_scale;
        let renaming_id = self.overlays.inline_tab_rename().map(|r| r.tab_id.as_str());
        let elapsed_ms = self.status_anim_elapsed_ms_at(now);
        let mut has_any = false;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for (idx, tab) in self.viewed_workspace_tab_metas().enumerate() {
            if renaming_id == Some(tab.id.as_str()) {
                continue;
            }
            if let Some(icon) =
                dorat_core::workspace::TabStatusIcon::resolve(tab.agent_status, &tab.runtime_status)
                && tab_status_anim_step_ms_scaled(icon, scale).is_some()
                && let Some(frame_idx) =
                    tab_status_anim_frame_at_elapsed_scaled(icon, elapsed_ms, scale)
            {
                has_any = true;
                for b in (idx as u32).to_le_bytes() {
                    hash ^= u64::from(b);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
                hash ^= u64::from(frame_idx);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        if let ActiveModal::ConfirmQuit { deadline, .. } = *self.overlays.modal() {
            has_any = true;
            let rem = confirm_quit_remaining_secs(deadline, now);
            hash ^= 0xA5_u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            hash ^= u64::from(rem);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if self.cursor_blink_active() {
            has_any = true;
            let alpha_q = (self.effective_cursor_alpha_at(now) * 1000.0).round() as u16;
            hash ^= 0xC3_u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            for b in alpha_q.to_le_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        if !has_any {
            0
        } else if hash == 0 {
            1
        } else {
            hash
        }
    }

    pub fn status_anim_signature(&self) -> u64 {
        self.status_anim_signature_at(Instant::now())
    }

    // --- Track 1: `+` Long-Press & SSH Popover State Machine ---


    pub(super) fn active_terminal_sync_output_enabled(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| r.vt.terminal().is_synchronized_output_enabled())
    }

    pub(super) fn refresh_active_sync_hold(&mut self, now: Instant) {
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

    pub fn viewport_geometry(&self) -> Option<ViewportGeometry> {
        self.viewport_geometry
    }

    pub fn set_viewport_geometry(&mut self, geometry: ViewportGeometry) {
        self.viewport_geometry = Some(geometry);
    }

    pub(super) fn effective_geometry_scale(&self) -> f32 {
        self.viewport_geometry
            .map(|g| g.dpi_scale)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0)
    }

    pub(super) fn geometry_from_viewport_px(
        &self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> ViewportGeometry {
        let scale = self.effective_geometry_scale();
        let bar_h = if self.metrics.height_pt.is_finite() {
            self.metrics.height_pt.max(24.0)
        } else {
            TopBarMetrics::default().height_pt
        };
        let banner_h = if self.active_tab_has_exit_banner() {
            if self.metrics.exit_banner_h_pt.is_finite() {
                self.metrics.exit_banner_h_pt.max(EXIT_BANNER_HEIGHT)
            } else {
                EXIT_BANNER_HEIGHT
            }
        } else {
            0.0
        };
        ViewportGeometry {
            window_size_pt: (
                view_px.0 / scale + TERMINAL_SIDE_PADDING_PT * 2.0,
                view_px.1 / scale
                    + bar_h
                    + banner_h
                    + TERMINAL_TOP_PADDING_PT
                    + TERMINAL_BOTTOM_PADDING_PT,
            ),
            cell_size_pt: (cell_px.0 / scale, cell_px.1 / scale),
            dpi_scale: scale,
        }
    }

    pub(crate) fn fallback_cell_px(&self) -> (u32, u32) {
        match self.viewport_geometry {
            Some(g) => {
                let scale = if g.dpi_scale.is_finite() && g.dpi_scale > 0.0 {
                    g.dpi_scale
                } else {
                    1.0
                };
                (
                    (g.cell_size_pt.0 * scale).round().max(1.0) as u32,
                    (g.cell_size_pt.1 * scale).round().max(1.0) as u32,
                )
            }
            None => (8, 16),
        }
    }

    pub(crate) fn compute_grid_for_banner(&self, has_exit_banner: bool) -> (u16, u16, u32, u32) {
        match self.viewport_geometry {
            Some(geom) => {
                let scale = if geom.dpi_scale.is_finite() && geom.dpi_scale > 0.0 {
                    geom.dpi_scale
                } else {
                    1.0
                };
                let (cols, rows) = geom.desktop_grid_size(self.metrics, has_exit_banner);
                let cw = (geom.cell_size_pt.0 * scale).round().max(1.0) as u32;
                let ch = (geom.cell_size_pt.1 * scale).round().max(1.0) as u32;
                (cols, rows, cw, ch)
            }
            None => {
                let target = compute_desktop_target_grid(1024.0, 720.0, 8.0, 16.0);
                (target.cols, target.rows, 8, 16)
            }
        }
    }

    pub(crate) fn modal_scroll_center_pt(&self) -> (f32, f32) {
        let (w, h) = self
            .viewport_geometry
            .map(|g| g.window_size_pt)
            .unwrap_or(self.last_win_size);
        (w * 0.5, h * 0.5)
    }

    pub fn last_viewport_metrics(&self) -> ((f32, f32), (f32, f32)) {
        match self.viewport_geometry {
            Some(geom) => {
                let scale = if geom.dpi_scale.is_finite() && geom.dpi_scale > 0.0 {
                    geom.dpi_scale
                } else {
                    1.0
                };
                let vp_pt =
                    geom.terminal_viewport_pt(self.metrics, self.active_tab_has_exit_banner());
                (
                    (vp_pt.0 * scale, vp_pt.1 * scale),
                    (geom.cell_size_pt.0 * scale, geom.cell_size_pt.1 * scale),
                )
            }
            None => ((1024.0, 720.0), (8.0, 16.0)),
        }
    }

    pub fn set_viewport_metrics(&mut self, view_px: (f32, f32), cell_px: (f32, f32)) {
        self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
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

    pub(crate) fn chrome_layout_size(&self) -> (PlatformChrome, f32, f32) {
        let platform = if self.is_macos {
            PlatformChrome::MacOs
        } else {
            PlatformChrome::Windows
        };
        let (win_w, win_h) = self
            .viewport_geometry
            .map(|g| g.window_size_pt)
            .unwrap_or(self.last_win_size);
        (platform, win_w, win_h)
    }

    pub(crate) fn ensure_chrome_layout(
        &mut self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
    ) -> &ChromeLayout {
        let key = ChromeLayoutCacheKey {
            platform,
            dirty_gen: self.dirty_gen,
            viewport_w_bits: win_w.to_bits(),
            viewport_h_bits: win_h.to_bits(),
            ui_cell_w_bits: self.ui_cell_w.to_bits(),
            ui_cell_h_bits: self.ui_cell_h.to_bits(),
        };
        let hit = self
            .cached_chrome_layout
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key);
        if !hit {
            let mut state = self.chrome_view_state();
            state.is_macos = platform == PlatformChrome::MacOs;
            let layout = ChromeLayout::compute(platform, win_w, win_h, &state);
            self.last_terminal_viewport_origin =
                (layout.terminal_viewport.x, layout.terminal_viewport.y);
            self.cached_chrome_layout = Some((key, layout));
        }
        &self.cached_chrome_layout.as_ref().expect("populated").1
    }

    pub(crate) fn chrome_view_state(&self) -> ChromeViewState {
        let remote_password_configured =
            self.local_config.remote.password.chars().count() >= MIN_REMOTE_PASSWORD_LEN;
        ChromeViewState {
            workspaces: self.workspaces.clone(),
            active_workspace_id: self.viewed_workspace_id.clone(),
            tabs: self.viewed_workspace_tabs(),
            active_tab_id: self.viewed_tab_id.clone(),
            popover: self.overlays.popover(),
            active_modal: self.overlays.modal().clone(),
            inline_tab_rename: self.overlays.inline_tab_rename().cloned(),
            context_menu: self.overlays.context_menu().cloned(),
            hovered_url_spans: self
                .hovered_url
                .as_ref()
                .map(|m| m.segments.clone())
                .unwrap_or_default(),
            hovered_url_clickable: self.hovered_url_clickable,
            power_tier: self.power_tier,
            ssh_popover_selected_index: self.overlays.ssh_popover_selected_index(),
            ssh_popover_scroll_offset: self.overlays.ssh_popover_scroll_offset(),
            config: self.effective_config(),
            history_dir_display: self.effective_history_dir_display().to_string(),
            is_macos: self.is_macos,
            is_remote: self.is_remote,
            remote_host_label: self.remote_host_label.clone(),
            remote_listening: self.remote_listening.clone(),
            remote_tunnel: self.remote_tunnel.clone(),
            remote_tunnel_logs: self.remote_tunnel_logs.clone(),
            remote_enabled: self.local_config.remote.enabled,
            remote_password_configured,
            connected_clients: self.connected_clients,
            version_skew_notice: self.version_skew_notice,
            conpty_fallback: self.conpty_fallback,
            history_encryption_paused: self.history_encryption_paused,
            theme_name: self.resolved_theme.name.clone(),
            available_themes: self.available_themes.clone(),
            font_family: self.local_config.font_family.clone(),
            font_size: self.local_config.font_size,
            opacity: self.local_config.opacity,
            pending_delete_workspace: self
                .overlays
                .pending_delete_workspace()
                .map(str::to_string),
            icon_picker_workspace: self.overlays.icon_picker_workspace().map(str::to_string),
            pending_stop_server_confirm: self.overlays.pending_stop_server_confirm(),
            status_message: self.status_message.clone(),
            search_bar: if self.search.visible {
                let search = self
                    .viewed_tab_id
                    .as_deref()
                    .and_then(|id| self.replicas.get(id))
                    .map(|r| &r.overlay.search);
                let has_error = search.is_some_and(|s| s.error.is_some());
                let count_label = if has_error {
                    "0/0".to_string()
                } else if let Some(s) = search
                    && let Some(idx) = s.current_idx
                {
                    format!("{}/{}", idx + 1, s.matches.len())
                } else {
                    "0/0".to_string()
                };
                Some(SearchBarChrome {
                    field: self.search.field.clone(),
                    focused: self.search.focused,
                    case_sensitive: self.search.case_sensitive,
                    regex_mode: self.search.regex_mode,
                    count_label,
                    has_error,
                })
            } else {
                None
            },
            hovered_target: self.hovered_target.clone(),
            metrics: self.metrics,
            ui_cell_w: Some(self.ui_cell_w),
            ui_cell_h: Some(self.ui_cell_h),
            ui_font_metrics: Some(Arc::clone(&self.ui_font_metrics)),
            initial_sync_complete: self.first_snapshot_applied,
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
        self.build_scene_at(platform, win_w, win_h, cell_w, cell_h, preedit, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::build_scene`] sampling tab agent status animation
    /// frames at `now` with default `1.0` backing scale.
    #[allow(clippy::too_many_arguments)]
    pub fn build_scene_at(
        &mut self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
        now: Instant,
    ) -> Result<SceneFrame, ClientViewError> {
        self.build_scene_at_scaled(platform, win_w, win_h, 1.0, cell_w, cell_h, preedit, now)
    }

    /// Deterministic-clock, DPI-aware variant of [`Self::build_scene`] propagating `dpi_scale`
    /// and `local_config.minimum_contrast` into [`build_scene_with_opts`].
    #[allow(clippy::too_many_arguments)]
    pub fn build_scene_at_scaled(
        &mut self,
        platform: PlatformChrome,
        win_w: f32,
        win_h: f32,
        dpi_scale: f32,
        cell_w: f32,
        cell_h: f32,
        preedit: Option<&str>,
        now: Instant,
    ) -> Result<SceneFrame, ClientViewError> {
        self.last_win_size = (win_w, win_h);
        let preedit_for_terminal =
            preedit.is_some_and(|p| !p.is_empty()) && !self.is_blocking_terminal_input();
        self.set_terminal_ime_active(preedit_for_terminal);
        let chrome = self.ensure_chrome_layout(platform, win_w, win_h).clone();

        enum ActiveRenderFrame<'a> {
            Borrowed(&'a RenderFrame),
            Owned(RenderFrame),
        }
        impl ActiveRenderFrame<'_> {
            fn as_frame(&self) -> &RenderFrame {
                match self {
                    Self::Borrowed(f) => f,
                    Self::Owned(f) => f,
                }
            }
        }

        let elapsed_ms = self.status_anim_elapsed_ms_at(now);
        let cursor_alpha = self.effective_cursor_alpha_at(now);
        let raw_scroll_offset_px = self.active_scroll_offset_px();
        let status_anim_scale = self.power_tier.targets().status_anim_scale;
        let selection_mode_cursor = self.selection_mode_cursor_viewport();
        let selection_mode_active = self.is_selection_mode_active();
        let search_highlights = self.visible_search_highlights();
        let allow_echo =
            self.is_remote && self.local_config.remote.local_echo && !self.terminal_ime_active;
        // Audit P3-03: borrow cached `RenderFrame` directly when local echo has no active overlay
        // to apply, eliminating full-grid deep clones on breathing-cursor & smooth-scroll frames.
        let active_frame = if let Some(tid) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tid)
        {
            let needs_echo_clone = allow_echo
                && replica.viewport_scroll_offset == 0
                && replica.local_echo.has_pending()
                && !replica.vt.terminal().is_alt_screen();
            if needs_echo_clone {
                let mut frame = replica.render_frame()?.clone();
                replica.local_echo.apply_to_render_frame(&mut frame);
                Some(ActiveRenderFrame::Owned(frame))
            } else {
                Some(ActiveRenderFrame::Borrowed(replica.render_frame()?))
            }
        } else {
            None
        };
        // Never shift the terminal grid into an unpopulated overscan strip (prevents top/bottom
        // blank gaps if scrollback shrank or viewport snapped to active between scroll events).
        let scroll_offset_px = match active_frame.as_ref().map(ActiveRenderFrame::as_frame) {
            Some(frame) => {
                if (raw_scroll_offset_px > 0.0 && frame.overscan_above.is_none())
                    || (raw_scroll_offset_px < 0.0 && frame.overscan_below.is_none())
                {
                    0.0
                } else {
                    raw_scroll_offset_px
                }
            }
            None => 0.0,
        };

        let scene = build_scene_with_opts(
            active_frame.as_ref().map(ActiveRenderFrame::as_frame),
            chrome,
            &self.resolved_theme,
            &self.chrome_palette,
            cell_w,
            cell_h,
            self.local_config.opacity,
            self.focused,
            preedit,
            elapsed_ms,
            SceneRenderOpts {
                backing_scale: dpi_scale,
                minimum_contrast: self.local_config.minimum_contrast,
                ui_cell_w: self.ui_cell_w,
                ui_cell_h: self.ui_cell_h,
                ui_font_size: self.local_config.ui_font_size,
                ui_font_metrics: Some(Arc::clone(&self.ui_font_metrics)),
                cursor_alpha,
                scroll_offset_px,
                status_anim_scale,
                reload_toast: self
                    .reload_toast
                    .as_ref()
                    .map(|t| (t.message.clone(), t.is_error)),
                selection_mode_cursor,
                selection_mode_active,
                search_highlights,
            },
        );
        self.last_snapped_grid = Some(scene.terminal_snapped_grid);
        Ok(scene)
    }

    /// Returns a cloned `RenderFrame` for the active tab (useful in unit tests), including any
    /// active Confirm-First local echo overlay when enabled for a remote session.
    pub fn active_render_frame(&mut self) -> Result<Option<RenderFrame>, ClientViewError> {
        let Some(tid) = self.viewed_tab_id.clone() else {
            return Ok(None);
        };
        let allow_echo =
            self.is_remote && self.local_config.remote.local_echo && !self.terminal_ime_active;
        let Some(replica) = self.replicas.get_mut(&tid) else {
            return Ok(None);
        };
        let mut frame = replica.render_frame()?.clone();
        if allow_echo
            && replica.viewport_scroll_offset == 0
            && !replica.vt.terminal().is_alt_screen()
        {
            replica.local_echo.apply_to_render_frame(&mut frame);
        }
        Ok(Some(frame))
    }
}
