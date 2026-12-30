//! Windows window lifecycle, remote/local switch, timers, power, renderer, and host effects.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use dorat_client::{
    ClientRuntime, Endpoint, PlatformChrome, SceneFrame, TopBarMetrics, ViewportGeometry,
};
use dorat_core::config::PowerSavingMode;
use dorat_core::history_format::{WindowGeometry, save_window_geometry};
use dorat_core::power::PowerTier;
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::theme::resolve_theme_spec;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::DragAcceptFiles;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, IsIconic,
    IsWindowVisible, IsZoomed, KillTimer, PostMessageW, SW_MINIMIZE, SWP_FRAMECHANGED, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetTimer, SetWindowLongPtrW, SetWindowPlacement,
    SetWindowPos, ShowWindow, WM_CLOSE, WINDOWPLACEMENT, WS_MAXIMIZE, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::BOOL;
use crate::coordinator::{
    FontWorkOutcome, FontWorkPlan, FrameInput, FramePlan, HostEffect, HostEffects,
    LocalEndpointPort, LocalSwitchOutcome, PresentOutcome as CoordPresentOutcome, SceneProbe,
    ThreadedLocalEndpointAdapter, TimerKind, TimerPlan, finish_local_switch,
};
use crate::window_state::open_external_url;
use crate::windows::d3d11::{D3d11Renderer, PresentOutcome};
use crate::windows::font::{enumerate_all_fonts, enumerate_monospace_fonts};
use crate::windows::{notifications, power};
use crate::{GuiEndpoint, GuiError};

use super::dialogs::{
    apply_win_paste_clipboard, extend_dwm_frame_top_1px, open_path_in_shell, system_bell,
    write_clipboard_text,
};
use super::{
    ACTIVE_WINDOWS, OCCLUSION_POLL_MS, SAVE_GEOMETRY_DEBOUNCE_MS, TIMER_FRAME_PACE,
    TIMER_OCCLUSION, TIMER_POWER_DEBOUNCE, TIMER_SAVE_GEOMETRY, TIMER_STATUS_ANIM, TIMER_SYNC_HOLD,
    TIMER_WAKE_RETRY, WAKE_RETRY_MS, WM_LOCAL_SWITCH_DONE, WM_WAKE, WindowState,
    apply_client_cursor, build_client_endpoint, close_all_windows, enforce_min_window_size_if_needed,
    focus_window, sync_window_taskbar_icon, with_state_mut, with_state_ref,
};

pub(super) fn apply_switch_to_remote(hwnd: HWND, url: NormalizedRemoteUrl, password: String) {
    let runtime = unsafe {
        with_state_mut(hwnd, |state| {
            let _ = state.coord.begin_remote_switch();
            state.opts.endpoint = GuiEndpoint::from(Endpoint::Remote {
                url: url.clone(),
                password: password.clone(),
            });
            state.runtime.clone()
        })
        .flatten()
    };
    if let Some(rt) = runtime {
        rt.switch_to_remote(url, password);
    }
    sync_window_taskbar_icon(hwnd);
}

fn apply_switch_to_local(hwnd: HWND, switch_seq: u64) {
    let info = unsafe {
        with_state_ref(hwnd, |state| {
            Some((
                state.runtime.clone()?,
                state.opts.ensure_local_server.clone(),
                state.opts.state_dir.clone(),
                Arc::clone(&state.alive),
                Arc::clone(&state.local_switch_results),
            ))
        })
        .flatten()
    };
    let Some((runtime, starter, state_dir, alive, results)) = info else {
        return;
    };

    let hwnd_raw = hwnd.0 as usize;
    let adapter = ThreadedLocalEndpointAdapter::new(starter);
    let spawn_res = adapter.start_local(
        switch_seq,
        state_dir,
        Box::new(move |done_seq, result| {
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            results
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((done_seq, result));
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut c_void)),
                    WM_LOCAL_SWITCH_DONE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }),
    );
    if let Err(detail) = spawn_res {
        let outcome = unsafe {
            with_state_mut(hwnd, |state| {
                state
                    .coord
                    .complete_local_switch(switch_seq, Err(detail.clone()))
            })
        };
        if let Some(outcome) = outcome {
            let _ = finish_local_switch(&runtime, outcome);
        }
    }
}

pub(super) fn dispatch_local_switch_done(hwnd: HWND) {
    let completed = unsafe {
        with_state_mut(hwnd, |state| {
            let mut guard = state
                .local_switch_results
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        })
        .unwrap_or_default()
    };

    for (done_seq, result) in completed {
        let next = unsafe {
            with_state_mut(hwnd, |state| {
                let outcome = state.coord.complete_local_switch(done_seq, result);
                match &outcome {
                    LocalSwitchOutcome::ApplyLocal { endpoint, .. } => {
                        if matches!(endpoint, Endpoint::Local { .. }) {
                            state.opts.endpoint = GuiEndpoint::from(endpoint.clone());
                        }
                        state.runtime.clone().map(|rt| (rt, outcome))
                    }
                    LocalSwitchOutcome::Failed(_) => {
                        state.runtime.clone().map(|rt| (rt, outcome))
                    }
                    LocalSwitchOutcome::Ignored => None,
                }
            })
            .flatten()
        };
        let Some((rt, outcome)) = next else {
            continue;
        };
        if let Some(effects) = finish_local_switch(&rt, outcome) {
            apply_host_effects_at_depth_0(hwnd, effects);
            let render_effects = unsafe {
                with_state_mut(hwnd, |state| state.render_if_needed(true)).unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, render_effects);
        }
    }
}

impl WindowState {
    pub(super) fn sync_ui_font_metrics_to_runtime(&self) {
        if let (Some(renderer), Some(rt)) = (&self.renderer, &self.runtime) {
            rt.set_ui_font_metrics_table(renderer.ui_font_advance_metrics());
        }
    }

    pub(super) fn capture_current_geometry(&mut self) -> Option<WindowGeometry> {
        if !self.geometry_ready {
            return None;
        }
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        if self.fullscreen_placement.is_none() && !is_maximized && !self.minimized {
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
                let w = f64::from(rc.right - rc.left);
                let h = f64::from(rc.bottom - rc.top);
                let x = f64::from(rc.left);
                let y = f64::from(rc.top);
                if w > 0.0 && h > 0.0 && x > -30_000.0 && y > -30_000.0 {
                    self.last_normal_rect = Some((x, y, w, h));
                }
            }
        }
        let (x, y, width, height) = self.last_normal_rect?;
        Some(WindowGeometry {
            x,
            y,
            width,
            height,
            maximized: is_maximized,
            screen_hint: None,
        })
    }

    pub(super) fn schedule_geometry_save(&mut self) {
        if !self.geometry_ready {
            return;
        }
        let _ = self.capture_current_geometry();
        self.geometry_save_dirty = true;
        unsafe {
            let _ = SetTimer(
                Some(self.hwnd),
                TIMER_SAVE_GEOMETRY,
                SAVE_GEOMETRY_DEBOUNCE_MS,
                None,
            );
        }
    }

    pub(super) fn flush_geometry_save(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_SAVE_GEOMETRY);
        }
        self.geometry_save_dirty = false;
        let Some(geom) = self.capture_current_geometry() else {
            return;
        };
        let path = self.opts.history_dir.join("window.json");
        if let Err(err) = save_window_geometry(&path, &geom) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to save window.json"
            );
        }
    }

    pub(super) fn initialize_after_create(&mut self, hwnd: HWND) -> Result<HostEffects, GuiError> {
        self.hwnd = hwnd;
        self.refresh_dpi_and_client_rect();

        // Extend 1px DWM frame into client area for native shadow & minimal fused top border.
        extend_dwm_frame_top_1px(hwnd);
        self.apply_dwm_dark_mode();
        // Enable native OS file drag-and-drop (Track 3: WM_DROPFILES).
        unsafe {
            DragAcceptFiles(hwnd, true);
        }

        // Start IPC connection & StateSnapshot sync in parallel with D3D11/DirectWrite init so
        // the very first rendered frame already has workspaces and tabs loaded.
        let (endpoint, client_kind) = build_client_endpoint(&self.opts.endpoint);
        let wake_hwnd_raw = hwnd.0 as isize;
        let wake_pending = Arc::clone(&self.wake_pending);
        let alive = Arc::clone(&self.alive);
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            if !wake_pending.swap(true, Ordering::SeqCst) {
                let target = HWND(wake_hwnd_raw as *mut c_void);
                let res = unsafe { PostMessageW(Some(target), WM_WAKE, WPARAM(0), LPARAM(0)) };
                if res.is_err() {
                    // Never allow `wake_pending` to lock permanently `true` if the Win32 queue
                    // rejects `PostMessageW`; immediately clear and arm a 16ms retry timer.
                    wake_pending.store(false, Ordering::SeqCst);
                    if alive.load(Ordering::SeqCst) {
                        unsafe {
                            let _ = SetTimer(Some(target), TIMER_WAKE_RETRY, WAKE_RETRY_MS, None);
                        }
                    }
                }
            }
        });

        let runtime = Arc::new(
            ClientRuntime::spawn_with_state_dir(
                endpoint,
                client_kind,
                self.opts.config_path.clone(),
                self.opts.state_dir.clone(),
                self.coord.config().clone(),
                waker,
            )
            .map_err(|e| GuiError::Client(e.to_string()))?,
        );

        let renderer = D3d11Renderer::new_with_ui_font(
            hwnd,
            self.phys_w,
            self.phys_h,
            self.dpi_scale,
            &self.coord.config().font_family,
            self.coord.config().font_size,
            &self.coord.config().ui_font_family,
            self.coord.config().ui_font_size,
        )?;
        let initial_metrics = renderer.font_metrics();
        let ui_m = renderer.ui_font_advance_metrics();
        self.coord
            .set_committed_cell_pt((initial_metrics.cell_w_dip, initial_metrics.cell_h_dip));
        self.renderer = Some(renderer);

        runtime.set_ui_font_metrics_table(ui_m);
        runtime.set_viewport_geometry(self.viewport_geometry());
        let (view_px, cell_px) = self.terminal_metrics_px();
        runtime.on_window_resize(view_px, cell_px);
        self.runtime = Some(runtime);
        self.reconcile_power_immediate();

        self.coord.mark_needs_surface_repaint();
        Ok(self.render_if_needed(true))
    }

    pub(super) fn refresh_dpi_and_client_rect(&mut self) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        self.dpi = if dpi > 0 { dpi } else { 96 };
        self.dpi_scale = (self.dpi as f32 / 96.0).max(0.5);

        let mut rc = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rc) }.is_ok() {
            self.phys_w = (rc.right - rc.left).max(1) as u32;
            self.phys_h = (rc.bottom - rc.top).max(1) as u32;
        }
    }

    pub(super) fn win_size_dip(&self) -> (f32, f32) {
        (
            (self.phys_w as f32 / self.dpi_scale).max(1.0),
            (self.phys_h as f32 / self.dpi_scale).max(1.0),
        )
    }

    pub(super) fn cell_size_dip(&self) -> (f32, f32) {
        self.renderer
            .as_ref()
            .map(|r| {
                let m = r.font_metrics();
                (m.cell_w_dip, m.cell_h_dip)
            })
            .unwrap_or((8.0, 16.0))
    }

    fn has_exit_banner(&self) -> bool {
        self.runtime.as_ref().map_or(
            self.last_chrome.exit_banner.is_some(),
            |rt| rt.active_tab_has_exit_banner(),
        )
    }

    /// Computes the exact minimum physical window track size `(width_px, height_px)` enforcing
    /// `80×25` unscaled desktop terminal cells plus chrome, padding, and optional exit banner.
    pub(super) fn min_track_size_px(&self) -> (i32, i32) {
        self.coord
            .min_window_size(self.has_exit_banner())
            .to_win32_min_track_px(self.dpi_scale)
    }

    pub(super) fn viewport_geometry(&self) -> ViewportGeometry {
        self.coord
            .viewport_geometry(self.win_size_dip(), self.cell_size_dip(), self.dpi_scale)
    }

    pub(super) fn sync_viewport_geometry(&self) {
        if let Some(rt) = &self.runtime {
            rt.set_viewport_geometry(self.viewport_geometry());
        }
    }

    pub(super) fn terminal_metrics_px(&self) -> ((f32, f32), (f32, f32)) {
        let geom = self.viewport_geometry();
        let topbar = TopBarMetrics::for_ui_font_size(self.coord.config().ui_font_size, false);
        let (term_w_dip, term_h_dip) = geom.terminal_viewport_pt(topbar, self.has_exit_banner());
        let view_w_px = (term_w_dip * self.dpi_scale).max(1.0);
        let view_h_px = (term_h_dip * self.dpi_scale).max(1.0);
        let (cell_w_px, cell_h_px) = self
            .renderer
            .as_ref()
            .map(|r| {
                let m = r.font_metrics();
                (m.cell_w_px, m.cell_h_px)
            })
            .unwrap_or((8.0 * self.dpi_scale, 16.0 * self.dpi_scale));
        ((view_w_px, view_h_px), (cell_w_px, cell_h_px))
    }

    fn apply_dwm_dark_mode(&self) {
        let is_dark = resolve_theme_spec(&self.coord.config().theme, true, &[]).is_dark();
        set_dwm_dark_mode(self.hwnd, is_dark);
    }

    fn arm_occlusion_timer(&mut self) {
        if !self.occlusion_timer_armed {
            let id = unsafe { SetTimer(Some(self.hwnd), TIMER_OCCLUSION, OCCLUSION_POLL_MS, None) };
            if id != 0 {
                self.occlusion_timer_armed = true;
            }
        }
    }

    fn disarm_occlusion_timer(&mut self) {
        if self.occlusion_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_OCCLUSION);
            }
            self.occlusion_timer_armed = false;
        }
    }

    fn arm_sync_hold_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 1000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_SYNC_HOLD, clamped, None) };
        if id != 0 {
            self.sync_hold_timer_armed = true;
        }
    }

    fn disarm_sync_hold_timer(&mut self) {
        if self.sync_hold_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_SYNC_HOLD);
            }
            self.sync_hold_timer_armed = false;
        }
    }

    fn arm_status_anim_timer(&mut self, interval_ms: u32) {
        let clamped = interval_ms.clamp(1, 1000);
        // P0-2: Unconditionally call `SetTimer` to re-anchor the single-shot wakeup interval so
        // typing (cursor_blink_epoch reset), `+` long-press, and smooth scroll never miss a beat.
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_STATUS_ANIM, clamped, None) };
        if id != 0 {
            self.status_anim_timer_armed = true;
        }
    }

    fn disarm_status_anim_timer(&mut self) {
        if self.status_anim_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_STATUS_ANIM);
            }
            self.status_anim_timer_armed = false;
        }
    }

    fn arm_power_debounce_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 5_000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_POWER_DEBOUNCE, clamped, None) };
        if id != 0 {
            self.power_debounce_timer_armed = true;
        }
    }

    fn disarm_power_debounce_timer(&mut self) {
        if self.power_debounce_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_POWER_DEBOUNCE);
            }
            self.power_debounce_timer_armed = false;
        }
    }

    fn arm_frame_pace_timer(&mut self, delay_ms: u32) {
        let clamped = delay_ms.clamp(1, 1000);
        let id = unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME_PACE, clamped, None) };
        if id != 0 {
            self.frame_pace_timer_armed = true;
        }
    }

    pub(super) fn disarm_frame_pace_timer(&mut self) {
        if self.frame_pace_timer_armed {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_FRAME_PACE);
            }
            self.frame_pace_timer_armed = false;
        }
    }

    fn apply_timer_plan(&mut self, timers: TimerPlan, now: Instant) {
        if timers.cancel_frame_pace {
            self.disarm_frame_pace_timer();
        }
        if let Some(timer) = timers.frame_pace {
            self.frame_pace_seq = timer.seq;
            let delay_ms = timer
                .deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 1000) as u32;
            self.arm_frame_pace_timer(delay_ms);
        }
        if let Some(deadline) = timers.sync_hold_deadline {
            let delay_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 1000) as u32;
            self.arm_sync_hold_timer(delay_ms);
        }
        if timers.cancel_status_anim {
            self.disarm_status_anim_timer();
        }
        if let Some(timer) = timers.status_anim {
            self.status_anim_seq = timer.seq;
            let delay_ms = timer
                .deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 1000) as u32;
            self.arm_status_anim_timer(delay_ms);
        }
        if let Some(arm) = timers.occlusion_poll {
            if arm {
                self.arm_occlusion_timer();
            } else {
                self.disarm_occlusion_timer();
            }
        }
    }

    fn is_window_hidden_or_iconic(&self) -> bool {
        if self.minimized || self.occlusion_timer_armed {
            return true;
        }
        if self.hwnd.0.is_null() {
            return false;
        }
        unsafe { IsIconic(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() }
    }

    fn effective_power_tier(&self) -> PowerTier {
        if self.coord.config().power_saving_mode == PowerSavingMode::Off {
            return PowerTier::Full;
        }
        if self.is_window_hidden_or_iconic() {
            return PowerTier::Saver;
        }
        self.power_policy.tier()
    }

    pub(super) fn sync_power_tier_to_runtime(&mut self) {
        let tier = self.effective_power_tier();
        if let Some(rt) = &self.runtime
            && rt.power_tier() != tier
        {
            rt.set_power_tier(tier);
        }
        if tier.targets().min_frame_interval_ms == 0 {
            self.disarm_frame_pace_timer();
        }
    }

    fn sync_power_debounce_timer(&mut self, deadline: Option<Instant>, now: Instant) {
        match deadline {
            Some(dl) => {
                let ms = dl
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, 5_000) as u32;
                self.arm_power_debounce_timer(ms);
            }
            None => self.disarm_power_debounce_timer(),
        }
    }

    pub(super) fn reconcile_power_immediate(&mut self) {
        let snap = power::read_system_power_snapshot();
        let _ = self.power_policy.apply_immediate(snap);
        self.disarm_power_debounce_timer();
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    pub(super) fn handle_power_status_change(&mut self) {
        let now = Instant::now();
        let snap = power::read_system_power_snapshot();
        let upd = self.power_policy.update_snapshot(snap, now);
        self.sync_power_debounce_timer(upd.debounce_deadline, now);
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    fn handle_power_debounce_timer(&mut self) {
        self.disarm_power_debounce_timer();
        let now = Instant::now();
        let upd = self.power_policy.flush_debounce(now);
        self.sync_power_debounce_timer(upd.debounce_deadline, now);
        self.sync_power_tier_to_runtime();
        self.sync_status_anim_timer();
    }

    pub(super) fn sync_status_anim_timer(&mut self) {
        let now = Instant::now();
        let anim = self
            .runtime
            .as_ref()
            .and_then(|rt| rt.next_animation_delay_ms_at(now));
        let modal = self
            .runtime
            .as_ref()
            .and_then(|rt| rt.next_modal_timer_delay_ms_at(now));
        let mut timers = TimerPlan::default();
        self.coord
            .reconcile_status_anim_timer(now, anim, modal, &mut timers);
        self.apply_timer_plan(timers, now);
    }

    pub(super) fn rebuild_renderer(&mut self) -> bool {
        // Release the existing DirectComposition target FIRST so `CreateTargetForHwnd` does not
        // fail with `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED`.
        self.renderer = None;
        self.refresh_dpi_and_client_rect();
        let font_family = self.coord.effective_font_family().to_string();
        let ui_font_family = self.coord.effective_ui_font_family().to_string();
        match D3d11Renderer::new_with_ui_font(
            self.hwnd,
            self.phys_w,
            self.phys_h,
            self.dpi_scale,
            &font_family,
            self.coord.config().font_size,
            &ui_font_family,
            self.coord.config().ui_font_size,
        ) {
            Ok(renderer) => {
                let ui_m = renderer.ui_font_advance_metrics();
                self.renderer = Some(renderer);
                if let Some(rt) = &self.runtime {
                    rt.set_ui_font_metrics_table(ui_m);
                }
                self.coord.mark_needs_surface_repaint();
                if self.coord.preview_font_family().is_some() {
                    self.coord.set_preview_resized_dirty(true);
                } else {
                    self.coord.set_committed_cell_pt(self.cell_size_dip());
                    self.sync_viewport_geometry();
                    let (view_px, cell_px) = self.terminal_metrics_px();
                    if let Some(rt) = &self.runtime {
                        rt.on_window_resize(view_px, cell_px);
                    }
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to rebuild D3D11 renderer");
                false
            }
        }
    }

    /// Split-phase non-destructive scene preparation & presentation via [`WindowCoordinator`].
    ///
    /// Returns deferred [`HostEffects`] (e.g. `ApplyMinWindowSize` / `SyncViewportResize` on exit
    /// banner appearance AND dismissal) to execute strictly after releasing the `RefCell` borrow.
    #[must_use]
    pub(super) fn render_if_needed(&mut self, force: bool) -> HostEffects {
        let visible = !self.minimized && !self.occlusion_timer_armed;
        self.coord.set_visible(visible);
        if self.minimized || (!force && self.occlusion_timer_armed) {
            if force {
                self.coord.mark_needs_surface_repaint();
            }
            self.disarm_frame_pace_timer();
            self.sync_status_anim_timer();
            return HostEffects::new();
        }

        let Some(rt) = self.runtime.clone() else {
            self.disarm_frame_pace_timer();
            self.disarm_status_anim_timer();
            return HostEffects::new();
        };

        // Allow forced repaint while occluded to probe D3D11 directly.
        if force && self.occlusion_timer_armed {
            self.coord.set_visible(true);
        }

        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let (cell_w_dip, cell_h_dip) = self.cell_size_dip();
        let preedit = self.ime_preedit.as_deref();
        let now = Instant::now();
        let render_key = rt.make_render_key_at(
            PlatformChrome::Windows,
            win_w_dip,
            win_h_dip,
            self.dpi_scale,
            cell_w_dip,
            cell_h_dip,
            preedit,
            now,
        );
        let input = FrameInput {
            win_size_pt: (win_w_dip, win_h_dip),
            cell_size_pt: (cell_w_dip, cell_h_dip),
            dpi_scale: self.dpi_scale,
            dirty_gen: rt.dirty_gen(),
            render_key,
            force,
            gpu_error_repaint: false,
            min_frame_interval_ms: self.effective_power_tier().targets().min_frame_interval_ms,
            anim_delay_ms: rt.next_animation_delay_ms_at(now),
            modal_timer_delay_ms: rt.next_modal_timer_delay_ms_at(now),
        };
        let submitted_gen = self.coord.submitted_gen();
        let submitted_key = self.coord.submitted_key().cloned();
        let dpi_scale = self.dpi_scale;

        let plan = self.coord.plan_frame(input, now, |force_prepare, is_retry| {
            let probe_now = if is_retry { Instant::now() } else { now };
            match rt.prepare_scene_at(
                PlatformChrome::Windows,
                win_w_dip,
                win_h_dip,
                dpi_scale,
                cell_w_dip,
                cell_h_dip,
                preedit,
                submitted_gen,
                submitted_key.as_ref(),
                force_prepare,
                probe_now,
            ) {
                Some(p) => SceneProbe::Ready {
                    dirty_gen: p.dirty_gen,
                    key: p.key,
                    has_exit_banner: p.scene.chrome.exit_banner.is_some(),
                    scene: p.scene,
                },
                None => {
                    if !is_retry
                        && let Some(deadline) = rt.sync_hold_deadline_at(probe_now)
                    {
                        SceneProbe::HeldUntil(deadline)
                    } else {
                        SceneProbe::Empty
                    }
                }
            }
        });

        let (ticket, scene) = match plan {
            FramePlan::Skip(timers) => {
                self.apply_timer_plan(timers, now);
                return HostEffects::new();
            }
            FramePlan::Present { ticket, scene } => (ticket, scene),
        };

        self.disarm_sync_hold_timer();
        let _ = self.coord.on_timer(TimerKind::SyncHold, None, None);

        self.last_chrome = scene.chrome.clone();
        self.update_cursor_anchor_from_scene(&scene);

        if self.renderer.is_none() && !self.rebuild_renderer() {
            let commit_now = Instant::now();
            let committed = self.coord.commit_frame(
                ticket,
                CoordPresentOutcome::DeviceLost,
                commit_now,
                None,
                None,
            );
            self.apply_timer_plan(committed.timers, commit_now);
            self.sync_power_tier_to_runtime();
            return committed.host_effects;
        }

        let outcome = self
            .renderer
            .as_mut()
            .expect("renderer ensured above")
            .render(&scene);

        let coord_outcome = match outcome {
            Ok(PresentOutcome::Presented) => CoordPresentOutcome::Presented,
            Ok(PresentOutcome::Occluded) => CoordPresentOutcome::Occluded,
            Ok(PresentOutcome::DeviceLost) | Err(_) => {
                if let Err(err) = outcome {
                    tracing::warn!(error = %err, "D3D11 frame render failed; rebuilding renderer");
                } else {
                    tracing::warn!("D3D11 device lost during Present; rebuilding renderer");
                }
                self.disarm_occlusion_timer();
                if self.rebuild_renderer() {
                    let retry = self
                        .renderer
                        .as_mut()
                        .expect("rebuilt renderer present")
                        .render(&scene);
                    match retry {
                        Ok(PresentOutcome::Presented) => CoordPresentOutcome::Presented,
                        Ok(PresentOutcome::Occluded) => CoordPresentOutcome::Occluded,
                        Ok(PresentOutcome::DeviceLost) | Err(_) => {
                            if let Err(err) = retry {
                                tracing::warn!(
                                    error = %err,
                                    "D3D11 retry render after rebuild failed"
                                );
                            }
                            CoordPresentOutcome::DeviceLost
                        }
                    }
                } else {
                    CoordPresentOutcome::DeviceLost
                }
            }
        };

        let commit_now = Instant::now();
        let (anim, modal) = if matches!(coord_outcome, CoordPresentOutcome::DeviceLost) {
            (None, None)
        } else {
            (
                rt.next_animation_delay_ms_at(commit_now),
                rt.next_modal_timer_delay_ms_at(commit_now),
            )
        };
        let committed = self
            .coord
            .commit_frame(ticket, coord_outcome, commit_now, anim, modal);
        self.apply_timer_plan(committed.timers, commit_now);
        self.sync_power_tier_to_runtime();
        if matches!(coord_outcome, CoordPresentOutcome::DeviceLost) {
            self.disarm_status_anim_timer();
        }
        committed.host_effects
    }

    fn update_cursor_anchor_from_scene(&mut self, scene: &SceneFrame) {
        if let Some(rect) = scene.ime_cursor_rect {
            self.last_cursor_dip = (rect.x, rect.y, rect.w.max(2.0), rect.h.max(12.0));
        } else {
            let vp = scene.chrome.terminal_viewport;
            let tf = scene.terminal_viewport_transform;
            let scaled_cw = (tf.cell_w * tf.scale).max(2.0);
            let scaled_ch = (tf.cell_h * tf.scale).max(12.0);
            self.last_cursor_dip = (vp.x + tf.offset_x, vp.y + tf.offset_y, scaled_cw, scaled_ch);
        }
    }

    fn execute_font_work(&mut self, plan: FontWorkPlan) -> HostEffects {
        if plan.power_mode_changed {
            let _ = self
                .power_policy
                .set_mode(self.coord.config().power_saving_mode);
            self.sync_power_tier_to_runtime();
            self.sync_status_anim_timer();
        }

        let mut outcome = FontWorkOutcome::default();
        let mut rebuilt_renderer = false;
        if let Some(ref term_req) = plan.terminal_font {
            let font_ok = match &mut self.renderer {
                Some(renderer) => renderer
                    .update_font(&term_req.family, term_req.size_pt, self.dpi_scale)
                    .is_ok(),
                None => false,
            };
            if !font_ok {
                tracing::warn!(
                    font_family = %term_req.family,
                    "failed to reload DirectWrite font/atlas; rebuilding D3D11 renderer"
                );
                rebuilt_renderer = self.rebuild_renderer();
                outcome.rebuilt_whole_renderer = rebuilt_renderer;
            } else {
                outcome.terminal_cell_pt = Some(self.cell_size_dip());
            }
        } else if plan.had_preview_resize && self.coord.preview_font_family().is_none() {
            outcome.terminal_cell_pt = Some(self.cell_size_dip());
        }

        if let Some(ref ui_req) = plan.ui_font
            && !rebuilt_renderer
        {
            let ui_ok = match &mut self.renderer {
                Some(renderer) => {
                    let res = renderer.update_ui_font(
                        &ui_req.family,
                        ui_req.size_pt,
                        self.dpi_scale,
                    );
                    if let Err(err) = &res {
                        tracing::warn!(
                            ui_font_family = %ui_req.family,
                            error = %err,
                            "failed to reload DirectWrite UI font/atlas; rebuilding D3D11 renderer"
                        );
                    }
                    res.is_ok()
                }
                None => false,
            };
            if !ui_ok {
                outcome.rebuilt_whole_renderer = self.rebuild_renderer();
            } else {
                self.sync_ui_font_metrics_to_runtime();
            }
        }

        let mut effects = HostEffects::new();
        self.coord
            .commit_font_work(&plan, outcome, self.has_exit_banner(), &mut effects);
        effects
    }
}

/// Executes deferred [`HostEffects`] strictly outside any `RefCell<WindowState>` borrow
/// so re-entrant Win32 calls (`SetWindowPos`, `ShowWindow`, `WM_SETICON`, clipboard, shell)
/// can never trip a borrow conflict (ADR-0001 Phase 3).
fn set_dwm_dark_mode(hwnd: HWND, is_dark: bool) {
    let dark_val: BOOL = BOOL(if is_dark { 1 } else { 0 });
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const BOOL as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

pub(super) fn apply_host_effects_at_depth_0(hwnd: HWND, effects: HostEffects) {
    for effect in effects {
        match effect {
            HostEffect::SetCursorHand(hand) => {
                unsafe {
                    with_state_mut(hwnd, |state| {
                        let _ = state.coord.set_hand_cursor_active(hand);
                    });
                }
                apply_client_cursor(hand);
            }
            HostEffect::CopyClipboard(text) => write_clipboard_text(hwnd, &text),
            HostEffect::OpenConfigFile(path) => open_path_in_shell(hwnd, &path),
            HostEffect::OpenExternalUrl(url) => {
                if let Err(err) = open_external_url(&url) {
                    tracing::warn!(url = %url, error = %err, "failed to open external URL");
                }
            }
            HostEffect::OpenLocalPath(path) => {
                if let Err(err) = crate::window_state::open_local_path(&path) {
                    tracing::warn!(path = %path.display(), error = %err, "failed to open local path");
                }
            }
            HostEffect::RequestFontList => {
                let fonts = enumerate_monospace_fonts();
                unsafe {
                    with_state_ref(hwnd, |state| {
                        if let Some(rt) = &state.runtime {
                            rt.set_available_fonts(fonts);
                        }
                    });
                }
            }
            HostEffect::RequestAllFontList => {
                let rt_opt =
                    unsafe { with_state_ref(hwnd, |state| state.runtime.clone()).flatten() };
                if let Some(rt) = rt_opt {
                    let hwnd_raw = hwnd.0 as usize;
                    let _ = std::thread::Builder::new()
                        .name("dorat-win-fonts".to_string())
                        .spawn(move || {
                            let fonts = enumerate_all_fonts();
                            rt.set_available_all_fonts(fonts);
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(hwnd_raw as *mut c_void)),
                                    WM_WAKE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        });
                }
            }
            HostEffect::Bell => system_bell(),
            HostEffect::Notify {
                tab_id: _,
                title,
                subtitle,
                body,
                slot_id,
            } => {
                tracing::info!(%title, %body, slot_id = ?slot_id, "desktop notification");
                notifications::deliver_notification(
                    hwnd,
                    &title,
                    subtitle.as_deref(),
                    &body,
                    slot_id.as_deref(),
                );
            }
            HostEffect::WithdrawNotifications(slots) => {
                notifications::withdraw_notifications(hwnd, &slots);
            }
            HostEffect::ApplyMinWindowSize(_) => enforce_min_window_size_if_needed(hwnd),
            HostEffect::ApplyWindowOpacity(_) => {
                // Windows keeps WS_EX_NOREDIRECTIONBITMAP permanently; opacity is shader-driven.
            }
            HostEffect::ApplyDwmDarkMode => {
                let is_dark = unsafe {
                    with_state_ref(hwnd, |state| {
                        resolve_theme_spec(&state.coord.config().theme, true, &[]).is_dark()
                    })
                };
                if let Some(is_dark) = is_dark {
                    set_dwm_dark_mode(hwnd, is_dark);
                }
            }
            HostEffect::SyncViewportResize { has_exit_banner: _ } => unsafe {
                with_state_mut(hwnd, |state| {
                    if state.coord.preview_font_family().is_none() {
                        state.sync_viewport_geometry();
                        let (view_px, cell_px) = state.terminal_metrics_px();
                        if let Some(rt) = &state.runtime {
                            rt.on_window_resize(view_px, cell_px);
                        }
                    }
                });
            },
            HostEffect::ParkRemoteTransport => {
                let rt = unsafe { with_state_ref(hwnd, |state| state.runtime.clone()).flatten() };
                if let Some(rt) = rt {
                    rt.park_remote();
                }
            }
            HostEffect::SwitchToRemote { url, password } => {
                apply_switch_to_remote(hwnd, url, password);
            }
            HostEffect::SwitchToLocal { switch_seq } => {
                apply_switch_to_local(hwnd, switch_seq);
            }
            HostEffect::RebuildNativeMenus => {
                // Windows has no native OS menu bar; no-op.
            }
            HostEffect::OpenNewWindow => {
                // Strict single-window foreground GUI: raise/focus existing window instead of spawning a 2nd.
                focus_window(hwnd);
            }
            HostEffect::MinimizeWindow => unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            },
            HostEffect::QuitApp => close_all_windows(),
            HostEffect::CloseWindow => unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            HostEffect::NextWindow => {
                let target = ACTIVE_WINDOWS.with(|list| {
                    let hwnds = list.borrow();
                    if hwnds.len() <= 1 {
                        return None;
                    }
                    let cur = hwnd.0 as isize;
                    let idx = hwnds.iter().position(|&h| h == cur).unwrap_or(0);
                    Some(hwnds[(idx + 1) % hwnds.len()])
                });
                if let Some(raw) = target {
                    focus_window(HWND(raw as *mut c_void));
                }
            }
            HostEffect::ToggleFullscreen => unsafe {
                let saved = with_state_mut(hwnd, |state| state.fullscreen_placement.take()).flatten();
                if let Some((orig_style, wp)) = saved {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, orig_style);
                    let _ = SetWindowPlacement(hwnd, &wp);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                } else {
                    let orig_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                    let mut wp = WINDOWPLACEMENT {
                        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                        ..Default::default()
                    };
                    if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                        let mut mi = MONITORINFO {
                            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        if GetMonitorInfoW(mon, &mut mi).as_bool() {
                            with_state_mut(hwnd, |state| {
                                state.fullscreen_placement = Some((orig_style, wp));
                            });
                            let borderless = orig_style
                                & !((WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0) as isize)
                                | ((WS_POPUP.0) as isize);
                            SetWindowLongPtrW(hwnd, GWL_STYLE, borderless);
                            let rc = mi.rcMonitor;
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                rc.left,
                                rc.top,
                                rc.right - rc.left,
                                rc.bottom - rc.top,
                                SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                            );
                        }
                    }
                }
            },
            HostEffect::SyncAppIcon => sync_window_taskbar_icon(hwnd),
            HostEffect::RequestPaste { escaped } => {
                apply_win_paste_clipboard(hwnd, escaped);
            }
        }
    }
}

pub(super) fn dispatch_wake(hwnd: HWND) {
    // Dekker-safe SeqCst store BEFORE draining actions and reading monotonic `dirty_gen`.
    let Some(plan) = (unsafe {
        with_state_mut(hwnd, |state| {
            state.wake_pending.store(false, Ordering::SeqCst);
            let actions = match &state.runtime {
                Some(rt) => rt.poll_actions(),
                None => Vec::new(),
            };
            state.coord.plan_wake(actions, state.cell_size_dip())
        })
    }) else {
        return;
    };

    apply_host_effects_at_depth_0(hwnd, plan.pre_effects);

    if let Some(font_work) = plan.font_work {
        let font_effects =
            unsafe { with_state_mut(hwnd, |state| state.execute_font_work(font_work)) }
                .unwrap_or_default();
        apply_host_effects_at_depth_0(hwnd, font_effects);
    }

    apply_host_effects_at_depth_0(hwnd, plan.post_effects);
    if plan.exits {
        return;
    }

    sync_window_taskbar_icon(hwnd);
    let render_effects = unsafe { with_state_mut(hwnd, |state| state.render_if_needed(false)) }
        .unwrap_or_default();
    apply_host_effects_at_depth_0(hwnd, render_effects);
}

pub(super) fn dispatch_timer(hwnd: HWND, timer_id: usize) {
    match timer_id {
        TIMER_WAKE_RETRY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_WAKE_RETRY);
            }
            dispatch_wake(hwnd);
        }
        TIMER_SYNC_HOLD => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_SYNC_HOLD);
            }
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    state.sync_hold_timer_armed = false;
                    let _ = state.coord.on_timer(TimerKind::SyncHold, None, None);
                    state.render_if_needed(false)
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
        }
        TIMER_OCCLUSION => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    if state.renderer.is_none() {
                        if state.rebuild_renderer() {
                            state.disarm_occlusion_timer();
                            return state.render_if_needed(true);
                        }
                        return HostEffects::new();
                    }
                    let outcome = state
                        .renderer
                        .as_ref()
                        .expect("renderer checked above")
                        .test_occlusion();
                    match outcome {
                        PresentOutcome::Occluded => HostEffects::new(),
                        PresentOutcome::Presented => {
                            state.disarm_occlusion_timer();
                            state.reconcile_power_immediate();
                            state.coord.mark_needs_surface_repaint();
                            state.render_if_needed(true)
                        }
                        PresentOutcome::DeviceLost => {
                            state.disarm_occlusion_timer();
                            if state.rebuild_renderer() {
                                state.render_if_needed(true)
                            } else {
                                state.arm_occlusion_timer();
                                HostEffects::new()
                            }
                        }
                    }
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
        }
        TIMER_SAVE_GEOMETRY => {
            unsafe {
                with_state_mut(hwnd, |state| state.flush_geometry_save());
            }
        }
        TIMER_STATUS_ANIM => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_STATUS_ANIM);
                with_state_mut(hwnd, |state| {
                    state.status_anim_timer_armed = false;
                    let seq = state.status_anim_seq;
                    let _ = state
                        .coord
                        .on_timer(TimerKind::StatusAnim { seq }, None, None);
                });
            }
            // P0-2: Drain `poll_actions()` (which ticks modal / `+` long-press timers and
            // dispatches emitted ClientActions) and re-evaluate rendering/timers so Windows
            // `+` long-press and smooth scroll never miss a beat.
            dispatch_wake(hwnd);
        }
        TIMER_POWER_DEBOUNCE => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_power_debounce_timer());
            }
        }
        TIMER_FRAME_PACE => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    state.disarm_frame_pace_timer();
                    let seq = state.frame_pace_seq;
                    let _ = state
                        .coord
                        .on_timer(TimerKind::FramePace { seq }, None, None);
                    state.render_if_needed(false)
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
        }
        _ => {}
    }
}
