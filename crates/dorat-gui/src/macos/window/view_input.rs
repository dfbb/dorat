//! `DoratView` (`NSView` + `NSTextInputClient`), pointer/IME routing, and macOS key mapping.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;
use dorat_client::{
    KeyDownInput, KeyOutcome, PointerButtonEvent, PointerScrollEvent, PointerWindowOp, RectF,
    TopBarMetrics,
};
use dorat_core::keybindings::{KeyCode, KeyMods};
use dorat_vt::{KeyAction, KeyInput, Mods, MouseButton};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSCursor, NSDragOperation, NSDraggingDestination, NSDraggingInfo, NSEvent, NSEventModifierFlags,
    NSEventType, NSPasteboardTypeFileURL, NSPasteboardTypePNG, NSPasteboardTypeString,
    NSPasteboardTypeTIFF, NSTextInputClient, NSTrackingRectTag, NSView, NSWindow,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound,
    NSObjectProtocol, NSPoint, NSRange, NSRangePointer, NSRect, NSSize, NSString, NSUInteger,
    NSUserDefaults,
};

use super::delegates::entry_viewport_and_cell;
use super::lifecycle::{
    detect_dark_appearance, discard_ime_marked_text, reconcile_status_anim_wake, render_window,
    schedule_async_window_render,
};
use super::{
    PasteboardReadMode, apply_window_cursor, extract_macos_pasteboard_payload,
    handle_macos_paste, macos_pasteboard_has_content, with_app_state,
};

// ---------------------------------------------------------------------------
// DoratView (NSView + NSTextInputClient)
// ---------------------------------------------------------------------------

pub(super) struct DoratViewIvars {
    window_id: Cell<u64>,
    tracking_rect_tag: Cell<NSTrackingRectTag>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratView"]
    #[ivars = DoratViewIvars]
    pub(super) struct DoratView;

    unsafe impl NSObjectProtocol for DoratView {}

    impl DoratView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            let wid = self.ivars().window_id.get();
            discard_ime_marked_text(wid, self);
            true
        }

        // Prevent NSThemeFrame from initiating a competing titlebar drag on tabs/buttons/terminal
        // inside FullSizeContentView; blank drag-gap clicks start native WindowServer drags via
        // `NSWindow::performWindowDragWithEvent:` in `mouseDown:`.
        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            unsafe {
                let _: () = msg_send![super(self), viewDidMoveToWindow];
            }
            self.refresh_tracking_rect();
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            self.refresh_tracking_rect();
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.discardCursorRects();
            let wid = self.ivars().window_id.get();
            let hand = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| e.coord.hand_cursor_active())
            })
            .unwrap_or(false);
            let cursor = if hand {
                NSCursor::pointingHandCursor()
            } else {
                NSCursor::arrowCursor()
            };
            self.addCursorRect_cursor(self.bounds(), &cursor);
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let hand = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| e.coord.hand_cursor_active())
            })
            .unwrap_or(false);
            apply_window_cursor(hand);
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            let wid = self.ivars().window_id.get();
            let dark = detect_dark_appearance(self);
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&wid) {
                    entry.runtime.set_appearance(dark);
                }
            });
            render_window(wid, false);
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let key_mods = nsevent_mods_to_key_mods(event.modifierFlags());
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&wid)
                    && entry.preedit.is_empty()
                {
                    entry.runtime.on_modifiers_changed(key_mods);
                }
            });
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            (|| -> bool {
            if event.r#type() != NSEventType::KeyDown || event.timestamp() == 0.0 {
                return false;
            }
            let Some(window) = self.window() else {
                return false;
            };
            if !window.isKeyWindow() {
                return false;
            }
            let is_first_responder = window
                .firstResponder()
                .is_some_and(|fr| std::ptr::eq(Retained::as_ptr(&fr).cast::<u8>(), (self as *const Self).cast::<u8>()));
            if !is_first_responder {
                return false;
            }
            let wid = self.ivars().window_id.get();
            let flags = event.modifierFlags();
            let key_mods = nsevent_mods_to_key_mods(flags);
            let key_code = macos_event_to_key_code(event);
            let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
            let Some((rt, has_marked)) = with_app_state(|s| {
                let e = s.windows.get_mut(&wid)?;
                e.coord.request_bypass_frame_pace();
                Some((Arc::clone(&e.runtime), !e.preedit.is_empty()))
            })
            .flatten() else {
                return false;
            };

            let sigint_key_input =
                if key_mods == KeyMods::CTRL && key_code == Some(KeyCode::Char('c')) {
                    let mods = nsevent_mods_to_ghostty(flags);
                    Some(build_key_input(event, KeyAction::Press, ghostty_key, mods, false))
                } else {
                    None
                };

            // Single-lock dispatch collapsing bare-key preflight (CJK IME), shortcut recording,
            // text-field capture, modal/menu routing, keybindings, and bare Ctrl+C SIGINT fallback.
            match rt.handle_key_down(KeyDownInput {
                mods: key_mods,
                key: key_code,
                is_macos: true,
                is_key_equivalent: true,
                has_marked_text: has_marked,
                physical_key: ghostty_key as u32,
                key_input: sigint_key_input,
             option_meta: None }) {
                KeyOutcome::RequestPaste { escaped } => {
                    discard_ime_marked_text(wid, self);
                    handle_macos_paste(&rt, escaped);
                    true
                }
                KeyOutcome::Consumed => {
                    discard_ime_marked_text(wid, self);
                    true
                }
                KeyOutcome::TextInput | KeyOutcome::PassThrough => false,
            }
            })()
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let flags = event.modifierFlags();
            let mods = nsevent_mods_to_ghostty(flags);
            let key_mods = nsevent_mods_to_key_mods(flags);
            let key_code = event.keyCode();
            let ghostty_key = macos_keycode_to_ghostty_key(key_code);
            let mapped_key = macos_event_to_key_code(event);
            let action = if event.isARepeat() {
                KeyAction::Repeat
            } else {
                KeyAction::Press
            };

            let Some((rt, has_marked)) = with_app_state(|s| {
                let e = s.windows.get_mut(&wid)?;
                e.coord.request_bypass_frame_pace();
                Some((Arc::clone(&e.runtime), !e.preedit.is_empty()))
            })
            .flatten() else {
                return;
            };

            let has_ctrl_or_cmd = flags.contains(NSEventModifierFlags::Control)
                || flags.contains(NSEventModifierFlags::Command);
            let is_functional = is_non_ime_functional_key(ghostty_key);
            let maybe_opt_meta = !has_marked
                && !has_ctrl_or_cmd
                && !is_functional
                && flags.contains(NSEventModifierFlags::Option);

            // Single-lock dispatch collapsing text-capture check, macos_option_as_alt mode check,
            // shortcut recording, modal/menu routing, keybinding matching, and direct PTY encoding.
            let key_input = if !has_marked && (has_ctrl_or_cmd || is_functional) {
                Some(build_key_input(event, action, ghostty_key, mods, false))
            } else {
                None
            };
            let opt_key_input = if maybe_opt_meta {
                Some(build_key_input(event, action, ghostty_key, mods, true))
            } else {
                None
            };
            match rt.handle_key_down_with_option_meta(
                KeyDownInput {
                    mods: key_mods,
                    key: mapped_key,
                    is_macos: true,
                    is_key_equivalent: false,
                    has_marked_text: has_marked,
                    physical_key: ghostty_key as u32,
                    key_input,
                 option_meta: None },
                (flags.0 & 0x0020) != 0,
                (flags.0 & 0x0040) != 0,
                opt_key_input,
            ) {
                KeyOutcome::Consumed => return,
                KeyOutcome::RequestPaste { escaped } => {
                    handle_macos_paste(&rt, escaped);
                    return;
                }
                KeyOutcome::TextInput => {
                    with_app_state(|s| {
                        if let Some(entry) = s.windows.get_mut(&wid) {
                            entry.ime_handled_keydown = false;
                            entry.key_text_accumulator = Some(Vec::new());
                        }
                    });
                    let events = NSArray::from_slice(&[event]);
                    self.interpretKeyEvents(&events);

                    let (accumulated, handled, marked_after) = with_app_state(|s| {
                        let Some(entry) = s.windows.get_mut(&wid) else {
                            return (Vec::new(), false, false);
                        };
                        let acc = entry.key_text_accumulator.take().unwrap_or_default();
                        (acc, entry.ime_handled_keydown, !entry.preedit.is_empty())
                    })
                    .unwrap_or((Vec::new(), false, false));

                    if !accumulated.is_empty() {
                        for committed in accumulated {
                            if !committed.is_empty() {
                                let _ = rt.handle_text_commit(&committed);
                            } else {
                                let _ = rt.clear_text_preedit();
                            }
                        }
                    } else if !handled && !has_marked && !marked_after {
                        let _ = rt.handle_key_down(KeyDownInput {
                            mods: key_mods,
                            key: mapped_key,
                            is_macos: true,
                            is_key_equivalent: false,
                            has_marked_text: false,
                            physical_key: ghostty_key as u32,
                            key_input: None,
                         option_meta: None });
                    }
                    render_window(wid, false);
                    return;
                }
                KeyOutcome::PassThrough => {}
            }

            // Route through Cocoa NSTextInputClient for CJK IME composition & normal typing.
            // Accumulate committed text during `interpretKeyEvents:` so IMK callbacks return
            // immediately without blocking the Mach port IPC reply on Metal rendering.
            with_app_state(|s| {
                if let Some(entry) = s.windows.get_mut(&wid) {
                    entry.ime_handled_keydown = false;
                    entry.key_text_accumulator = Some(Vec::new());
                }
            });

            let events = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&events);

            let (accumulated, handled, marked_after) = with_app_state(|s| {
                let Some(entry) = s.windows.get_mut(&wid) else {
                    return (Vec::new(), false, false);
                };
                let acc = entry.key_text_accumulator.take().unwrap_or_default();
                (acc, entry.ime_handled_keydown, !entry.preedit.is_empty())
            })
            .unwrap_or((Vec::new(), false, false));

            if !accumulated.is_empty() {
                if accumulated.len() == 1 && !has_marked {
                    let committed = &accumulated[0];
                    if !committed.is_empty() {
                        let mut key_input = build_key_input(event, action, ghostty_key, mods, false);
                        key_input.utf8 = committed.clone();
                        key_input.composing = false;
                        let _ = rt.handle_text_commit_or_send_key(committed, key_input);
                    } else {
                        let _ = rt.clear_text_preedit();
                    }
                } else {
                    for committed in accumulated {
                        if !committed.is_empty() {
                            let fallback = KeyInput {
                                action: KeyAction::Press,
                                key: 0,
                                mods: Mods(0),
                                consumed_mods: Mods(0),
                                composing: false,
                                utf8: committed.clone(),
                                unshifted_codepoint: 0,
                            };
                            let _ = rt.handle_text_commit_or_send_key(&committed, fallback);
                        } else {
                            let _ = rt.clear_text_preedit();
                        }
                    }
                }
            } else if !handled && !has_marked && !marked_after {
                let key_input = build_key_input(event, action, ghostty_key, mods, false);
                rt.send_key(key_input);
            }
            if has_marked || marked_after || handled {
                render_window(wid, false);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let rt = with_app_state(|s| {
                s.windows.get(&wid).map(|e| Arc::clone(&e.runtime))
            })
            .flatten();
            let Some(rt) = rt else {
                return;
            };
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
            let key_input = build_key_input(event, KeyAction::Release, ghostty_key, mods, false);
            rt.handle_key_up(key_input);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let click_count = event.clickCount().clamp(0, u8::MAX as isize) as u8;
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            enum MouseDownWindowOp {
                None,
                BeginDrag(Retained<NSWindow>),
                DoubleClickTitlebar(Retained<NSWindow>),
            }

            struct MouseDownResult {
                window_op: MouseDownWindowOp,
                discard_marked_text: bool,
            }

            let res = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return MouseDownResult {
                        window_op: MouseDownWindowOp::None,
                        discard_marked_text: false,
                    };
                };
                let had_marked = !entry.preedit.is_empty();
                entry.coord.request_bypass_frame_pace();

                let dir = entry.runtime.pointer_down(PointerButtonEvent {
                    x_pt: x,
                    y_pt: y,
                    button: MouseButton::Left,
                    mods,
                    click_count,
                    clipboard_has_content: None,
                });
                if dir.wake_animation {
                    reconcile_status_anim_wake(entry, Instant::now());
                }
                let window_op = match dir.window_op {
                    Some(PointerWindowOp::BeginWindowDrag) => {
                        MouseDownWindowOp::BeginDrag(entry.window.clone())
                    }
                    Some(PointerWindowOp::ZoomWindow) => {
                        MouseDownWindowOp::DoubleClickTitlebar(entry.window.clone())
                    }
                    None => MouseDownWindowOp::None,
                };

                let discard_marked_text = had_marked;
                if discard_marked_text {
                    entry.preedit.clear();
                    entry.marked_selected = NSRange::new(0, 0);
                    let _ = entry.runtime.clear_text_preedit();
                }

                MouseDownResult {
                    window_op,
                    discard_marked_text,
                }
            })
            .unwrap_or(MouseDownResult {
                window_op: MouseDownWindowOp::None,
                discard_marked_text: false,
            });

            if res.discard_marked_text
                && let Some(ctx) = self.inputContext()
            {
                ctx.discardMarkedText();
            }
            match res.window_op {
                MouseDownWindowOp::BeginDrag(win) => win.performWindowDragWithEvent(event),
                MouseDownWindowOp::DoubleClickTitlebar(win) => {
                    perform_macos_titlebar_double_click(&win);
                }
                MouseDownWindowOp::None => {}
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    let dir = entry.runtime.pointer_move(x, y, mods);
                    if dir.wake_animation {
                        reconcile_status_anim_wake(entry, Instant::now());
                    }
                }
            });
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_button_event(event, MouseButton::Left, false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.handle_mouse_button_event(event, MouseButton::Right, true);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    let dir = entry.runtime.pointer_move(x, y, mods);
                    if dir.wake_animation {
                        reconcile_status_anim_wake(entry, Instant::now());
                    }
                }
            });
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_button_event(event, MouseButton::Right, false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.handle_mouse_button_event(event, MouseButton::Middle, true);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    let dir = entry.runtime.pointer_move(x, y, mods);
                    if dir.wake_animation {
                        reconcile_status_anim_wake(entry, Instant::now());
                    }
                }
            });
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_button_event(event, MouseButton::Middle, false);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            let hand_cursor = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                let dir = entry.runtime.pointer_move(x, y, mods);
                if dir.wake_animation {
                    reconcile_status_anim_wake(entry, Instant::now());
                }
                Some(entry.coord.hand_cursor_active())
            })
            .flatten();

            if let Some(hand) = hand_cursor {
                apply_window_cursor(hand);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let cursor_reset = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                let _ = entry.runtime.pointer_leave();
                let was_hand = entry.coord.set_hand_cursor_active(false);
                Some((entry.window.clone(), entry.view.clone(), was_hand))
            })
            .flatten();
            apply_window_cursor(false);
            if let Some((win, view, true)) = cursor_reset {
                win.invalidateCursorRectsForView(&view);
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            let mut dy = event.scrollingDeltaY();
            let precise = event.hasPreciseScrollingDeltas();
            // On macOS, holding Shift while turning a non-precise vertical mouse wheel
            // converts scrollingDeltaY into scrollingDeltaX. Terminal views have no
            // horizontal scroll, so recover the vertical delta for Shift+scroll selection.
            if !precise && dy.abs() <= 0.001 && (mods.0 & Mods::SHIFT) != 0 {
                dy = event.scrollingDeltaX();
            }

            with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return;
                };
                let (_, cell_pt) = entry_viewport_and_cell(entry);
                let modal_delta_y_pt = if precise {
                    -(dy as f32)
                } else {
                    -(dy as f32) * (cell_pt.1 * 2.0).max(24.0)
                };
                let dpi_scale = entry.renderer.font_metrics().scale_factor;
                let cell_h_px = (cell_pt.1 * dpi_scale).round().max(1.0);
                let smooth_delta_px = if precise {
                    Some(((dy as f32) * dpi_scale, true))
                } else if dy.abs() > 0.001 {
                    Some(((dy as f32) * 3.0 * cell_h_px, false))
                } else {
                    None
                };
                let (discrete_notches_delta, lines_per_notch) = if precise {
                    let step = f64::from(cell_pt.1).max(8.0);
                    ((dy / step) as f32, 1usize)
                } else {
                    (dy as f32, 3usize)
                };
                let dir = entry.runtime.pointer_scroll(PointerScrollEvent {
                    x_pt: x,
                    y_pt: y,
                    mods,
                    modal_delta_y_pt,
                    smooth_delta_px,
                    discrete_notches_delta,
                    lines_per_notch,
                });
                if dir.wake_animation {
                    reconcile_status_anim_wake(entry, Instant::now());
                }
            });
        }
    }

    unsafe impl NSDraggingDestination for DoratView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            dragging_operation_for_view(self, sender)
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            dragging_operation_for_view(self, sender)
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let wid = self.ivars().window_id.get();
            let rt = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                entry.coord.request_bypass_frame_pace();
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = rt {
                let pb = sender.draggingPasteboard();
                if let Some(payload) = extract_macos_pasteboard_payload(&pb, PasteboardReadMode::Drop)
                {
                    rt.handle_clipboard_paste(payload, false);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
    }

    unsafe impl NSTextInputClient for DoratView {
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insert_text_replacement_range(
            &self,
            string: &AnyObject,
            _replacement_range: NSRange,
        ) {
            let wid = self.ivars().window_id.get();
            let committed = extract_ime_string(string);

            let (accumulated_in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, None);
                };
                entry.coord.request_bypass_frame_pace();
                entry.preedit.clear();
                entry.marked_selected = NSRange::new(0, 0);
                entry.ime_handled_keydown = true;
                if let Some(acc) = entry.key_text_accumulator.as_mut() {
                    acc.push(committed.clone());
                    return (true, None);
                }
                (false, Some(Arc::clone(&entry.runtime)))
            })
            .unwrap_or((false, None));

            if accumulated_in_keydown {
                return;
            }

            if let Some(rt) = rt {
                if !committed.is_empty() {
                    // Route to focused text field / open modal FIRST; NEVER leak to PTY!
                    let fallback = KeyInput {
                        action: KeyAction::Press,
                        key: 0, // GHOSTTY_KEY_UNIDENTIFIED -> emits raw UTF-8 cleanly
                        mods: Mods(0),
                        consumed_mods: Mods(0),
                        composing: false,
                        utf8: committed.clone(),
                        unshifted_codepoint: 0,
                    };
                    let _ = rt.handle_text_commit_or_send_key(&committed, fallback);
                } else {
                    let _ = rt.clear_text_preedit();
                }
            }
            schedule_async_window_render(wid);
        }

        #[unsafe(method(doCommandBySelector:))]
        unsafe fn do_command_by_selector(&self, _selector: objc2::runtime::Sel) {
            // Leave `ime_handled_keydown` false so `keyDown:` falls back to modal or `KeyEncoder`.
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn set_marked_text_selected_range_replacement_range(
            &self,
            string: &AnyObject,
            selected_range: NSRange,
            _replacement_range: NSRange,
        ) {
            let wid = self.ivars().window_id.get();
            let marked = extract_ime_string(string);
            let (in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, None);
                };
                entry.coord.request_bypass_frame_pace();
                entry.preedit = marked.clone();
                entry.marked_selected = selected_range;
                entry.ime_handled_keydown = true;
                (
                    entry.key_text_accumulator.is_some(),
                    Some(Arc::clone(&entry.runtime)),
                )
            })
            .unwrap_or((false, None));

            if let Some(rt) = rt {
                if marked.is_empty() {
                    let _ = rt.clear_text_preedit();
                } else {
                    let _ = rt.handle_text_preedit(&marked);
                }
            }
            if !in_keydown {
                schedule_async_window_render(wid);
            }
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            let wid = self.ivars().window_id.get();
            let (had_preedit, in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, false, None);
                };
                let had = !entry.preedit.is_empty();
                entry.preedit.clear();
                entry.marked_selected = NSRange::new(0, 0);
                if had {
                    entry.ime_handled_keydown = true;
                }
                (
                    had,
                    entry.key_text_accumulator.is_some(),
                    Some(Arc::clone(&entry.runtime)),
                )
            })
            .unwrap_or((false, false, None));
            let cleared_modal = rt.is_some_and(|r| r.clear_text_preedit());
            if (had_preedit || cleared_modal) && !in_keydown {
                schedule_async_window_render(wid);
            }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            if self.window().is_none() {
                return NSRange::new(NSNotFound as usize, 0);
            }
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                let Some(entry) = state.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if entry.preedit.is_empty() {
                    // Return (0, 0) while active so macOS dictation/speech IME remains enabled.
                    NSRange::new(0, 0)
                } else {
                    let utf16_len = entry.preedit.encode_utf16().count();
                    let loc = entry.marked_selected.location.min(utf16_len);
                    let len = entry.marked_selected.length.min(utf16_len - loc);
                    NSRange::new(loc, len)
                }
            })
            .unwrap_or_else(|| NSRange::new(NSNotFound as usize, 0))
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                let Some(entry) = state.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if entry.preedit.is_empty() {
                    NSRange::new(NSNotFound as usize, 0)
                } else {
                    NSRange::new(0, entry.preedit.encode_utf16().count())
                }
            })
            .unwrap_or_else(|| NSRange::new(NSNotFound as usize, 0))
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .is_some_and(|e| !e.preedit.is_empty())
            })
            .unwrap_or(false)
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributed_substring_for_proposed_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            let wid = self.ivars().window_id.get();
            let preedit = with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .map(|e| e.preedit.clone())
                    .filter(|p| !p.is_empty())
            })
            .flatten();

            let matched = preedit.and_then(|text| {
                let utf16: Vec<u16> = text.encode_utf16().collect();
                let start = range.location.min(utf16.len());
                let end = start.saturating_add(range.length).min(utf16.len());
                if start < end {
                    Some((String::from_utf16_lossy(&utf16[start..end]), start, end - start))
                } else {
                    None
                }
            });

            if let Some((slice, loc, len)) = matched {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(loc, len);
                    }
                }
                let ns = NSString::from_str(&slice);
                Some(NSAttributedString::from_nsstring(&ns))
            } else {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(NSNotFound as usize, 0);
                    }
                }
                None
            }
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn first_rect_for_character_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> NSRect {
            let Some(window) = self.window() else {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(NSNotFound as usize, 0);
                    }
                }
                return NSRect::ZERO;
            };

            let wid = self.ivars().window_id.get();
            let bounds = self.bounds();
            let (rect_top_left, clamped_range) = with_app_state(|state| {
                let entry = state.windows.get(&wid)?;
                let utf16_len = entry.preedit.encode_utf16().count();
                let loc = if range.location == NSNotFound as usize {
                    0
                } else {
                    range.location.min(utf16_len)
                };
                let len = range.length.min(utf16_len.saturating_sub(loc));
                let rect = if let Some(r) = entry.last_ime_cursor_rect {
                    r
                } else {
                    let topbar_h =
                        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true)
                            .height_pt;
                    let vp = entry
                        .last_chrome
                        .as_ref()
                        .map(|c| c.terminal_viewport)
                        .unwrap_or(RectF::new(0.0, topbar_h, bounds.size.width as f32, 20.0));
                    let m = entry.renderer.font_metrics();
                    RectF::new(vp.x + 8.0, vp.y + 8.0, m.cell_w_pt(), m.cell_h_pt())
                };
                Some((rect, NSRange::new(loc, len)))
            })
            .flatten()
            .unwrap_or((RectF::new(8.0, 44.0, 10.0, 18.0), NSRange::new(0, 0)));

            if !actual_range.is_null() {
                unsafe {
                    *actual_range = clamped_range;
                }
            }

            let width = if clamped_range.length == 0 {
                0.0
            } else {
                f64::from(rect_top_left.w)
            };
            let view_y = (bounds.size.height - f64::from(rect_top_left.y + rect_top_left.h)).max(0.0);
            let view_rect = NSRect::new(
                NSPoint::new(f64::from(rect_top_left.x), view_y),
                NSSize::new(width, f64::from(rect_top_left.h)),
            );

            let win_rect = self.convertRect_toView(view_rect, None);
            window.convertRectToScreen(win_rect)
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
            0
        }
    }
);

impl DoratView {
    pub(super) fn new(mtm: MainThreadMarker, window_id: u64, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(DoratViewIvars {
            window_id: Cell::new(window_id),
            tracking_rect_tag: Cell::new(0),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn refresh_tracking_rect(&self) {
        let old_tag = self.ivars().tracking_rect_tag.replace(0);
        if old_tag != 0 {
            self.removeTrackingRect(old_tag);
        }
        if self.window().is_some() {
            let bounds = self.bounds();
            if bounds.size.width > 0.0 && bounds.size.height > 0.0 {
                let owner: &AnyObject = self;
                let tag = unsafe {
                    self.addTrackingRect_owner_userData_assumeInside(
                        bounds,
                        owner,
                        std::ptr::null_mut(),
                        false,
                    )
                };
                self.ivars().tracking_rect_tag.set(tag);
            }
        }
    }

    fn event_point_top_left(&self, event: &NSEvent) -> (f32, f32) {
        let pt = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        (pt.x as f32, (bounds.size.height - pt.y) as f32)
    }

    fn handle_mouse_button_event(
        &self,
        event: &NSEvent,
        button: MouseButton,
        pressed: bool,
    ) {
        let wid = self.ivars().window_id.get();
        let (x, y) = self.event_point_top_left(event);
        let mods = nsevent_mods_to_ghostty(event.modifierFlags());
        let click_count = event.clickCount().clamp(0, u8::MAX as isize) as u8;
        let clipboard_has_content =
            (pressed && button == MouseButton::Right).then(macos_pasteboard_has_content);

        with_app_state(|state| {
            let Some(entry) = state.windows.get_mut(&wid) else {
                return;
            };
            entry.coord.request_bypass_frame_pace();
            let ev = PointerButtonEvent {
                x_pt: x,
                y_pt: y,
                button,
                mods,
                click_count,
                clipboard_has_content,
            };
            let dir = if pressed {
                entry.runtime.pointer_down(ev)
            } else {
                entry.runtime.pointer_up(ev)
            };
            if dir.wake_animation {
                reconcile_status_anim_wake(entry, Instant::now());
            }
        });
    }
}

fn dragging_operation_for_view(
    view: &DoratView,
    sender: &ProtocolObject<dyn NSDraggingInfo>,
) -> NSDragOperation {
    let wid = view.ivars().window_id.get();
    let exists = with_app_state(|state| state.windows.contains_key(&wid)).unwrap_or(false);
    if !exists {
        return NSDragOperation::None;
    }
    let pb = sender.draggingPasteboard();
    let accepted = unsafe {
        NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeString,
        ])
    };
    if pb.availableTypeFromArray(&accepted).is_some() {
        NSDragOperation::Copy
    } else {
        NSDragOperation::None
    }
}


/// Resolved macOS titlebar double-click behavior matching `AppleActionOnDoubleClick`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosTitlebarDoubleClickAction {
    Zoom,
    Minimize,
    None,
}

/// Maps the `NSGlobalDomain` `AppleActionOnDoubleClick` preference to a native window action.
pub fn resolve_macos_titlebar_double_click_action(
    pref: Option<&str>,
) -> MacosTitlebarDoubleClickAction {
    match pref {
        Some("Minimize") => MacosTitlebarDoubleClickAction::Minimize,
        Some("None") => MacosTitlebarDoubleClickAction::None,
        _ => MacosTitlebarDoubleClickAction::Zoom,
    }
}

fn perform_macos_titlebar_double_click(window: &NSWindow) {
    let pref = NSUserDefaults::standardUserDefaults()
        .stringForKey(&NSString::from_str("AppleActionOnDoubleClick"))
        .map(|s| s.to_string());
    match resolve_macos_titlebar_double_click_action(pref.as_deref()) {
        MacosTitlebarDoubleClickAction::Zoom => window.zoom(None),
        MacosTitlebarDoubleClickAction::Minimize => window.performMiniaturize(None),
        MacosTitlebarDoubleClickAction::None => {}
    }
}

fn extract_ime_string(obj: &AnyObject) -> String {
    if let Some(ns_str) = obj.downcast_ref::<NSString>() {
        return ns_str.to_string();
    }
    if let Some(attr) = obj.downcast_ref::<NSAttributedString>() {
        return attr.string().to_string();
    }
    String::new()
}

// ---------------------------------------------------------------------------
// macOS KeyCode & Modifier -> Ghostty KeyInput Mapping
// ---------------------------------------------------------------------------

fn nsevent_mods_to_ghostty(flags: NSEventModifierFlags) -> Mods {
    const NX_DEVICELALTKEYMASK: usize = 0x0020;
    const NX_DEVICERALTKEYMASK: usize = 0x0040;
    let mut bits: u16 = 0;
    if flags.contains(NSEventModifierFlags::Shift) {
        bits |= Mods::SHIFT;
    }
    if flags.contains(NSEventModifierFlags::Control) {
        bits |= Mods::CTRL;
    }
    if flags.contains(NSEventModifierFlags::Option) {
        bits |= Mods::ALT;
        if (flags.0 & NX_DEVICERALTKEYMASK) != 0 && (flags.0 & NX_DEVICELALTKEYMASK) == 0 {
            bits |= Mods::ALT_SIDE;
        }
    }
    if flags.contains(NSEventModifierFlags::Command) {
        bits |= Mods::SUPER;
    }
    if flags.contains(NSEventModifierFlags::CapsLock) {
        bits |= Mods::CAPS_LOCK;
    }
    Mods(bits)
}

fn nsevent_mods_to_key_mods(flags: NSEventModifierFlags) -> KeyMods {
    KeyMods {
        ctrl: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        shift: flags.contains(NSEventModifierFlags::Shift),
        super_key: flags.contains(NSEventModifierFlags::Command),
    }
}

pub(super) fn key_mods_to_nsevent_flags(mods: KeyMods) -> NSEventModifierFlags {
    let mut flags = NSEventModifierFlags::empty();
    if mods.ctrl {
        flags |= NSEventModifierFlags::Control;
    }
    if mods.alt {
        flags |= NSEventModifierFlags::Option;
    }
    if mods.shift {
        flags |= NSEventModifierFlags::Shift;
    }
    if mods.super_key {
        flags |= NSEventModifierFlags::Command;
    }
    flags
}

fn macos_event_to_key_code(event: &NSEvent) -> Option<KeyCode> {
    let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
    if let Some(kc) = KeyCode::from_ghostty_key(ghostty_key) {
        return Some(kc);
    }
    let chars = event.charactersIgnoringModifiers()?.to_string();
    let ch = chars.chars().next()?;
    let lower = ch.to_ascii_lowercase();
    if lower.is_ascii_lowercase()
        || lower.is_ascii_digit()
        || matches!(
            lower,
            ',' | '.' | '/' | ';' | '\'' | '[' | ']' | '\\' | '-' | '=' | '`' | '+'
        )
    {
        Some(KeyCode::Char(lower))
    } else {
        None
    }
}

fn build_key_input(
    event: &NSEvent,
    action: KeyAction,
    key: i32,
    mods: Mods,
    strip_option_from_utf8: bool,
) -> KeyInput {
    let raw_chars = if strip_option_from_utf8 {
        let without_opt = event.modifierFlags() & !NSEventModifierFlags::Option;
        event
            .charactersByApplyingModifiers(without_opt)
            .or_else(|| event.charactersIgnoringModifiers())
            .map(|s| s.to_string())
            .unwrap_or_default()
    } else {
        event
            .characters()
            .map(|s| s.to_string())
            .unwrap_or_default()
    };
    let utf8 = sanitize_ghostty_utf8(&raw_chars);

    let unshifted_str = event
        .charactersIgnoringModifiers()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let unshifted_codepoint = sanitize_ghostty_utf8(&unshifted_str)
        .chars()
        .next()
        .map(|c| c.to_lowercase().next().unwrap_or(c) as u32)
        .unwrap_or(0);

    let mut consumed = 0u16;
    if (mods.0 & Mods::SHIFT) != 0 && !utf8.is_empty() && unshifted_codepoint != 0 {
        consumed |= Mods::SHIFT;
    }

    KeyInput {
        action,
        key,
        mods,
        consumed_mods: Mods(consumed),
        composing: false,
        utf8,
        unshifted_codepoint,
    }
}

/// Strips C0 control chars (`U+0000..=U+001F`, `U+007F`) and macOS PUA function keys
/// (`U+F700..=U+F8FF`) per libghostty-vt `ghostty_key_event_set_utf8` contract.
fn sanitize_ghostty_utf8(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp < 0x20 || cp == 0x7F || (0xF700..=0xF8FF).contains(&cp) {
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_non_ime_functional_key(ghostty_key: i32) -> bool {
    matches!(
        ghostty_key,
        53 // BACKSPACE
            | 58 // ENTER
            | 64 // TAB
            | 68..=78 // DELETE, END, HELP, HOME, INSERT, PAGE_DOWN, PAGE_UP, ARROWS
            | 97 // NUMPAD_ENTER
            | 120..=145 // ESCAPE, F1..F25
    )
}

/// Maps macOS Carbon hardware `keyCode` (`kVK_*`) to `GhosttyKey` W3C code values
/// (`3rd/ghostty/include/ghostty/vt/key/event.h`).
pub fn macos_keycode_to_ghostty_key(keycode: u16) -> i32 {
    match keycode {
        // Letters (A..Z = 20..45)
        0x00 => 20, // A
        0x0B => 21, // B
        0x08 => 22, // C
        0x02 => 23, // D
        0x0E => 24, // E
        0x03 => 25, // F
        0x05 => 26, // G
        0x04 => 27, // H
        0x22 => 28, // I
        0x26 => 29, // J
        0x28 => 30, // K
        0x25 => 31, // L
        0x2E => 32, // M
        0x2D => 33, // N
        0x1F => 34, // O
        0x23 => 35, // P
        0x0C => 36, // Q
        0x0F => 37, // R
        0x01 => 38, // S
        0x11 => 39, // T
        0x20 => 40, // U
        0x09 => 41, // V
        0x0D => 42, // W
        0x07 => 43, // X
        0x10 => 44, // Y
        0x06 => 45, // Z

        // Digits (0..9 = 6..15)
        0x1D => 6,  // Digit0
        0x12 => 7,  // Digit1
        0x13 => 8,  // Digit2
        0x14 => 9,  // Digit3
        0x15 => 10, // Digit4
        0x17 => 11, // Digit5
        0x16 => 12, // Digit6
        0x1A => 13, // Digit7
        0x1C => 14, // Digit8
        0x19 => 15, // Digit9

        // Punctuation & ISO/JIS
        0x32 => 1,  // Backquote
        0x2A => 2,  // Backslash
        0x21 => 3,  // BracketLeft
        0x1E => 4,  // BracketRight
        0x2B => 5,  // Comma
        0x18 => 16, // Equal
        0x0A => 17, // IntlBackslash
        0x5E => 18, // IntlRo
        0x5D => 19, // IntlYen
        0x1B => 46, // Minus
        0x2F => 47, // Period
        0x27 => 48, // Quote
        0x29 => 49, // Semicolon
        0x2C => 50, // Slash

        // Functional
        0x3A => 51, // AltLeft
        0x3D => 52, // AltRight
        0x33 => 53, // Backspace
        0x39 => 54, // CapsLock
        0x6E => 55, // ContextMenu
        0x3B => 56, // ControlLeft
        0x3E => 57, // ControlRight
        0x24 => 58, // Enter
        0x37 => 59, // MetaLeft
        0x36 => 60, // MetaRight
        0x38 => 61, // ShiftLeft
        0x3C => 62, // ShiftRight
        0x31 => 63, // Space
        0x30 => 64, // Tab

        // Control Pad
        0x75 => 68, // Delete
        0x77 => 69, // End
        0x73 => 71, // Home
        0x72 => 72, // Insert
        0x79 => 73, // PageDown
        0x74 => 74, // PageUp

        // Arrows
        0x7D => 75, // ArrowDown
        0x7B => 76, // ArrowLeft
        0x7C => 77, // ArrowRight
        0x7E => 78, // ArrowUp

        // Numpad
        0x47 => 79,  // NumLock / Clear
        0x52 => 80,  // Numpad0
        0x53 => 81,  // Numpad1
        0x54 => 82,  // Numpad2
        0x55 => 83,  // Numpad3
        0x56 => 84,  // Numpad4
        0x57 => 85,  // Numpad5
        0x58 => 86,  // Numpad6
        0x59 => 87,  // Numpad7
        0x5B => 88,  // Numpad8
        0x5C => 89,  // Numpad9
        0x45 => 90,  // NumpadAdd
        0x41 => 95,  // NumpadDecimal
        0x4B => 96,  // NumpadDivide
        0x4C => 97,  // NumpadEnter
        0x51 => 98,  // NumpadEqual
        0x43 => 104, // NumpadMultiply
        0x4E => 107, // NumpadSubtract

        // Escape & Function Keys
        0x35 => 120, // Escape
        0x7A => 121, // F1
        0x78 => 122, // F2
        0x63 => 123, // F3
        0x76 => 124, // F4
        0x60 => 125, // F5
        0x61 => 126, // F6
        0x62 => 127, // F7
        0x64 => 128, // F8
        0x65 => 129, // F9
        0x6D => 130, // F10
        0x67 => 131, // F11
        0x6F => 132, // F12
        0x69 => 133, // F13
        0x6B => 134, // F14
        0x71 => 135, // F15
        0x6A => 136, // F16
        0x40 => 137, // F17
        0x4F => 138, // F18
        0x50 => 139, // F19
        0x5A => 140, // F20

        _ => 0, // GHOSTTY_KEY_UNIDENTIFIED
    }
}
