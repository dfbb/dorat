//! `DoratAppDelegate` (`NSApplicationDelegate`) and `DoratWindowDelegate` (`NSWindowDelegate`).

use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;
use dispatch2::DispatchQueue;
use dorat_client::{TopBarMetrics, ViewportGeometry, WindowCommand};
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationTerminateReply, NSEvent,
    NSEventModifierFlags, NSEventType, NSWindow, NSWindowDelegate,
};
use objc2_foundation::{MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint};

use super::lifecycle::{
    apply_host_effects_at_depth_0, compute_window_visible, discard_ime_marked_text,
    entry_has_exit_banner, handle_power_event, handle_visibility_event, open_new_window,
    reconcile_status_anim_wake, render_window, sync_backing_scale_and_min_size,
};
use super::{
    WindowEntry, apply_window_cursor, register_app_defaults, save_all_window_geometries,
    save_window_geometry_now, schedule_debounced_geometry_save,
    sync_application_icon_for_active_window, with_app_state,
};

// ---------------------------------------------------------------------------
// DoratAppDelegate (NSApplicationDelegate)
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratAppDelegate"]
    pub(super) struct DoratAppDelegate;

    unsafe impl NSObjectProtocol for DoratAppDelegate {}

    unsafe impl NSApplicationDelegate for DoratAppDelegate {
        #[unsafe(method(applicationWillFinishLaunching:))]
        fn will_finish_launching(&self, _notification: &NSNotification) {
            register_app_defaults();
        }

        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if let Err(err) = open_new_window(mtm) {
                with_app_state(|state| {
                    state.launch_error = Some(err);
                });
                let app = NSApplication::sharedApplication(mtm);
                app.stop(None);
                // `-[NSApplication stop:]` only takes effect after the next event is dequeued.
                if let Some(wake_event) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    0,
                    0,
                    0,
                ) {
                    app.postEvent_atStart(&wake_event, true);
                }
                return;
            }
            // Defer activation onto the running main queue (matches Ghostty AppDelegate)
            // so AppKit's finishLaunching & IMK Mach port setup finish cleanly first.
            DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                }
            });
        }

        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _notification: &NSNotification) {
            handle_power_event(true);
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn supports_secure_restorable_state(&self, _app: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            let prompt_target = with_app_state(|state| {
                if state.app_quitting_confirmed || state.windows.is_empty() {
                    return None;
                }
                let target_id = state
                    .active_window_id
                    .filter(|id| state.windows.contains_key(id))
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get_mut(&target_id)?;
                if entry.runtime.is_remote() {
                    state.app_quitting_confirmed = true;
                    return None;
                }
                entry.coord.set_visible(true);
                Some((entry.window.clone(), Arc::clone(&entry.runtime)))
            })
            .flatten();

            if let Some((window, rt)) = prompt_target {
                if window.isMiniaturized() {
                    window.deminiaturize(None);
                }
                window.makeKeyAndOrderFront(None);
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                }
                rt.execute(WindowCommand::QuitGui);
                NSApplicationTerminateReply::TerminateCancel
            } else {
                NSApplicationTerminateReply::TerminateNow
            }
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _sender: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _sender: &NSApplication, has_visible: bool) -> bool {
            if !has_visible && let Some(mtm) = MainThreadMarker::new() {
                let _ = open_new_window(mtm);
            }
            true
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            save_all_window_geometries();
            with_app_state(|state| {
                state._power_monitor.take();
                state.notification_center.take();
                state._single_instance.take();
                for (_, entry) in state.windows.drain() {
                    entry.runtime.close();
                }
            });
        }
    }
);

impl DoratAppDelegate {
    pub(super) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

pub(super) fn entry_viewport_geometry(entry: &WindowEntry) -> ViewportGeometry {
    let bounds = entry.view.bounds();
    let m = entry.renderer.font_metrics();
    ViewportGeometry {
        window_size_pt: (bounds.size.width as f32, bounds.size.height as f32),
        cell_size_pt: (m.cell_w_pt(), m.cell_h_pt()),
        dpi_scale: 1.0,
    }
}

pub(super) fn entry_viewport_and_cell(entry: &WindowEntry) -> ((f32, f32), (f32, f32)) {
    let geom = entry_viewport_geometry(entry);
    let vp = geom.terminal_viewport_pt(
        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
        entry_has_exit_banner(entry),
    );
    (vp, geom.cell_size_pt)
}

// ---------------------------------------------------------------------------
// DoratWindowDelegate (NSWindowDelegate)
// ---------------------------------------------------------------------------

pub(super) struct WindowIdIvar {
    window_id: Cell<u64>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratWindowDelegate"]
    #[ivars = WindowIdIvar]
    pub(super) struct DoratWindowDelegate;

    unsafe impl NSObjectProtocol for DoratWindowDelegate {}

    unsafe impl NSWindowDelegate for DoratWindowDelegate {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            let effects = with_app_state(|state| {
                state.active_window_id = Some(wid);
                let entry = state.windows.get_mut(&wid)?;
                if compute_window_visible(&entry.window) {
                    entry.coord.set_visible(true);
                }
                let (sync_geom, effects) = entry.coord.on_focus_change(true);
                let mut geom = entry_viewport_geometry(entry);
                let cell = entry.committed_cell_pt_for_min_size();
                geom.cell_size_pt = cell;
                let vp = geom.terminal_viewport_pt(
                    TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                    entry_has_exit_banner(entry),
                );
                if sync_geom {
                    entry.runtime.set_viewport_geometry(geom);
                }
                entry.runtime.on_focus_change(true, vp, cell);
                Some(effects)
            })
            .flatten()
            .unwrap_or_default();
            apply_host_effects_at_depth_0(wid, effects, MainThreadMarker::new());
            render_window(wid, false);
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            let resign_info = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                let dir = entry.runtime.pointer_cancel();
                let _ = entry.runtime.pointer_leave();
                if dir.wake_animation {
                    reconcile_status_anim_wake(entry, Instant::now());
                }
                let was_hand = entry.coord.hand_cursor_active();
                let (sync_geom, _effects) = entry.coord.on_focus_change(false);
                let mut geom = entry_viewport_geometry(entry);
                let cell = entry.committed_cell_pt_for_min_size();
                geom.cell_size_pt = cell;
                let vp = geom.terminal_viewport_pt(
                    TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                    entry_has_exit_banner(entry),
                );
                if sync_geom {
                    entry.runtime.set_viewport_geometry(geom);
                }
                entry.runtime.on_focus_change(false, vp, cell);
                Some((entry.window.clone(), entry.view.clone(), was_hand))
            })
            .flatten();
            if let Some((win, view, was_hand)) = resign_info {
                discard_ime_marked_text(wid, &view);
                if was_hand {
                    win.invalidateCursorRectsForView(&view);
                    apply_window_cursor(false);
                }
            }
            render_window(wid, false);
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            schedule_debounced_geometry_save(wid);
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid)
                    && entry.coord.on_host_resize()
                {
                    let geom = entry_viewport_geometry(entry);
                    let vp = geom.terminal_viewport_pt(
                        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                        entry_has_exit_banner(entry),
                    );
                    entry.runtime.set_viewport_geometry(geom);
                    entry.runtime.on_window_resize(vp, geom.cell_size_pt);
                }
            });
            schedule_debounced_geometry_save(wid);
            render_window(wid, true);
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            sync_backing_scale_and_min_size(wid);
            render_window(wid, true);
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, false);
        }

        #[unsafe(method(windowDidMiniaturize:))]
        fn window_did_miniaturize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    entry.coord.set_visible(false);
                }
            });
        }

        #[unsafe(method(windowDidDeminiaturize:))]
        fn window_did_deminiaturize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowDidExpose:))]
        fn window_did_expose(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            sync_backing_scale_and_min_size(wid);
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            let wid = self.ivars().window_id.get();
            let prompt_rt = with_app_state(|state| {
                if state.app_quitting_confirmed || state.windows.len() > 1 {
                    return None;
                }
                let entry = state.windows.get_mut(&wid)?;
                if entry.runtime.is_remote() {
                    return None;
                }
                entry.coord.set_visible(true);
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = prompt_rt {
                rt.execute(WindowCommand::QuitGui);
                false
            } else {
                true
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            save_window_geometry_now(wid);
            // Detach IME / firstResponder BEFORE removing `wid` from `state.windows` so
            // AppKit/IMK callbacks never hit a torn-down view during window deallocation.
            let win_and_view = with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .map(|e| (e.window.clone(), e.view.clone()))
            })
            .flatten();
            if let Some((win, view)) = win_and_view {
                discard_ime_marked_text(wid, &view);
                win.makeFirstResponder(None);
            }
            let removed = with_app_state(|state| {
                if state.active_window_id == Some(wid) {
                    state.active_window_id = None;
                }
                let entry = state.windows.remove(&wid);
                if state.active_window_id.is_none() {
                    state.active_window_id = state.windows.keys().next().copied();
                }
                entry
            })
            .flatten();
            if let Some(entry) = removed {
                entry.runtime.close();
            }
            if let Some(mtm) = MainThreadMarker::new() {
                sync_application_icon_for_active_window(mtm);
            }
        }
    }
);

impl DoratWindowDelegate {
    pub(super) fn new(mtm: MainThreadMarker, window_id: u64) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(WindowIdIvar {
            window_id: Cell::new(window_id),
        });
        unsafe { msg_send![super(this), init] }
    }
}
