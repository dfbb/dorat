//! macOS window lifecycle, remote/local switch, timers, power, visibility, and rendering.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use dispatch2::{DispatchQueue, DispatchTime};
use dorat_client::{
    ClientRuntime, Endpoint, PlatformChrome, TopBarMetrics, WindowCommand, min_desktop_window_size,
};
use dorat_core::config::load_config_lenient;
use dorat_core::history_format::load_window_geometry;
use dorat_core::power::PowerPolicyUpdate;
use dorat_core::protocol::ClientKind;
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::workspace::TabId;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSAppearanceCustomization, NSApplication, NSBackingStoreType, NSBeep, NSColor, NSImage,
    NSPasteboardTypeFileURL, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSView, NSWindow, NSWindowOcclusionState, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{MainThreadMarker, NSArray, NSPoint, NSRange, NSRect, NSSize, NSString};
use objc2_quartz_core::CALayer;
use crate::coordinator::{
    FontWorkOutcome, FontWorkPlan, FrameInput, FramePlan, HostEffect, HostEffects,
    LocalEndpointPort, LocalSwitchOutcome, MinWindowSize, PresentOutcome, ScheduledTimer,
    SceneProbe, ThreadedLocalEndpointAdapter, TimerKind, TimerPlan, WindowCoordinator,
    finish_local_switch,
};
use crate::macos::metal::MetalRenderer;
use crate::macos::power::read_system_power_snapshot;
use crate::single_instance::SingleInstanceCmd;
use crate::window_state::{clamp_geometry_to_monitors, open_external_url, open_local_path};
use crate::{GuiEndpoint, GuiError};

use super::delegates::{DoratWindowDelegate, entry_viewport_geometry};
use super::menus::{rebuild_menus_for_window, rebuild_native_menus};
use super::view_input::DoratView;
use super::{
    AppState, DEFAULT_WINDOW_H, DEFAULT_WINDOW_W, DEFERRED_RETRY_NS, MenuSignature, WindowEntry,
    apply_window_cursor, collect_macos_monitors, handle_macos_paste, save_all_window_geometries,
    save_window_geometry_now, sync_application_icon_for_active_window, terminate_application,
    with_app_state, write_clipboard,
};

// ---------------------------------------------------------------------------
// Window Creation, Wake & Rendering
// ---------------------------------------------------------------------------

fn focus_existing_window(mtm: MainThreadMarker) -> Option<u64> {
    let existing = with_app_state(|state| {
        if state.windows.is_empty() {
            return None;
        }
        let id = state
            .active_window_id
            .filter(|wid| state.windows.contains_key(wid))
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get_mut(&id)?;
        entry.coord.set_visible(true);
        state.active_window_id = Some(id);
        Some((id, entry.window.clone()))
    })
    .flatten();

    if let Some((wid, win)) = existing {
        if win.isMiniaturized() {
            win.deminiaturize(None);
        }
        win.makeKeyAndOrderFront(None);
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        sync_application_icon_for_active_window(mtm);
        render_window(wid, true);
        return Some(wid);
    }
    None
}

pub(super) fn handle_single_instance_cmd(cmd: SingleInstanceCmd, mtm: MainThreadMarker) {
    match cmd {
        SingleInstanceCmd::Activate => {
            let _ = focus_existing_window(mtm);
        }
        SingleInstanceCmd::ConnectRemote { url, password } => {
            if let Some(wid) = focus_existing_window(mtm) {
                apply_switch_to_remote(wid, url, password, mtm);
            } else {
                // Arrived during cold launch before `applicationDidFinishLaunching:` created the
                // single window: switch initial launch target directly to remote mode.
                let menu_rebuild = with_app_state(|state| {
                    let endpoint = Endpoint::Remote { url, password };
                    state.opts.endpoint = GuiEndpoint::from(endpoint.clone());
                    state.endpoint = endpoint;
                    state.client_kind = ClientKind::RemoteDesktop;
                    let (cfg, _) = load_config_lenient(&state.opts.config_path);
                    let lang = cfg.resolved_language();
                    state.menu_workspace_ids.clear();
                    state.applied_menu_signature = Some(MenuSignature {
                        allow_stop_server: false,
                        can_reopen_closed_tab: false,
                        lang,
                        keybindings: cfg.keybindings.clone(),
                        workspaces: Vec::new(),
                    });
                    state
                        .menu_handler
                        .clone()
                        .map(|h| (h, cfg.keybindings, lang))
                })
                .flatten();
                if let Some((handler, keybindings, lang)) = menu_rebuild {
                    let app = NSApplication::sharedApplication(mtm);
                    let empty_icons: HashMap<u8, Retained<NSImage>> = HashMap::new();
                    rebuild_native_menus(
                        &app,
                        &handler,
                        &keybindings,
                        false,
                        false,
                        lang,
                        &[],
                        &empty_icons,
                        mtm,
                    );
                }
            }
        }
    }
}

fn apply_switch_to_remote(
    window_id: u64,
    url: NormalizedRemoteUrl,
    password: String,
    mtm: MainThreadMarker,
) {
    let runtime = with_app_state(|state| {
        let endpoint = Endpoint::Remote {
            url: url.clone(),
            password: password.clone(),
        };
        state.opts.endpoint = GuiEndpoint::from(endpoint.clone());
        state.endpoint = endpoint;
        state.client_kind = ClientKind::RemoteDesktop;
        let entry = state.windows.get_mut(&window_id)?;
        let _ = entry.coord.begin_remote_switch();
        Some(Arc::clone(&entry.runtime))
    })
    .flatten();

    if let Some(rt) = runtime {
        rt.switch_to_remote(url, password);
        rebuild_menus_for_window(window_id, mtm);
        sync_application_icon_for_active_window(mtm);
        render_window(window_id, true);
    }
}

fn apply_switch_to_local(window_id: u64, switch_seq: u64) {
    let info = with_app_state(|state| {
        let entry = state.windows.get(&window_id)?;
        Some((
            Arc::clone(&entry.runtime),
            state.opts.ensure_local_server.clone(),
            state.opts.state_dir.clone(),
        ))
    })
    .flatten();
    let Some((runtime, starter, state_dir)) = info else {
        return;
    };

    let adapter = ThreadedLocalEndpointAdapter::new(starter);
    let spawn_res = adapter.start_local(
        switch_seq,
        state_dir,
        Box::new(move |done_seq, result| {
            DispatchQueue::main().exec_async(move || {
                let mtm = MainThreadMarker::new();
                let outcome = with_app_state(|state| {
                    let entry = state.windows.get_mut(&window_id)?;
                    let outcome = entry.coord.complete_local_switch(done_seq, result);
                    match &outcome {
                        LocalSwitchOutcome::ApplyLocal { endpoint, .. } => {
                            if matches!(endpoint, Endpoint::Local { .. }) {
                                state.opts.endpoint = GuiEndpoint::from(endpoint.clone());
                            }
                            state.endpoint = endpoint.clone();
                            state.client_kind = ClientKind::LocalDesktop;
                            Some((Arc::clone(&entry.runtime), outcome))
                        }
                        LocalSwitchOutcome::Failed(_) => {
                            Some((Arc::clone(&entry.runtime), outcome))
                        }
                        LocalSwitchOutcome::Ignored => None,
                    }
                })
                .flatten();

                let Some((rt, outcome)) = outcome else {
                    return;
                };
                if let Some(effects) = finish_local_switch(&rt, outcome) {
                    apply_host_effects_at_depth_0(window_id, effects, mtm);
                    render_window(window_id, true);
                }
            });
        }),
    );

    if let Err(detail) = spawn_res {
        let outcome = with_app_state(|state| {
            let entry = state.windows.get_mut(&window_id)?;
            Some(
                entry
                    .coord
                    .complete_local_switch(switch_seq, Err(detail.clone())),
            )
        })
        .flatten();
        if let Some(outcome) = outcome {
            let _ = finish_local_switch(&runtime, outcome);
        }
    }
}

pub(super) fn open_new_window(mtm: MainThreadMarker) -> Result<u64, GuiError> {
    // Strict single-window foreground GUI: never open a 2nd window if one already exists;
    // deminiaturize and focus the existing window instead (handles OpenNewWindow, Dock reopen,
    // and single-instance Activate uniformly).
    if let Some(existing_id) = focus_existing_window(mtm) {
        return Ok(existing_id);
    }

    let (
        window_id,
        endpoint,
        client_kind,
        config_path,
        state_dir,
        history_dir,
        cascade_pt,
        cascade_index,
        initial_power_tier,
    ) = with_app_state(|state| {
        let id = state.next_window_id;
        state.next_window_id += 1;
        (
            id,
            state.endpoint.clone(),
            state.client_kind,
            state.opts.config_path.clone(),
            state.opts.state_dir.clone(),
            state.opts.history_dir.clone(),
            state.cascade_point,
            state.windows.len(),
            state.power_policy.tier(),
        )
    })
    .ok_or_else(|| GuiError::Platform("AppState not initialized".to_string()))?;

    let (local_config, _warnings) = load_config_lenient(&config_path);

    // Start connecting to the server and syncing StateSnapshot in parallel with Metal
    // shader compilation & font/icon atlas construction so Frame 1 already has all tabs loaded.
    let wake_pending = Arc::new(AtomicBool::new(false));
    let waker = make_window_waker(window_id, Arc::clone(&wake_pending));
    let runtime = Arc::new(
        ClientRuntime::spawn_with_state_dir(
            endpoint,
            client_kind,
            config_path,
            state_dir,
            local_config.clone(),
            waker,
        )
        .map_err(|e| GuiError::Client(e.to_string()))?,
    );

    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(DEFAULT_WINDOW_W, DEFAULT_WINDOW_H),
    );
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable
        | NSWindowStyleMask::FullSizeContentView;

    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setTitle(&NSString::from_str("dorat"));
    window.setTitlebarAppearsTransparent(true);
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    window.setMovableByWindowBackground(false);
    window.setAcceptsMouseMovedEvents(true);
    unsafe {
        window.setReleasedWhenClosed(false);
    }
    apply_window_opacity(&window, local_config.opacity);

    let mut scale_factor = (window.backingScaleFactor() as f32).max(1.0);
    let mut renderer = MetalRenderer::new_with_ui_font(
        &local_config.font_family,
        local_config.font_size,
        &local_config.ui_font_family,
        local_config.ui_font_size,
        scale_factor,
    )?;
    let mut metrics = renderer.font_metrics();
    let mut ui_metrics = renderer.ui_font_advance_metrics();

    let (min_w_pt, min_h_pt) = min_desktop_window_size(
        TopBarMetrics::for_ui_font_size(local_config.ui_font_size, true),
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        false,
    );
    let min_w = f64::from(min_w_pt.ceil());
    let min_h = f64::from(min_h_pt.ceil());

    let geom_path = history_dir.join("window.json");
    let saved_geom = match load_window_geometry(&geom_path) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(error = %e, path = %geom_path.display(), "ignoring corrupt window.json");
            None
        }
    };

    if let Some(saved) = saved_geom {
        let monitors = collect_macos_monitors(mtm);
        let clamped = clamp_geometry_to_monitors(&saved, &monitors, min_w, min_h, cascade_index);
        let target_frame = NSRect::new(
            NSPoint::new(clamped.x, clamped.y),
            NSSize::new(clamped.width, clamped.height),
        );
        window.setFrame_display(target_frame, false);
        if clamped.maximized && cascade_index == 0 && !window.isZoomed() {
            window.zoom(None);
        }
        // Re-sync DPI if the restored monitor has a different backing scale factor.
        let post_scale = (window.backingScaleFactor() as f32).max(1.0);
        if (post_scale - scale_factor).abs() > 0.01 {
            scale_factor = post_scale;
            if let Err(e) = renderer.rebuild_font(
                &local_config.font_family,
                local_config.font_size,
                scale_factor,
            ) {
                tracing::warn!(error = %e, "failed to rebuild font atlas for restored screen DPI");
            } else {
                metrics = renderer.font_metrics();
            }
            if let Err(e) = renderer.rebuild_ui_font(
                &local_config.ui_font_family,
                local_config.ui_font_size,
                scale_factor,
            ) {
                tracing::warn!(error = %e, "failed to rebuild UI font atlas for restored screen DPI");
            } else {
                ui_metrics = renderer.ui_font_advance_metrics();
            }
        }
    } else if cascade_pt.x == 0.0 && cascade_pt.y == 0.0 {
        window.center();
        let next_pt = window.cascadeTopLeftFromPoint(NSPoint::new(20.0, 20.0));
        with_app_state(|s| s.cascade_point = next_pt);
    } else {
        let next_pt = window.cascadeTopLeftFromPoint(cascade_pt);
        with_app_state(|s| s.cascade_point = next_pt);
    }

    // Layer-hosting NSView flush to (0,0) covering full window including transparent titlebar.
    let layer = CALayer::layer();
    layer.setContentsScale(f64::from(scale_factor));
    layer.setOpaque(local_config.opacity >= 1.0);
    layer.setContentsGravity(&NSString::from_str("topLeft"));

    let content_frame = window.contentRectForFrameRect(window.frame());
    let view = DoratView::new(
        mtm,
        window_id,
        NSRect::new(NSPoint::new(0.0, 0.0), content_frame.size),
    );
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    let dragged_types = unsafe {
        NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeString,
        ])
    };
    view.registerForDraggedTypes(&dragged_types);

    window.setContentView(Some(&view));
    let cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
    let coord = WindowCoordinator::new(PlatformChrome::MacOs, local_config, cell_pt);
    apply_min_window_size(&window, coord.min_window_size(false));

    let delegate = DoratWindowDelegate::new(mtm, window_id);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    window.makeFirstResponder(Some(&view));

    let is_dark = detect_dark_appearance(&view);
    runtime.set_appearance(is_dark);
    runtime.set_power_tier(initial_power_tier);
    runtime.set_ui_font_metrics_table(ui_metrics);

    let bounds = view.bounds();
    let geom = coord.viewport_geometry(
        (bounds.size.width as f32, bounds.size.height as f32),
        cell_pt,
        1.0,
    );
    let vp_pt = geom.terminal_viewport_pt(
        TopBarMetrics::for_ui_font_size(coord.config().ui_font_size, true),
        false,
    );
    runtime.set_viewport_geometry(geom);
    runtime.on_focus_change(true, vp_pt, cell_pt);

    let entry = WindowEntry {
        id: window_id,
        window: window.clone(),
        view,
        _delegate: delegate,
        layer,
        runtime,
        renderer,
        wake_pending,
        coord,
        preedit: String::new(),
        marked_selected: NSRange::new(0, 0),
        ime_handled_keydown: false,
        key_text_accumulator: None,
        last_chrome: None,
        last_ime_cursor_rect: None,
        drag_last_mouse: None,
    };

    with_app_state(|state| {
        state.windows.insert(window_id, entry);
        state.active_window_id = Some(window_id);
    });

    window.makeKeyAndOrderFront(None);
    sync_application_icon_for_active_window(mtm);
    render_window(window_id, true);

    Ok(window_id)
}

fn make_window_waker(window_id: u64, wake_pending: Arc<AtomicBool>) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        if !wake_pending.swap(true, Ordering::SeqCst) {
            DispatchQueue::main().exec_async(move || {
                process_window_wake(window_id);
            });
        }
    })
}

/// Schedules a single coalesced one-shot main-queue wakeup after ~1 vsync (8ms) when all
/// `IOSurface` slots are currently held by Metal/WindowServer. Zero timers run while idle.
fn schedule_deferred_retry(window_id: u64, wake_pending: Arc<AtomicBool>) {
    let when = DispatchTime::NOW.time(DEFERRED_RETRY_NS);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                e.coord.on_timer(TimerKind::DeferredRetry, None, None)
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        with_app_state(|state| {
            if let Some(e) = state.windows.get_mut(&window_id) {
                let _ = e.coord.on_timer(TimerKind::DeferredRetry, None, None);
            }
        });
    }
}

/// Schedules a single coalesced one-shot main-queue wakeup for DEC Mode 2026 Synchronized Output
/// hold expiration (clamped to `1ms..=160ms`).
fn schedule_sync_hold_wake(window_id: u64, wake_pending: Arc<AtomicBool>, deadline: Instant) {
    let delay_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .clamp(1, 160) as i64;
    let when = DispatchTime::NOW.time(delay_ms * 1_000_000);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                e.coord.on_timer(TimerKind::SyncHold, None, None)
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        with_app_state(|state| {
            if let Some(e) = state.windows.get_mut(&window_id) {
                let _ = e.coord.on_timer(TimerKind::SyncHold, None, None);
            }
        });
    }
}

/// Schedules a coalesced one-shot main-queue wakeup for animated tab status icons or active
/// modal countdowns (`ConfirmQuit`).
fn schedule_status_anim_wake(
    window_id: u64,
    wake_pending: Arc<AtomicBool>,
    timer: ScheduledTimer,
) {
    let delay_ms = timer
        .deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .clamp(1, 1000) as i64;
    let seq = timer.seq;
    let when = DispatchTime::NOW.time(delay_ms * 1_000_000);
    let _ = DispatchQueue::main().after(when, move || {
        let should_wake = with_app_state(|state| {
            let Some(e) = state.windows.get_mut(&window_id) else {
                return false;
            };
            let anim = e.runtime.next_animation_delay_ms();
            let modal = e.runtime.next_modal_timer_delay_ms();
            e.coord.on_timer(TimerKind::StatusAnim { seq }, anim, modal)
        })
        .unwrap_or(false);
        if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
            process_window_wake(window_id);
        }
    });
}

pub(super) fn reconcile_status_anim_wake(entry: &mut WindowEntry, now: Instant) {
    let mut timers = TimerPlan::default();
    let anim = entry.runtime.next_animation_delay_ms_at(now);
    let modal = entry.runtime.next_modal_timer_delay_ms_at(now);
    entry
        .coord
        .reconcile_status_anim_timer(now, anim, modal, &mut timers);
    if let Some(timer) = timers.status_anim {
        schedule_status_anim_wake(entry.id, Arc::clone(&entry.wake_pending), timer);
    }
}

/// Schedules a coalesced one-shot wakeup for continuous frame pacing in `Reduced`/`Saver` tiers.
fn schedule_frame_pace_wake(
    window_id: u64,
    wake_pending: Arc<AtomicBool>,
    timer: ScheduledTimer,
) {
    let delay_ns = timer
        .deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .clamp(1_000_000, 100_000_000) as i64;
    let seq = timer.seq;
    let when = DispatchTime::NOW.time(delay_ns);
    let _ = DispatchQueue::main().after(when, move || {
        let should_wake = with_app_state(|state| {
            let Some(e) = state.windows.get_mut(&window_id) else {
                return false;
            };
            e.coord.on_timer(TimerKind::FramePace { seq }, None, None)
        })
        .unwrap_or(false);
        if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
            process_window_wake(window_id);
        }
    });
}

fn apply_timer_plan(window_id: u64, wake_pending: &Arc<AtomicBool>, timers: TimerPlan) {
    if let Some(timer) = timers.frame_pace {
        schedule_frame_pace_wake(window_id, Arc::clone(wake_pending), timer);
    }
    if let Some(deadline) = timers.sync_hold_deadline {
        schedule_sync_hold_wake(window_id, Arc::clone(wake_pending), deadline);
    }
    if let Some(timer) = timers.status_anim {
        schedule_status_anim_wake(window_id, Arc::clone(wake_pending), timer);
    }
}

fn apply_power_policy_update_locked(state: &mut AppState, upd: PowerPolicyUpdate, now: Instant) {
    state.power_debounce_seq = state.power_debounce_seq.wrapping_add(1);
    if let Some(deadline) = upd.debounce_deadline {
        let seq = state.power_debounce_seq;
        let remaining = deadline.saturating_duration_since(now);
        let delay_ns = (remaining.as_nanos() as i64).clamp(1_000_000, 10_000_000_000);
        let when = DispatchTime::NOW.time(delay_ns);
        let _ = DispatchQueue::main().after(when, move || {
            let flush_now = Instant::now();
            with_app_state(|s| {
                if s.power_debounce_seq != seq {
                    return;
                }
                let flushed = s.power_policy.flush_debounce(flush_now);
                apply_power_policy_update_locked(s, flushed, flush_now);
            });
        });
    }

    if upd.tier_changed {
        for entry in state.windows.values_mut() {
            entry.runtime.set_power_tier(upd.tier);
            reconcile_status_anim_wake(entry, now);
        }
    }
}

pub(super) fn handle_power_event(immediate: bool) {
    let now = Instant::now();
    let snap = read_system_power_snapshot();
    with_app_state(|state| {
        let upd = if immediate {
            state.power_policy.apply_immediate(snap)
        } else {
            state.power_policy.update_snapshot(snap, now)
        };
        apply_power_policy_update_locked(state, upd, now);
    });
}

pub(super) fn focus_tab_from_notification(tab_id: TabId) {
    let target = with_app_state(|state| {
        let wid = state
            .active_window_id
            .filter(|id| state.windows.contains_key(id))
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get_mut(&wid)?;
        entry.coord.set_visible(true);
        entry.coord.request_bypass_frame_pace();
        Some((entry.window.clone(), Arc::clone(&entry.runtime)))
    })
    .flatten();

    if let Some((window, rt)) = target {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
        window.makeKeyAndOrderFront(None);
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
        rt.execute(WindowCommand::SelectTab(tab_id));
    }
}

/// Schedules an asynchronous main-queue render wakeup for IMK callbacks (`insertText:`,
/// `setMarkedText:`, `unmarkText`) invoked outside `keyDown:` so Metal/IOSurface work
/// never blocks an active InputMethodKit Mach port reply.
pub(super) fn schedule_async_window_render(window_id: u64) {
    let wake_pending = with_app_state(|state| {
        state
            .windows
            .get(&window_id)
            .map(|e| Arc::clone(&e.wake_pending))
    })
    .flatten();
    if let Some(wake_pending) = wake_pending
        && !wake_pending.swap(true, Ordering::SeqCst)
    {
        DispatchQueue::main().exec_async(move || {
            process_window_wake(window_id);
        });
    }
}

/// Clears any in-flight IME preedit state on `window_id` and notifies AppKit's
/// `NSTextInputContext` to discard marked text. MUST be called outside `with_app_state`.
pub(super) fn discard_ime_marked_text(window_id: u64, view: &DoratView) {
    let (had_preedit, rt) = with_app_state(|state| {
        let Some(entry) = state.windows.get_mut(&window_id) else {
            return (false, None);
        };
        let had = !entry.preedit.is_empty();
        entry.preedit.clear();
        entry.marked_selected = NSRange::new(0, 0);
        (had, Some(Arc::clone(&entry.runtime)))
    })
    .unwrap_or((false, None));
    let cleared_modal = rt.is_some_and(|r| r.clear_text_preedit());
    if had_preedit
        && let Some(ctx) = view.inputContext()
    {
        ctx.discardMarkedText();
    }
    if had_preedit || cleared_modal {
        schedule_async_window_render(window_id);
    }
}

/// Enforces the desktop `80×25` unscaled minimum content size for the active font metrics
/// (plus topbar, terminal padding, and optional exit banner), enlarging the window smoothly
/// if its current content area is smaller (e.g., after Cmd+ font size increase).
///
/// MUST be invoked outside `with_app_state` because `NSWindow::setContentSize` can
/// synchronously trigger `windowDidResize:`.
fn apply_min_window_size(window: &NSWindow, min: MinWindowSize) {
    let min_w = f64::from(min.min_w_pt.ceil());
    let min_h = f64::from(min.min_h_pt.ceil());
    window.setContentMinSize(NSSize::new(min_w, min_h));

    let cur_size = window
        .contentView()
        .map(|v| v.bounds().size)
        .unwrap_or_else(|| window.contentRectForFrameRect(window.frame()).size);
    if cur_size.width + 0.01 < min_w || cur_size.height + 0.01 < min_h {
        window.setContentSize(NSSize::new(
            cur_size.width.max(min_w),
            cur_size.height.max(min_h),
        ));
    }
}

pub(super) fn apply_host_effects_at_depth_0(
    window_id: u64,
    effects: HostEffects,
    mtm: Option<MainThreadMarker>,
) {
    for effect in effects {
        match effect {
            HostEffect::ApplyMinWindowSize(min) => {
                let win = with_app_state(|state| {
                    state.windows.get(&window_id).map(|e| e.window.clone())
                })
                .flatten();
                if let Some(window) = win {
                    apply_min_window_size(&window, min);
                }
            }
            HostEffect::ApplyWindowOpacity(opacity) => {
                let target = with_app_state(|state| {
                    state
                        .windows
                        .get(&window_id)
                        .map(|e| (e.window.clone(), e.layer.clone()))
                })
                .flatten();
                if let Some((window, layer)) = target {
                    apply_window_opacity(&window, opacity);
                    layer.setOpaque(opacity >= 0.999);
                }
            }
            HostEffect::ApplyDwmDarkMode => {}
            HostEffect::SyncViewportResize { has_exit_banner } => {
                with_app_state(|state| {
                    if let Some(entry) = state.windows.get(&window_id)
                        && entry.coord.preview_font_family().is_none()
                    {
                        let geom = entry_viewport_geometry(entry);
                        let vp = geom.terminal_viewport_pt(
                            TopBarMetrics::for_ui_font_size(
                                entry.coord.config().ui_font_size,
                                true,
                            ),
                            has_exit_banner,
                        );
                        entry.runtime.set_viewport_geometry(geom);
                        entry.runtime.on_window_resize(vp, geom.cell_size_pt);
                    }
                });
            }
            HostEffect::CopyClipboard(text) => write_clipboard(&text),
            HostEffect::Notify {
                tab_id,
                title,
                subtitle,
                body,
                slot_id,
            } => {
                if let Some(mtm) = mtm {
                    with_app_state(|state| {
                        if let Some(center) = state.notification_center.as_ref() {
                            center.deliver(
                                mtm,
                                &tab_id,
                                &title,
                                subtitle.as_deref(),
                                &body,
                                slot_id.as_deref(),
                            );
                        }
                    });
                }
            }
            HostEffect::WithdrawNotifications(slot_ids) => {
                with_app_state(|state| {
                    if let Some(center) = state.notification_center.as_ref() {
                        center.withdraw(&slot_ids);
                    }
                });
            }
            HostEffect::Bell => NSBeep(),
            HostEffect::OpenConfigFile(path) => match Command::new("/usr/bin/open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "failed to open config file");
                }
            },
            HostEffect::OpenExternalUrl(url) => {
                if let Err(e) = open_external_url(&url) {
                    tracing::warn!(error = %e, url = %url, "failed to open external URL");
                }
            }
            HostEffect::OpenLocalPath(path) => {
                if let Err(err) = open_local_path(&path) {
                    tracing::warn!(path = %path.display(), error = %err, "failed to open local path");
                }
            }
            HostEffect::RequestFontList => fulfill_font_list_request(window_id),
            HostEffect::RequestAllFontList => fulfill_all_font_list_request(window_id),
            HostEffect::SetCursorHand(hand) => {
                let cursor_target = with_app_state(|state| {
                    let entry = state.windows.get_mut(&window_id)?;
                    let changed = entry.coord.set_hand_cursor_active(hand);
                    Some((entry.window.clone(), entry.view.clone(), changed))
                })
                .flatten();
                if let Some((win, view, changed)) = cursor_target {
                    if changed {
                        win.invalidateCursorRectsForView(&view);
                    }
                    apply_window_cursor(hand);
                }
            }
            HostEffect::ParkRemoteTransport => {
                if let Some(rt) =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| Arc::clone(&e.runtime)))
                        .flatten()
                {
                    rt.park_remote();
                }
            }
            HostEffect::SwitchToRemote { url, password } => {
                if let Some(mtm) = mtm {
                    apply_switch_to_remote(window_id, url, password, mtm);
                }
            }
            HostEffect::SwitchToLocal { switch_seq } => {
                apply_switch_to_local(window_id, switch_seq);
            }
            HostEffect::RebuildNativeMenus => {
                if let Some(mtm) = mtm {
                    rebuild_menus_for_window(window_id, mtm);
                }
            }
            HostEffect::OpenNewWindow => {
                if let Some(mtm) = mtm
                    && let Err(e) = open_new_window(mtm)
                {
                    tracing::error!(error = %e, "failed to open new window");
                }
            }
            HostEffect::MinimizeWindow => {
                if let Some(mtm) = mtm {
                    sync_application_icon_for_active_window(mtm);
                }
                let win =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone()))
                        .flatten();
                if let Some(w) = win {
                    w.miniaturize(None);
                }
            }
            HostEffect::CloseWindow => {
                save_window_geometry_now(window_id);
                let win =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone()))
                        .flatten();
                if let Some(w) = win {
                    w.performClose(None);
                }
            }
            HostEffect::NextWindow => {
                let next = with_app_state(|s| {
                    if s.windows.len() <= 1 {
                        return None;
                    }
                    let mut ids: Vec<u64> = s.windows.keys().copied().collect();
                    ids.sort_unstable();
                    let idx = ids.iter().position(|&id| id == window_id).unwrap_or(0);
                    let next_id = ids[(idx + 1) % ids.len()];
                    s.windows.get(&next_id).map(|e| e.window.clone())
                })
                .flatten();
                if let Some(w) = next {
                    w.makeKeyAndOrderFront(None);
                }
            }
            HostEffect::ToggleFullscreen => {
                let win =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone()))
                        .flatten();
                if let Some(w) = win {
                    w.toggleFullScreen(None);
                }
            }
            HostEffect::RequestPaste { escaped } => {
                let rt = with_app_state(|s| {
                    s.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))
                })
                .flatten();
                if let Some(rt) = rt {
                    handle_macos_paste(&rt, escaped);
                }
            }
            HostEffect::QuitApp => {
                if let Some(mtm) = mtm {
                    save_all_window_geometries();
                    terminate_application(mtm);
                }
            }
            HostEffect::SyncAppIcon => {
                if let Some(mtm) = mtm {
                    sync_application_icon_for_active_window(mtm);
                }
            }
        }
    }
}

pub(super) fn entry_has_exit_banner(entry: &WindowEntry) -> bool {
    entry.runtime.active_tab_has_exit_banner()
}

pub(super) fn compute_window_visible(window: &NSWindow) -> bool {
    !window.isMiniaturized()
        && window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible)
}

pub(super) fn handle_visibility_event(wid: u64, force_repaint: bool) {
    let (should_wake, became_visible) = with_app_state(|state| {
        let Some(entry) = state.windows.get_mut(&wid) else {
            return (false, false);
        };
        let visible = compute_window_visible(&entry.window);
        let (wake_wanted, became_visible) =
            entry.coord.on_visibility_change(visible, force_repaint);
        let wake = wake_wanted && !entry.wake_pending.swap(true, Ordering::SeqCst);
        (wake, became_visible)
    })
    .unwrap_or((false, false));

    if became_visible {
        handle_power_event(true);
    }
    if should_wake {
        DispatchQueue::main().exec_async(move || {
            process_window_wake(wid);
        });
    }
}

pub(super) fn sync_backing_scale_and_min_size(wid: u64) {
    let resize_info = with_app_state(|state| {
        let entry = state.windows.get_mut(&wid)?;
        let new_scale = (entry.window.backingScaleFactor() as f32).max(1.0);
        let old_scale = entry.renderer.font_metrics().scale_factor;
        if (new_scale - old_scale).abs() <= 0.01 {
            return None;
        }
        let family = entry.coord.effective_font_family().to_string();
        let font_size = entry.coord.config().font_size;
        let ui_font_size = entry.coord.config().ui_font_size;
        if let Err(e) = entry.renderer.rebuild_font(&family, font_size, new_scale) {
            tracing::warn!(error = %e, "failed to rebuild font atlas on DPI change");
            return None;
        }
        let ui_family = entry.coord.effective_ui_font_family().to_string();
        let ui_metrics_update =
            match entry.renderer.rebuild_ui_font(&ui_family, ui_font_size, new_scale) {
                Ok(()) => {
                    let ui_m = entry.renderer.ui_font_advance_metrics();
                    Some((Arc::clone(&entry.runtime), ui_m))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to rebuild UI font atlas on DPI change");
                    None
                }
            };
        entry.layer.setContentsScale(f64::from(new_scale));
        entry.coord.mark_needs_surface_repaint();
        if entry.coord.preview_font_family().is_some() {
            entry.coord.set_preview_resized_dirty(true);
        } else {
            let metrics = entry.renderer.font_metrics();
            entry
                .coord
                .set_committed_cell_pt((metrics.cell_w_pt(), metrics.cell_h_pt()));
        }
        let has_exit_banner = entry_has_exit_banner(entry);
        let effects = entry.coord.reconcile_viewport(has_exit_banner);
        Some((effects, ui_metrics_update))
    })
    .flatten();

    if let Some((effects, ui_metrics_update)) = resize_info {
        if let Some((rt, ui_m)) = ui_metrics_update {
            rt.set_ui_font_metrics_table(ui_m);
        }
        apply_host_effects_at_depth_0(wid, effects, None);
    }
}

fn apply_window_opacity(window: &NSWindow, opacity: f32) {
    if opacity < 0.999 {
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
    } else {
        window.setOpaque(true);
    }
}

pub(super) fn detect_dark_appearance(view: &NSView) -> bool {
    let appearance = view.effectiveAppearance();
    let name = appearance.name().to_string();
    name.contains("Dark")
}

fn process_window_wake(window_id: u64) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    // Dekker-safe SeqCst: clear `wake_pending` strictly BEFORE reading actions and `dirty_gen`.
    let plan = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        entry.wake_pending.store(false, Ordering::SeqCst);
        let actions = entry.runtime.poll_actions();
        let m = entry.renderer.font_metrics();
        Some(entry.coord.plan_wake(actions, (m.cell_w_pt(), m.cell_h_pt())))
    })
    .flatten();

    let Some(plan) = plan else {
        return;
    };

    apply_host_effects_at_depth_0(window_id, plan.pre_effects, Some(mtm));

    if let Some(font_work) = plan.font_work {
        execute_font_work(window_id, font_work, mtm);
    }

    apply_host_effects_at_depth_0(window_id, plan.post_effects, Some(mtm));
    if plan.exits {
        return;
    }

    sync_application_icon_for_active_window(mtm);
    render_window(window_id, false);
}

fn fulfill_font_list_request(window_id: u64) {
    let info = with_app_state(|state| {
        let rt = state.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))?;
        Some((rt, state.cached_monospace_fonts.clone()))
    })
    .flatten();
    let Some((rt, cached)) = info else {
        return;
    };
    if let Some(fonts) = cached {
        rt.set_available_fonts(fonts);
        return;
    }
    std::thread::spawn(move || {
        let fonts = crate::macos::font::enumerate_monospace_fonts();
        rt.set_available_fonts(fonts.clone());
        DispatchQueue::main().exec_async(move || {
            with_app_state(|state| {
                state.cached_monospace_fonts = Some(fonts);
            });
        });
    });
}

fn fulfill_all_font_list_request(window_id: u64) {
    let info = with_app_state(|state| {
        let rt = state.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))?;
        Some((rt, state.cached_all_fonts.clone()))
    })
    .flatten();
    let Some((rt, cached)) = info else {
        return;
    };
    if let Some(fonts) = cached {
        rt.set_available_all_fonts(fonts);
        return;
    }
    std::thread::spawn(move || {
        let fonts = crate::macos::font::enumerate_all_fonts();
        rt.set_available_all_fonts(fonts.clone());
        DispatchQueue::main().exec_async(move || {
            with_app_state(|state| {
                state.cached_all_fonts = Some(fonts);
            });
        });
    });
}

/// Applies live click-preview font changes locally in `MetalRenderer` WITHOUT calling
/// `apply_min_window_size` or sending `ResizeTab` to the server. When preview ends
/// (`preview_opt == None` without a coalesced `ConfigChanged`), restores the committed font
/// metrics and re-syncs `on_window_resize` once if the window was resized while previewing.
fn execute_font_work(window_id: u64, plan: FontWorkPlan, mtm: MainThreadMarker) {
    let commit_out = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        let scale = (entry.window.backingScaleFactor() as f32).max(1.0);

        let mut outcome = FontWorkOutcome::default();
        let ui_metrics_update = if let Some(ref ui_req) = plan.ui_font {
            match entry
                .renderer
                .rebuild_ui_font(&ui_req.family, ui_req.size_pt, scale)
            {
                Ok(()) => {
                    let ui_m = entry.renderer.ui_font_advance_metrics();
                    Some((Arc::clone(&entry.runtime), ui_m))
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        font = %ui_req.family,
                        "failed to rebuild CoreText UI font atlas"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(ref term_req) = plan.terminal_font {
            match entry
                .renderer
                .rebuild_font(&term_req.family, term_req.size_pt, scale)
            {
                Ok(()) => {
                    let m = entry.renderer.font_metrics();
                    outcome.terminal_cell_pt = Some((m.cell_w_pt(), m.cell_h_pt()));
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        font = %term_req.family,
                        "failed to rebuild CoreText font atlas"
                    );
                }
            }
        } else if plan.had_preview_resize && entry.coord.preview_font_family().is_none() {
            let m = entry.renderer.font_metrics();
            outcome.terminal_cell_pt = Some((m.cell_w_pt(), m.cell_h_pt()));
        }

        let has_exit_banner = entry_has_exit_banner(entry);
        let mut effects = HostEffects::new();
        entry
            .coord
            .commit_font_work(&plan, outcome, has_exit_banner, &mut effects);

        if plan.power_mode_changed {
            let power_mode = entry.coord.config().power_saving_mode;
            if state.power_policy.mode() != power_mode {
                let now = Instant::now();
                let upd = state.power_policy.set_mode(power_mode);
                apply_power_policy_update_locked(state, upd, now);
            }
        }

        Some((ui_metrics_update, effects))
    })
    .flatten();

    if let Some((ui_metrics_update, effects)) = commit_out {
        if let Some((rt, ui_m)) = ui_metrics_update {
            rt.set_ui_font_metrics_table(ui_m);
        }
        apply_host_effects_at_depth_0(window_id, effects, Some(mtm));
    }
}

pub(super) fn render_window(window_id: u64, force: bool) {
    let plan_out = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        let gpu_error_repaint = entry.renderer.take_gpu_error_repaint();
        let bounds = entry.view.bounds();
        let win_w = (bounds.size.width as f32).max(1.0);
        let win_h = (bounds.size.height as f32).max(1.0);
        let metrics = entry.renderer.font_metrics();
        let dpi_scale = metrics.scale_factor;
        let cell_w_pt = metrics.cell_w_pt();
        let cell_h_pt = metrics.cell_h_pt();
        let preedit = if entry.preedit.is_empty() {
            None
        } else {
            Some(entry.preedit.as_str())
        };

        let now = Instant::now();
        let render_key = entry.runtime.make_render_key_at(
            PlatformChrome::MacOs,
            win_w,
            win_h,
            dpi_scale,
            cell_w_pt,
            cell_h_pt,
            preedit,
            now,
        );
        let input = FrameInput {
            win_size_pt: (win_w, win_h),
            cell_size_pt: (cell_w_pt, cell_h_pt),
            dpi_scale,
            dirty_gen: entry.runtime.dirty_gen(),
            render_key,
            force,
            gpu_error_repaint,
            min_frame_interval_ms: entry.runtime.power_tier().targets().min_frame_interval_ms,
            anim_delay_ms: entry.runtime.next_animation_delay_ms_at(now),
            modal_timer_delay_ms: entry.runtime.next_modal_timer_delay_ms_at(now),
        };
        let submitted_gen = entry.coord.submitted_gen();
        let submitted_key = entry.coord.submitted_key().cloned();
        let runtime = Arc::clone(&entry.runtime);

        let frame_plan = entry.coord.plan_frame(input, now, |force_prepare, is_retry| {
            let probe_now = if is_retry { Instant::now() } else { now };
            match runtime.prepare_scene_at(
                PlatformChrome::MacOs,
                win_w,
                win_h,
                dpi_scale,
                cell_w_pt,
                cell_h_pt,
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
                        && let Some(deadline) = runtime.sync_hold_deadline_at(probe_now)
                    {
                        SceneProbe::HeldUntil(deadline)
                    } else {
                        SceneProbe::Empty
                    }
                }
            }
        });

        match frame_plan {
            FramePlan::Skip(mut timers) => {
                if timers.tick_modal_timers {
                    entry.runtime.tick_modal_timers_at(now);
                    let anim = entry.runtime.next_animation_delay_ms_at(now);
                    let modal = entry.runtime.next_modal_timer_delay_ms_at(now);
                    entry
                        .coord
                        .reconcile_status_anim_timer(now, anim, modal, &mut timers);
                }
                Some((
                    Arc::clone(&entry.wake_pending),
                    timers,
                    false,
                    HostEffects::new(),
                    false,
                ))
            }
            FramePlan::Present { ticket, scene } => {
                // Read explicit logical-pt IME candidate rect directly from SceneFrame
                // (covers topbar InlineTabRename, modal fields, and terminal cursor).
                entry.last_ime_cursor_rect = scene.ime_cursor_rect;
                entry.last_chrome = Some(scene.chrome.clone());

                let opaque = entry.coord.config().opacity >= 0.999;
                let deferred_wake = make_window_waker(entry.id, Arc::clone(&entry.wake_pending));
                let outcome = match entry
                    .renderer
                    .render_to_layer(&scene, &entry.layer, opaque, Some(deferred_wake))
                {
                    Ok(true) => PresentOutcome::Presented,
                    Ok(false) => PresentOutcome::DeferredBusy,
                    Err(e) => {
                        tracing::warn!(error = %e, "Metal render_to_layer failed");
                        PresentOutcome::DeferredBusy
                    }
                };
                let commit_now = Instant::now();
                let anim = entry.runtime.next_animation_delay_ms_at(commit_now);
                let modal = entry.runtime.next_modal_timer_delay_ms_at(commit_now);
                let committed = entry
                    .coord
                    .commit_frame(ticket, outcome, commit_now, anim, modal);
                Some((
                    Arc::clone(&entry.wake_pending),
                    committed.timers,
                    committed.schedule_deferred_retry,
                    committed.host_effects,
                    true,
                ))
            }
        }
    })
    .flatten();

    if let Some((wake_pending, timers, deferred_retry, host_effects, did_present_attempt)) =
        plan_out
    {
        apply_timer_plan(window_id, &wake_pending, timers);
        if deferred_retry {
            schedule_deferred_retry(window_id, wake_pending);
        }
        apply_host_effects_at_depth_0(window_id, host_effects, MainThreadMarker::new());
        if did_present_attempt && let Some(mtm) = MainThreadMarker::new() {
            sync_application_icon_for_active_window(mtm);
        }
    }
}
