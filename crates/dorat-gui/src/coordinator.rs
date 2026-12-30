//! Platform-neutral split-phase **Window Shell** coordinator (ADR-0001).
//!
//! Owns frame pacing, DEC Mode 2026 synchronized-output hold/retry, coalesced timer deadlines,
//! viewport/min-size transitions, and `ClientAction` folding without touching OS APIs or GPUs.
//! OS adapters hold their `RefCell` only across Phases 1–2 (`plan_*` / `commit_*`) and execute
//! returned [`HostEffects`] strictly after releasing the borrow.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dorat_client::{
    ClientAction, ClientRuntime, Endpoint, PlatformChrome, RenderKey, TopBarMetrics,
    ViewportGeometry, min_desktop_window_size,
};
use dorat_core::config::Config;
use dorat_core::i18n::{Language, StrKey, tf};
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::workspace::TabId;

use crate::{GuiEndpoint, LocalServerStarter};

/// Per-frame snapshot supplied by the OS adapter to [`WindowCoordinator::plan_frame`].
#[derive(Debug, Clone)]
pub struct FrameInput {
    pub win_size_pt: (f32, f32),
    pub cell_size_pt: (f32, f32),
    pub dpi_scale: f32,
    pub dirty_gen: u64,
    pub render_key: RenderKey,
    pub force: bool,
    pub gpu_error_repaint: bool,
    pub min_frame_interval_ms: u64,
    pub anim_delay_ms: Option<u64>,
    pub modal_timer_delay_ms: Option<u64>,
}

/// Result of probing `ClientRuntime::prepare_scene_at` inside Phase 1.
#[derive(Debug, Clone)]
pub enum SceneProbe<S> {
    Ready {
        dirty_gen: u64,
        key: RenderKey,
        has_exit_banner: bool,
        scene: S,
    },
    HeldUntil(Instant),
    Empty,
}

/// Minimum desktop window content size enforcing the `80×25` floor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinWindowSize {
    pub min_w_pt: f32,
    pub min_h_pt: f32,
    pub has_exit_banner: bool,
}

impl MinWindowSize {
    /// Physical pixel minimum track size for Windows `WM_GETMINMAXINFO` / `SetWindowPos`.
    pub fn to_win32_min_track_px(self, dpi_scale: f32) -> (i32, i32) {
        let w = ((self.min_w_pt * dpi_scale).ceil() as i32).max(100);
        let h = ((self.min_h_pt * dpi_scale).ceil() as i32).max(100);
        (w, h)
    }
}

/// Coalesced one-shot timer scheduled by an OS adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTimer {
    pub seq: u64,
    pub deadline: Instant,
}

/// Timer mutations emitted by pure coordinator transitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimerPlan {
    pub frame_pace: Option<ScheduledTimer>,
    pub cancel_frame_pace: bool,
    pub sync_hold_deadline: Option<Instant>,
    pub status_anim: Option<ScheduledTimer>,
    pub cancel_status_anim: bool,
    pub tick_modal_timers: bool,
    pub occlusion_poll: Option<bool>,
}

/// Timer classes owned by [`WindowCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    FramePace { seq: u64 },
    SyncHold,
    StatusAnim { seq: u64 },
    DeferredRetry,
}

/// Opaque metadata connecting Phase 1 (`plan_frame`) to Phase 2 (`commit_frame`).
#[derive(Debug, Clone, PartialEq)]
pub struct PresentTicket {
    pub dirty_gen: u64,
    pub key: RenderKey,
    pub presented_at: Instant,
    pub has_exit_banner: bool,
}

/// Result of Phase 1 frame planning.
#[derive(Debug, Clone)]
pub enum FramePlan<S> {
    Skip(TimerPlan),
    Present { ticket: PresentTicket, scene: S },
}

/// Outcome of the synchronous GPU submission in Phase 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented,
    DeferredBusy,
    Occluded,
    DeviceLost,
}

/// Deferred OS effects executed strictly at borrow depth 0 (ADR-0001 Phase 3).
#[must_use]
#[derive(Debug, Clone, PartialEq)]
pub enum HostEffect {
    CopyClipboard(String),
    RequestPaste {
        escaped: bool,
    },
    Notify {
        tab_id: TabId,
        title: String,
        subtitle: Option<String>,
        body: String,
        slot_id: Option<String>,
    },
    WithdrawNotifications(Vec<String>),
    Bell,
    OpenConfigFile(PathBuf),
    OpenExternalUrl(String),
    OpenLocalPath(PathBuf),
    RequestFontList,
    RequestAllFontList,
    SetCursorHand(bool),
    ApplyMinWindowSize(MinWindowSize),
    ApplyWindowOpacity(f32),
    ApplyDwmDarkMode,
    SyncViewportResize {
        has_exit_banner: bool,
    },
    ParkRemoteTransport,
    SwitchToRemote {
        url: NormalizedRemoteUrl,
        password: String,
    },
    SwitchToLocal {
        switch_seq: u64,
    },
    RebuildNativeMenus,
    OpenNewWindow,
    MinimizeWindow,
    CloseWindow,
    NextWindow,
    ToggleFullscreen,
    QuitApp,
    SyncAppIcon,
}

pub type HostEffects = Vec<HostEffect>;

/// Result of Phase 2 (`commit_frame`).
#[must_use]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameCommitEffects {
    pub timers: TimerPlan,
    pub schedule_deferred_retry: bool,
    pub host_effects: HostEffects,
}

/// Folded wake actions separating pure `HostEffects` from font/config work.
#[derive(Debug, Default)]
pub struct FoldedActions {
    pub effects: HostEffects,
    pub new_config: Option<Config>,
    pub font_preview: Option<Option<String>>,
    pub ui_font_preview: Option<Option<String>>,
}

/// Requested terminal or UI font atlas rebuild computed in Phase 1 (`plan_wake`).
#[derive(Debug, Clone, PartialEq)]
pub struct FontRebuildRequest {
    pub family: String,
    pub size_pt: f32,
}

/// Coalesced font/config plan emitted by [`WindowCoordinator::plan_wake`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FontWorkPlan {
    pub terminal_font: Option<FontRebuildRequest>,
    pub ui_font: Option<FontRebuildRequest>,
    pub had_preview_resize: bool,
    pub ui_size_changed: bool,
    pub is_config_commit: bool,
    pub rebuild_menus: bool,
    pub power_mode_changed: bool,
}

/// Outcome of executing inline CoreText/DirectWrite rebuilds for a [`FontWorkPlan`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FontWorkOutcome {
    pub terminal_cell_pt: Option<(f32, f32)>,
    pub rebuilt_whole_renderer: bool,
}

/// Split-phase wake plan returned by [`WindowCoordinator::plan_wake`].
#[derive(Debug, Default)]
pub struct WakePlan {
    pub pre_effects: HostEffects,
    pub font_work: Option<FontWorkPlan>,
    pub post_effects: HostEffects,
    pub exits: bool,
}

/// Completion callback delivered for a local-endpoint switch attempt.
pub type LocalStartCompletion = Box<dyn FnOnce(u64, Result<Endpoint, String>) + Send>;

/// Port abstracting asynchronous startup/resolution of the local daemon endpoint.
pub trait LocalEndpointPort: Send + Sync {
    fn start_local(
        &self,
        switch_seq: u64,
        state_dir: PathBuf,
        on_complete: LocalStartCompletion,
    ) -> Result<(), String>;
}

/// Production [`LocalEndpointPort`] spawning the `dorat-local-start` background thread.
pub struct ThreadedLocalEndpointAdapter {
    starter: Option<LocalServerStarter>,
}

impl ThreadedLocalEndpointAdapter {
    pub fn new(starter: Option<LocalServerStarter>) -> Self {
        Self { starter }
    }
}

impl LocalEndpointPort for ThreadedLocalEndpointAdapter {
    fn start_local(
        &self,
        switch_seq: u64,
        state_dir: PathBuf,
        on_complete: LocalStartCompletion,
    ) -> Result<(), String> {
        let starter = self.starter.clone();
        std::thread::Builder::new()
            .name("dorat-local-start".to_string())
            .spawn(move || {
                let result = match starter {
                    Some(start_fn) => start_fn(),
                    None => Ok(Endpoint::Local { state_dir }),
                };
                on_complete(switch_seq, result);
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Deterministic test [`LocalEndpointPort`] holding pending local-start completions.
#[derive(Default)]
pub struct ManualLocalEndpointAdapter {
    pending: Mutex<Vec<(u64, PathBuf, LocalStartCompletion)>>,
}

impl ManualLocalEndpointAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn complete_seq(&self, target_seq: u64, result: Result<Endpoint, String>) -> bool {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = guard.iter().position(|(seq, _, _)| *seq == target_seq) else {
            return false;
        };
        let (seq, _, cb) = guard.remove(idx);
        drop(guard);
        cb(seq, result);
        true
    }
}

impl LocalEndpointPort for ManualLocalEndpointAdapter {
    fn start_local(
        &self,
        switch_seq: u64,
        state_dir: PathBuf,
        on_complete: LocalStartCompletion,
    ) -> Result<(), String> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((switch_seq, state_dir, on_complete));
        Ok(())
    }
}

/// Outcome of applying a completed local-endpoint start against the current `switch_seq`.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalSwitchOutcome {
    Ignored,
    ApplyLocal {
        endpoint: Endpoint,
        effects: HostEffects,
    },
    Failed(String),
}

impl From<Endpoint> for GuiEndpoint {
    fn from(ep: Endpoint) -> Self {
        match ep {
            Endpoint::Local { state_dir } => Self::Local { state_dir },
            Endpoint::Remote { url, password } => Self::Remote { url, password },
        }
    }
}

pub fn local_switch_failure_summary(lang: Language, detail: &str) -> String {
    tf(lang, StrKey::RemoteErrStartLocalFailed, &[("detail", detail)])
}

/// Phase-3 (borrow depth 0) post-switch step over [`ClientRuntime`].
pub fn finish_local_switch(
    rt: &ClientRuntime,
    outcome: LocalSwitchOutcome,
) -> Option<HostEffects> {
    match outcome {
        LocalSwitchOutcome::ApplyLocal { endpoint, effects } => {
            rt.switch_to_local(endpoint);
            Some(effects)
        }
        LocalSwitchOutcome::Failed(detail) => {
            let summary = local_switch_failure_summary(rt.resolved_language(), &detail);
            rt.set_remote_connect_error(summary, String::new(), false);
            None
        }
        LocalSwitchOutcome::Ignored => None,
    }
}

/// Shared platform-neutral coordinator for one desktop window.
pub struct WindowCoordinator {
    platform: PlatformChrome,
    config: Config,
    submitted_gen: u64,
    submitted_key: Option<RenderKey>,
    needs_surface_repaint: bool,
    is_visible: bool,
    is_focused: bool,
    sync_hold_timer_scheduled: bool,
    status_anim_deadline: Option<Instant>,
    status_anim_seq: u64,
    last_present_at: Option<Instant>,
    frame_pace_deadline: Option<Instant>,
    frame_pace_seq: u64,
    bypass_next_frame_pace: bool,
    deferred_retry_scheduled: bool,
    last_has_exit_banner: bool,
    committed_cell_pt: (f32, f32),
    preview_font_family: Option<String>,
    preview_ui_font_family: Option<String>,
    preview_resized_dirty: bool,
    hand_cursor_active: bool,
    switch_seq: u64,
}

impl WindowCoordinator {
    pub fn new(platform: PlatformChrome, config: Config, initial_cell_pt: (f32, f32)) -> Self {
        Self {
            platform,
            config,
            submitted_gen: 0,
            submitted_key: None,
            needs_surface_repaint: true,
            is_visible: true,
            is_focused: true,
            sync_hold_timer_scheduled: false,
            status_anim_deadline: None,
            status_anim_seq: 0,
            last_present_at: None,
            frame_pace_deadline: None,
            frame_pace_seq: 0,
            bypass_next_frame_pace: true,
            deferred_retry_scheduled: false,
            last_has_exit_banner: false,
            committed_cell_pt: initial_cell_pt,
            preview_font_family: None,
            preview_ui_font_family: None,
            preview_resized_dirty: false,
            hand_cursor_active: false,
            switch_seq: 0,
        }
    }

    pub fn platform(&self) -> PlatformChrome {
        self.platform
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn submitted_gen(&self) -> u64 {
        self.submitted_gen
    }

    pub fn submitted_key(&self) -> Option<&RenderKey> {
        self.submitted_key.as_ref()
    }

    pub fn needs_surface_repaint(&self) -> bool {
        self.needs_surface_repaint
    }

    pub fn mark_needs_surface_repaint(&mut self) {
        self.needs_surface_repaint = true;
    }

    pub fn is_visible(&self) -> bool {
        self.is_visible
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.is_visible = visible;
    }

    pub fn is_focused(&self) -> bool {
        self.is_focused
    }

    pub fn bypass_next_frame_pace(&self) -> bool {
        self.bypass_next_frame_pace
    }

    pub fn request_bypass_frame_pace(&mut self) {
        self.bypass_next_frame_pace = true;
    }

    pub fn last_present_at(&self) -> Option<Instant> {
        self.last_present_at
    }

    pub fn last_has_exit_banner(&self) -> bool {
        self.last_has_exit_banner
    }

    pub fn committed_cell_pt(&self) -> (f32, f32) {
        self.committed_cell_pt
    }

    pub fn set_committed_cell_pt(&mut self, cell_pt: (f32, f32)) {
        self.committed_cell_pt = cell_pt;
    }

    pub fn preview_font_family(&self) -> Option<&str> {
        self.preview_font_family.as_deref()
    }

    pub fn preview_ui_font_family(&self) -> Option<&str> {
        self.preview_ui_font_family.as_deref()
    }

    pub fn preview_resized_dirty(&self) -> bool {
        self.preview_resized_dirty
    }

    pub fn set_preview_resized_dirty(&mut self, dirty: bool) {
        self.preview_resized_dirty = dirty;
    }

    pub fn hand_cursor_active(&self) -> bool {
        self.hand_cursor_active
    }

    pub fn effective_font_family(&self) -> &str {
        self.preview_font_family
            .as_deref()
            .unwrap_or(&self.config.font_family)
    }

    pub fn effective_ui_font_family(&self) -> &str {
        self.preview_ui_font_family
            .as_deref()
            .unwrap_or(&self.config.ui_font_family)
    }

    pub fn begin_local_switch(&mut self) -> u64 {
        self.switch_seq = self.switch_seq.wrapping_add(1);
        self.switch_seq
    }

    pub fn begin_remote_switch(&mut self) -> u64 {
        self.switch_seq = self.switch_seq.wrapping_add(1);
        self.switch_seq
    }

    pub fn complete_local_switch(
        &mut self,
        switch_seq: u64,
        result: Result<Endpoint, String>,
    ) -> LocalSwitchOutcome {
        if switch_seq != self.switch_seq {
            return LocalSwitchOutcome::Ignored;
        }
        match result {
            Ok(endpoint) => LocalSwitchOutcome::ApplyLocal {
                endpoint,
                effects: vec![HostEffect::RebuildNativeMenus, HostEffect::SyncAppIcon],
            },
            Err(msg) => LocalSwitchOutcome::Failed(msg),
        }
    }

    pub fn set_hand_cursor_active(&mut self, hand: bool) -> bool {
        let changed = self.hand_cursor_active != hand;
        self.hand_cursor_active = hand;
        changed
    }

    pub fn min_window_size(&self, has_exit_banner: bool) -> MinWindowSize {
        let is_macos = matches!(self.platform, PlatformChrome::MacOs);
        let (cell_w, cell_h) = self.committed_cell_pt;
        let (min_w_pt, min_h_pt) = min_desktop_window_size(
            TopBarMetrics::for_ui_font_size(self.config.ui_font_size, is_macos),
            cell_w,
            cell_h,
            has_exit_banner,
        );
        MinWindowSize {
            min_w_pt,
            min_h_pt,
            has_exit_banner,
        }
    }

    pub fn viewport_geometry(
        &self,
        win_size_pt: (f32, f32),
        cell_size_pt: (f32, f32),
        dpi_scale: f32,
    ) -> ViewportGeometry {
        ViewportGeometry {
            window_size_pt: win_size_pt,
            cell_size_pt,
            dpi_scale: if matches!(self.platform, PlatformChrome::MacOs) {
                1.0
            } else {
                dpi_scale
            },
        }
    }

    /// Reconciles the coalesced status-animation / modal-countdown timer deadline.
    pub fn reconcile_status_anim_timer(
        &mut self,
        now: Instant,
        anim_delay_ms: Option<u64>,
        modal_timer_delay_ms: Option<u64>,
        timers: &mut TimerPlan,
    ) {
        let delay_ms = if self.is_visible {
            anim_delay_ms
        } else {
            modal_timer_delay_ms
        };
        let Some(delay_ms) = delay_ms else {
            if self.status_anim_deadline.take().is_some() {
                self.status_anim_seq = self.status_anim_seq.wrapping_add(1);
                timers.cancel_status_anim = true;
            }
            return;
        };
        let clamped_ms = delay_ms.clamp(1, 1000);
        let target_deadline = now + Duration::from_millis(clamped_ms);
        if let Some(existing) = self.status_anim_deadline
            && existing <= target_deadline
        {
            return;
        }
        self.status_anim_deadline = Some(target_deadline);
        self.status_anim_seq = self.status_anim_seq.wrapping_add(1);
        timers.status_anim = Some(ScheduledTimer {
            seq: self.status_anim_seq,
            deadline: target_deadline,
        });
    }

    fn cancel_frame_pace(&mut self, timers: &mut TimerPlan) {
        if self.frame_pace_deadline.take().is_some() {
            self.frame_pace_seq = self.frame_pace_seq.wrapping_add(1);
            timers.cancel_frame_pace = true;
        }
    }

    fn schedule_frame_pace(&mut self, now: Instant, remaining: Duration, timers: &mut TimerPlan) {
        let clamped_ns = (remaining.as_nanos() as u64).clamp(1_000_000, 100_000_000);
        let target_deadline = now + Duration::from_nanos(clamped_ns);
        if let Some(existing) = self.frame_pace_deadline
            && existing <= target_deadline
        {
            return;
        }
        self.frame_pace_deadline = Some(target_deadline);
        self.frame_pace_seq = self.frame_pace_seq.wrapping_add(1);
        timers.frame_pace = Some(ScheduledTimer {
            seq: self.frame_pace_seq,
            deadline: target_deadline,
        });
    }

    fn schedule_sync_hold(&mut self, deadline: Instant, timers: &mut TimerPlan) {
        if self.sync_hold_timer_scheduled || !self.is_visible {
            return;
        }
        self.sync_hold_timer_scheduled = true;
        timers.sync_hold_deadline = Some(deadline);
    }

    /// Phase 1: decides whether to skip rendering or present a prepared scene.
    ///
    /// Preserves `bypass_next_frame_pace` across skipped, occluded, paced, and held frames;
    /// only a `PresentOutcome::Presented` commit clears it.
    pub fn plan_frame<S>(
        &mut self,
        input: FrameInput,
        now: Instant,
        mut probe_scene: impl FnMut(bool, bool) -> SceneProbe<S>,
    ) -> FramePlan<S> {
        let mut timers = TimerPlan::default();
        if input.gpu_error_repaint || input.force {
            self.needs_surface_repaint = true;
        }
        if !self.is_visible {
            self.cancel_frame_pace(&mut timers);
            if input.modal_timer_delay_ms.is_some() {
                timers.tick_modal_timers = true;
            }
            self.reconcile_status_anim_timer(
                now,
                input.anim_delay_ms,
                input.modal_timer_delay_ms,
                &mut timers,
            );
            return FramePlan::Skip(timers);
        }

        let pending = self.needs_surface_repaint
            || input.dirty_gen != self.submitted_gen
            || self.submitted_key.as_ref() != Some(&input.render_key);
        if !pending {
            self.cancel_frame_pace(&mut timers);
            self.reconcile_status_anim_timer(
                now,
                input.anim_delay_ms,
                input.modal_timer_delay_ms,
                &mut timers,
            );
            return FramePlan::Skip(timers);
        }

        if input.min_frame_interval_ms > 0
            && !input.force
            && !self.bypass_next_frame_pace
            && let Some(last_at) = self.last_present_at
        {
            let min_interval = Duration::from_millis(input.min_frame_interval_ms);
            let elapsed = now.saturating_duration_since(last_at);
            if elapsed < min_interval {
                self.schedule_frame_pace(now, min_interval - elapsed, &mut timers);
                self.reconcile_status_anim_timer(
                    now,
                    input.anim_delay_ms,
                    input.modal_timer_delay_ms,
                    &mut timers,
                );
                return FramePlan::Skip(timers);
            }
        }

        let force_prepare = self.needs_surface_repaint;
        let probed = match probe_scene(force_prepare, false) {
            SceneProbe::Ready {
                dirty_gen,
                key,
                has_exit_banner,
                scene,
            } => Some((dirty_gen, key, has_exit_banner, scene)),
            SceneProbe::HeldUntil(deadline) => {
                self.schedule_sync_hold(deadline, &mut timers);
                self.reconcile_status_anim_timer(
                    now,
                    input.anim_delay_ms,
                    input.modal_timer_delay_ms,
                    &mut timers,
                );
                return FramePlan::Skip(timers);
            }
            // Microsecond boundary where DEC 2026 hold expired between prepare and deadline check.
            SceneProbe::Empty => match probe_scene(force_prepare, true) {
                SceneProbe::Ready {
                    dirty_gen,
                    key,
                    has_exit_banner,
                    scene,
                } => Some((dirty_gen, key, has_exit_banner, scene)),
                SceneProbe::HeldUntil(deadline) => {
                    self.schedule_sync_hold(deadline, &mut timers);
                    self.reconcile_status_anim_timer(
                        now,
                        input.anim_delay_ms,
                        input.modal_timer_delay_ms,
                        &mut timers,
                    );
                    return FramePlan::Skip(timers);
                }
                SceneProbe::Empty => {
                    self.reconcile_status_anim_timer(
                        now,
                        input.anim_delay_ms,
                        input.modal_timer_delay_ms,
                        &mut timers,
                    );
                    return FramePlan::Skip(timers);
                }
            },
        };

        let (dirty_gen, key, has_exit_banner, scene) = probed.expect("matched Some above");
        FramePlan::Present {
            ticket: PresentTicket {
                dirty_gen,
                key,
                presented_at: now,
                has_exit_banner,
            },
            scene,
        }
    }

    /// Phase 2: commits GPU presentation outcome and returns timers + deferred `HostEffects`.
    ///
    /// `DeferredBusy` and `Occluded` never advance `submitted_gen`/`submitted_key`, never clear
    /// `needs_surface_repaint` or `bypass_next_frame_pace`, and never stamp `last_present_at`.
    pub fn commit_frame(
        &mut self,
        ticket: PresentTicket,
        outcome: PresentOutcome,
        now: Instant,
        anim_delay_ms: Option<u64>,
        modal_timer_delay_ms: Option<u64>,
    ) -> FrameCommitEffects {
        let mut out = FrameCommitEffects::default();

        if ticket.has_exit_banner != self.last_has_exit_banner {
            out.host_effects
                .extend(self.reconcile_viewport(ticket.has_exit_banner));
        }

        match outcome {
            PresentOutcome::Presented => {
                self.submitted_gen = ticket.dirty_gen;
                self.submitted_key = Some(ticket.key);
                self.needs_surface_repaint = false;
                self.last_present_at = Some(ticket.presented_at);
                self.bypass_next_frame_pace = false;
                self.cancel_frame_pace(&mut out.timers);
                self.sync_hold_timer_scheduled = false;
                out.timers.occlusion_poll = Some(false);
            }
            PresentOutcome::DeferredBusy => {
                self.needs_surface_repaint = true;
                if self.is_visible && !self.deferred_retry_scheduled {
                    self.deferred_retry_scheduled = true;
                    out.schedule_deferred_retry = true;
                }
            }
            PresentOutcome::Occluded => {
                self.needs_surface_repaint = true;
                self.cancel_frame_pace(&mut out.timers);
                out.timers.occlusion_poll = Some(true);
            }
            PresentOutcome::DeviceLost => {
                self.needs_surface_repaint = true;
                self.cancel_frame_pace(&mut out.timers);
                out.timers.occlusion_poll = Some(true);
            }
        }

        self.reconcile_status_anim_timer(now, anim_delay_ms, modal_timer_delay_ms, &mut out.timers);
        out
    }

    /// Processes a fired coalesced timer and reports whether the adapter should wake and render.
    pub fn on_timer(
        &mut self,
        kind: TimerKind,
        anim_delay_ms: Option<u64>,
        modal_timer_delay_ms: Option<u64>,
    ) -> bool {
        match kind {
            TimerKind::FramePace { seq } => {
                if self.frame_pace_seq != seq {
                    return false;
                }
                self.frame_pace_deadline = None;
                self.is_visible
            }
            TimerKind::SyncHold => {
                self.sync_hold_timer_scheduled = false;
                self.is_visible
            }
            TimerKind::StatusAnim { seq } => {
                if self.status_anim_seq != seq {
                    return false;
                }
                self.status_anim_deadline = None;
                if self.is_visible {
                    anim_delay_ms.is_some()
                } else {
                    modal_timer_delay_ms.is_some()
                }
            }
            TimerKind::DeferredRetry => {
                self.deferred_retry_scheduled = false;
                self.is_visible
            }
        }
    }

    /// Updates visibility state and returns `(should_wake, became_visible)`.
    pub fn on_visibility_change(&mut self, visible: bool, force_repaint: bool) -> (bool, bool) {
        let became_visible = visible && !self.is_visible;
        self.is_visible = visible;
        if force_repaint || became_visible {
            self.needs_surface_repaint = true;
            self.bypass_next_frame_pace = true;
        }
        let should_wake = visible && (became_visible || force_repaint);
        (should_wake, became_visible)
    }

    /// Records focus transition and returns deferred effects (never mutating OS state inline).
    pub fn on_focus_change(&mut self, focused: bool) -> (bool, HostEffects) {
        let mut effects = HostEffects::new();
        self.is_focused = focused;
        if focused {
            self.bypass_next_frame_pace = true;
            effects.push(HostEffect::SyncAppIcon);
        } else {
            let was_hand = std::mem::replace(&mut self.hand_cursor_active, false);
            if was_hand {
                effects.push(HostEffect::SetCursorHand(false));
            }
        }
        (self.preview_font_family.is_none(), effects)
    }

    /// Handles a host window resize, deferring runtime resize sync while previewing a font.
    pub fn on_host_resize(&mut self) -> bool {
        self.bypass_next_frame_pace = true;
        if self.preview_font_family.is_some() {
            self.preview_resized_dirty = true;
            false
        } else {
            true
        }
    }

    /// Reconciles viewport/min-size after backing scale or font-size changes.
    pub fn reconcile_viewport(&mut self, has_exit_banner: bool) -> HostEffects {
        let mut effects = HostEffects::new();
        self.last_has_exit_banner = has_exit_banner;
        effects.push(HostEffect::ApplyMinWindowSize(
            self.min_window_size(has_exit_banner),
        ));
        if self.preview_font_family.is_none() {
            effects.push(HostEffect::SyncViewportResize { has_exit_banner });
        }
        effects
    }

    /// Phase 1 wake planning: folds actions into borrow-depth-0 pre/post `HostEffects` and a
    /// single coalesced [`FontWorkPlan`] for inline CoreText/DirectWrite work.
    pub fn plan_wake(
        &mut self,
        actions: Vec<ClientAction>,
        current_cell_pt: (f32, f32),
    ) -> WakePlan {
        let folded = self.fold_actions(actions);
        let mut plan = WakePlan::default();
        for effect in folded.effects {
            match effect {
                HostEffect::ParkRemoteTransport
                | HostEffect::SwitchToRemote { .. }
                | HostEffect::SwitchToLocal { .. }
                | HostEffect::RebuildNativeMenus
                | HostEffect::OpenNewWindow
                | HostEffect::NextWindow
                | HostEffect::ToggleFullscreen
                | HostEffect::RequestPaste { .. } => plan.post_effects.push(effect),
                HostEffect::QuitApp | HostEffect::CloseWindow | HostEffect::MinimizeWindow => {
                    plan.exits = true;
                    plan.post_effects.push(effect);
                }
                _ => plan.pre_effects.push(effect),
            }
        }

        let mut font_preview_update = folded.font_preview;
        let mut ui_font_preview_update = folded.ui_font_preview;
        let mut font_work = FontWorkPlan::default();
        let mut has_font_work = false;

        if let Some(cfg) = folded.new_config {
            let clear_preview = matches!(font_preview_update, Some(None));
            if clear_preview {
                font_preview_update = None;
            }
            let clear_ui_preview = matches!(ui_font_preview_update, Some(None));
            if clear_ui_preview {
                ui_font_preview_update = None;
            }

            let family_changed = self.config.font_family != cfg.font_family;
            let size_changed = (self.config.font_size - cfg.font_size).abs() > 0.01;
            let clearing_preview = clear_preview || family_changed;
            let was_previewing = clearing_preview && self.preview_font_family.is_some();
            let had_preview_resize =
                clearing_preview && std::mem::take(&mut self.preview_resized_dirty);
            if clearing_preview {
                self.preview_font_family = None;
            }
            if let Some(Some(new_preview)) = font_preview_update.take() {
                if self.preview_font_family.is_none() {
                    self.committed_cell_pt = current_cell_pt;
                    self.preview_resized_dirty = false;
                }
                self.preview_font_family = Some(new_preview);
            }
            let font_changed = was_previewing || family_changed || size_changed;

            let ui_family_changed = self.config.ui_font_family != cfg.ui_font_family;
            let ui_size_changed = (self.config.ui_font_size - cfg.ui_font_size).abs() > 0.01;
            let clearing_ui_preview = clear_ui_preview || ui_family_changed;
            let was_ui_previewing = clearing_ui_preview && self.preview_ui_font_family.is_some();
            if clearing_ui_preview {
                self.preview_ui_font_family = None;
            }
            if let Some(Some(new_ui_preview)) = ui_font_preview_update.take() {
                self.preview_ui_font_family = Some(new_ui_preview);
            }
            let ui_font_changed = was_ui_previewing || ui_family_changed || ui_size_changed;

            let rebuild_menus = self.config.keybindings != cfg.keybindings
                || self.config.language != cfg.language;
            let opacity_changed = self.config.opacity != cfg.opacity;
            let theme_changed = self.config.theme != cfg.theme;
            let power_mode_changed = self.config.power_saving_mode != cfg.power_saving_mode;

            if opacity_changed {
                plan.pre_effects
                    .push(HostEffect::ApplyWindowOpacity(cfg.opacity));
            }
            if theme_changed {
                plan.pre_effects.push(HostEffect::ApplyDwmDarkMode);
            }

            font_work.had_preview_resize = had_preview_resize;
            font_work.ui_size_changed = ui_size_changed;
            font_work.is_config_commit = true;
            font_work.rebuild_menus = rebuild_menus;
            font_work.power_mode_changed = power_mode_changed;

            self.config = cfg;
            self.needs_surface_repaint = true;
            has_font_work = true;

            if font_changed {
                font_work.terminal_font = Some(FontRebuildRequest {
                    family: self.effective_font_family().to_string(),
                    size_pt: self.config.font_size,
                });
            }
            if ui_font_changed {
                font_work.ui_font = Some(FontRebuildRequest {
                    family: self.effective_ui_font_family().to_string(),
                    size_pt: self.config.ui_font_size,
                });
            }
        }

        if let Some(preview_opt) = font_preview_update {
            match preview_opt {
                Some(font_name) => {
                    if self.preview_font_family.is_none() {
                        self.committed_cell_pt = current_cell_pt;
                        self.preview_resized_dirty = false;
                    }
                    if self.preview_font_family.as_deref() != Some(font_name.as_str()) {
                        self.preview_font_family = Some(font_name);
                        font_work.terminal_font = Some(FontRebuildRequest {
                            family: self.effective_font_family().to_string(),
                            size_pt: self.config.font_size,
                        });
                        self.needs_surface_repaint = true;
                        has_font_work = true;
                    }
                }
                None => {
                    if self.preview_font_family.take().is_some() {
                        font_work.had_preview_resize =
                            std::mem::take(&mut self.preview_resized_dirty);
                        font_work.terminal_font = Some(FontRebuildRequest {
                            family: self.effective_font_family().to_string(),
                            size_pt: self.config.font_size,
                        });
                        self.needs_surface_repaint = true;
                        has_font_work = true;
                    }
                }
            }
        }

        if let Some(ui_preview_opt) = ui_font_preview_update {
            match ui_preview_opt {
                Some(font_name) => {
                    if self.preview_ui_font_family.as_deref() != Some(font_name.as_str()) {
                        self.preview_ui_font_family = Some(font_name);
                        font_work.ui_font = Some(FontRebuildRequest {
                            family: self.effective_ui_font_family().to_string(),
                            size_pt: self.config.ui_font_size,
                        });
                        self.needs_surface_repaint = true;
                        has_font_work = true;
                    }
                }
                None => {
                    if self.preview_ui_font_family.take().is_some() {
                        font_work.ui_font = Some(FontRebuildRequest {
                            family: self.effective_ui_font_family().to_string(),
                            size_pt: self.config.ui_font_size,
                        });
                        self.needs_surface_repaint = true;
                        has_font_work = true;
                    }
                }
            }
        }

        if has_font_work {
            plan.font_work = Some(font_work);
        }
        plan
    }

    /// Phase 2 font commit: updates committed cell size and appends resize/menu effects when needed.
    ///
    /// Returns `true` when viewport/min-size reconciliation effects were appended.
    pub fn commit_font_work(
        &mut self,
        plan: &FontWorkPlan,
        outcome: FontWorkOutcome,
        has_exit_banner: bool,
        effects: &mut HostEffects,
    ) -> bool {
        if plan.rebuild_menus {
            effects.push(HostEffect::RebuildNativeMenus);
        }
        if plan.terminal_font.is_some() || plan.ui_font.is_some() || plan.had_preview_resize {
            self.needs_surface_repaint = true;
        }

        let mut needs_reconcile = false;

        if plan.terminal_font.is_some() {
            if let Some(cell_pt) = outcome.terminal_cell_pt {
                if self.preview_font_family.is_none() {
                    self.committed_cell_pt = cell_pt;
                    if plan.is_config_commit || plan.had_preview_resize {
                        needs_reconcile = true;
                    }
                } else {
                    self.preview_resized_dirty = true;
                }
            } else if outcome.rebuilt_whole_renderer {
                if self.preview_font_family.is_none() {
                    needs_reconcile = true;
                } else {
                    self.preview_resized_dirty = true;
                }
            }
        } else if plan.had_preview_resize && self.preview_font_family.is_none() {
            if let Some(cell_pt) = outcome.terminal_cell_pt {
                self.committed_cell_pt = cell_pt;
            }
            needs_reconcile = true;
        }

        if plan.ui_size_changed && !needs_reconcile {
            if self.preview_font_family.is_some() {
                self.preview_resized_dirty = true;
            }
            needs_reconcile = true;
        }

        if needs_reconcile {
            effects.extend(self.reconcile_viewport(has_exit_banner));
        }
        needs_reconcile
    }

    /// Folds drained `ClientAction`s into pure deferred `HostEffects`.
    pub fn fold_actions(&mut self, actions: Vec<ClientAction>) -> FoldedActions {
        let mut out = FoldedActions::default();
        for action in actions {
            match action {
                ClientAction::Redraw => {}
                ClientAction::OpenNewWindow => out.effects.push(HostEffect::OpenNewWindow),
                ClientAction::CopyClipboard(text) => {
                    out.effects.push(HostEffect::CopyClipboard(text));
                }
                ClientAction::RequestPaste { escaped } => {
                    out.effects.push(HostEffect::RequestPaste { escaped });
                }
                ClientAction::Notify {
                    tab_id,
                    title,
                    subtitle,
                    body,
                    slot_id,
                } => out.effects.push(HostEffect::Notify {
                    tab_id,
                    title,
                    subtitle,
                    body,
                    slot_id,
                }),
                ClientAction::WithdrawNotifications(slot_ids) => {
                    if !slot_ids.is_empty() {
                        out.effects.push(HostEffect::WithdrawNotifications(slot_ids));
                    }
                }
                ClientAction::Bell => out.effects.push(HostEffect::Bell),
                ClientAction::OpenConfigFile(path) => {
                    out.effects.push(HostEffect::OpenConfigFile(path));
                }
                ClientAction::OpenExternalUrl(url) => {
                    out.effects.push(HostEffect::OpenExternalUrl(url));
                }
                ClientAction::OpenLocalPath(path) => {
                    out.effects.push(HostEffect::OpenLocalPath(path));
                }
                ClientAction::RequestFontList => out.effects.push(HostEffect::RequestFontList),
                ClientAction::RequestAllFontList => {
                    out.effects.push(HostEffect::RequestAllFontList);
                }
                ClientAction::SetFontPreview(opt) => out.font_preview = Some(opt),
                ClientAction::SetUiFontPreview(opt) => out.ui_font_preview = Some(opt),
                ClientAction::SetCursorHand(hand) => {
                    out.effects.push(HostEffect::SetCursorHand(hand));
                }
                ClientAction::MinimizeWindow => out.effects.push(HostEffect::MinimizeWindow),
                ClientAction::CloseWindow => out.effects.push(HostEffect::CloseWindow),
                ClientAction::NextWindow => out.effects.push(HostEffect::NextWindow),
                ClientAction::ToggleFullscreen => out.effects.push(HostEffect::ToggleFullscreen),
                ClientAction::QuitGuiOnly | ClientAction::QuitAllDone => {
                    out.effects.push(HostEffect::QuitApp);
                }
                ClientAction::ConfigChanged(cfg) => out.new_config = Some(cfg),
                ClientAction::SwitchToLocalMode => {
                    let switch_seq = self.begin_local_switch();
                    out.effects.push(HostEffect::SwitchToLocal { switch_seq });
                }
                ClientAction::SwitchToRemoteMode { url, password } => {
                    let _ = self.begin_remote_switch();
                    out.effects
                        .push(HostEffect::SwitchToRemote { url, password });
                }
                ClientAction::ParkRemoteTransport => {
                    out.effects.push(HostEffect::ParkRemoteTransport);
                }
                ClientAction::RebuildNativeMenus => {
                    out.effects.push(HostEffect::RebuildNativeMenus);
                }
            }
        }
        out
    }
}
