//! Win32 non-client/DPI/size/focus/IME/key/mouse handlers, `wnd_proc`, and VK helpers.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use dorat_client::{
    ClientRuntime, ClipboardPayload, KeyDownInput, KeyOutcome, PointerButtonEvent, PointerCapture,
    PointerDirective, PointerScrollEvent, WindowCommand,
};
use dorat_core::keybindings::KeyMods;
use dorat_vt::{KeyAction, KeyInput, Mods, MouseButton};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    PAINTSTRUCT, ScreenToClient,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR,
    IME_COMPOSITION_STRING, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
    ImmSetCandidateWindow, ImmSetCompositionWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::HDROP;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, DefWindowProcW, DestroyIcon, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW,
    HICON, ICON_BIG, ICON_SMALL, IsZoomed, MINMAXINFO, NCCALCSIZE_PARAMS, PBT_APMPOWERSTATUSCHANGE,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PostMessageW, PostQuitMessage, SC_CLOSE,
    SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED,
    SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WM_ACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_CREATE, WM_DESTROY,
    WM_DPICHANGED, WM_DROPFILES, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO,
    WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCCREATE, WM_NCHITTEST, WM_NCLBUTTONDOWN,
    WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_PAINT, WM_POWERBROADCAST, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SETICON, WM_SIZE, WM_SYSCHAR, WM_SYSCOMMAND,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
};
use crate::coordinator::HostEffects;
use crate::win_chrome::{
    HTCLIENT, HTCLOSE, HTMAXBUTTON, HTMINBUTTON, WinRect, WinWheelScrollAction,
    classify_nc_hit_test, classify_win_wheel_scroll, compute_maximize_client_rect,
    vk_to_ghostty_key, win32_vk_to_key_code,
};
use crate::windows::notifications;

use super::dialogs::{
    HdropGuard, apply_win_paste_clipboard, read_hdrop_paths, system_wheel_scroll_lines,
    win_clipboard_has_content,
};
use super::lifecycle::{
    apply_host_effects_at_depth_0, dispatch_local_switch_done, dispatch_timer, dispatch_wake,
};
use super::{
    ACTIVE_WINDOWS, CreateInit, KeyDeferred, MouseDeferred, NcUpDeferred, PRIMARY_WINDOW_HWND,
    WHEEL_DELTA_I32, WM_LOCAL_SWITCH_DONE, WM_MOUSELEAVE_MSG, WM_SINGLE_INSTANCE, WM_WAKE,
    WindowState, apply_client_cursor, dispatch_single_instance_cmds,
    enforce_min_window_size_if_needed, kill_window_timers, sync_window_taskbar_icon,
    with_state_mut, with_state_ref,
};

impl WindowState {
    fn handle_nc_calc_size(&self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if wparam.0 == 0 || lparam.0 == 0 {
            return LRESULT(0);
        }

        let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        if is_maximized && self.fullscreen_placement.is_none() {
            let raw = params.rgrc[0];
            let proposed = WinRect::new(raw.left, raw.top, raw.right, raw.bottom);

            let work_area = unsafe {
                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !hmon.is_invalid() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    WinRect::new(
                        mi.rcWork.left,
                        mi.rcWork.top,
                        mi.rcWork.right,
                        mi.rcWork.bottom,
                    )
                } else {
                    WinRect::default()
                }
            };

            let dpi = unsafe { GetDpiForWindow(self.hwnd) };
            let dpi = if dpi > 0 { dpi } else { self.dpi };
            let frame_x = unsafe { GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) };
            let frame_y = unsafe { GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) };
            let padded_border = unsafe { GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) };

            let inset = compute_maximize_client_rect(
                proposed,
                work_area,
                frame_x,
                frame_y,
                padded_border,
            );
            params.rgrc[0] = RECT {
                left: inset.left,
                top: inset.top,
                right: inset.right,
                bottom: inset.bottom,
            };
        }

        LRESULT(0)
    }

    fn handle_nc_hit_test(&self, lparam: LPARAM) -> LRESULT {
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };

        let client_x = pt.x as f32 / self.dpi_scale;
        let client_y = pt.y as f32 / self.dpi_scale;
        let (win_w_dip, win_h_dip) = self.win_size_dip();
        let is_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        let border_px_phys = unsafe {
            GetSystemMetricsForDpi(SM_CXSIZEFRAME, self.dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, self.dpi)
        };
        let border_dip = (border_px_phys as f32 / self.dpi_scale).max(5.0);

        let hit = classify_nc_hit_test(
            client_x,
            client_y,
            win_w_dip,
            win_h_dip,
            is_maximized || self.fullscreen_placement.is_some(),
            border_dip,
            &self.last_chrome,
        );
        LRESULT(hit)
    }

    fn apply_dpi_change_before_resize(&mut self, new_dpi: u32) {
        if new_dpi > 0 {
            self.dpi = new_dpi;
            self.dpi_scale = (new_dpi as f32 / 96.0).max(0.5);
        }
        let active_family = self.coord.effective_font_family().to_string();
        let active_ui_family = self.coord.effective_ui_font_family().to_string();
        let font_size = self.coord.config().font_size;
        let ui_font_size = self.coord.config().ui_font_size;
        let fonts_ok = match &mut self.renderer {
            Some(renderer) => {
                renderer
                    .update_font(&active_family, font_size, self.dpi_scale)
                    .is_ok()
                    && renderer
                        .update_ui_font(&active_ui_family, ui_font_size, self.dpi_scale)
                        .is_ok()
            }
            None => false,
        };
        if !fonts_ok {
            tracing::warn!("failed to reload font on DPI change; rebuilding D3D11 renderer");
            let _ = self.rebuild_renderer();
        } else {
            self.sync_ui_font_metrics_to_runtime();
        }
        self.coord.mark_needs_surface_repaint();
    }

    fn finish_dpi_change_after_resize(&mut self) -> HostEffects {
        self.refresh_dpi_and_client_rect();
        let resize_ok = match &mut self.renderer {
            Some(renderer) => renderer.resize(self.phys_w, self.phys_h).is_ok(),
            None => false,
        };
        if !resize_ok {
            let _ = self.rebuild_renderer();
        }
        if self.coord.on_host_resize() {
            self.coord.set_committed_cell_pt(self.cell_size_dip());
            self.sync_viewport_geometry();
            let (view_px, cell_px) = self.terminal_metrics_px();
            if let Some(rt) = &self.runtime {
                rt.on_window_resize(view_px, cell_px);
            }
        }
        self.coord.mark_needs_surface_repaint();
        self.render_if_needed(true)
    }

    fn handle_size(&mut self, wparam: WPARAM, lparam: LPARAM) -> HostEffects {
        if wparam.0 == SIZE_MINIMIZED as usize {
            self.minimized = true;
            self.coord.set_visible(false);
            self.coord.mark_needs_surface_repaint();
            self.disarm_frame_pace_timer();
            self.sync_power_tier_to_runtime();
            self.sync_status_anim_timer();
            return HostEffects::new();
        }
        let new_w = (lparam.0 & 0xFFFF) as u32;
        let new_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
        if new_w == 0 || new_h == 0 {
            return HostEffects::new();
        }
        let was_minimized = self.minimized;
        self.minimized = false;
        self.coord.set_visible(!self.occlusion_timer_armed);
        self.phys_w = new_w;
        self.phys_h = new_h;
        self.coord.mark_needs_surface_repaint();
        if was_minimized {
            self.reconcile_power_immediate();
        }

        let resize_ok = match &mut self.renderer {
            Some(renderer) => renderer.resize(new_w, new_h).is_ok(),
            None => false,
        };
        if !resize_ok {
            tracing::warn!("D3D11 swap chain resize failed; rebuilding renderer");
            let _ = self.rebuild_renderer();
        }

        // Report consistent padded terminal viewport metrics to ClientRuntime
        // (suppressed during active font preview to avoid spurious ResizeTab).
        if self.coord.on_host_resize() {
            self.sync_viewport_geometry();
            let (view_px, cell_px) = self.terminal_metrics_px();
            if let Some(rt) = &self.runtime {
                rt.on_window_resize(view_px, cell_px);
            }
        }
        if wparam.0 == SIZE_MAXIMIZED as usize
            || (wparam.0 == SIZE_RESTORED as usize && !self.in_size_move)
        {
            self.schedule_geometry_save();
        }
        self.render_if_needed(true)
    }

    fn handle_focus(&mut self, focused: bool) -> HostEffects {
        if self.coord.is_focused() == focused {
            return HostEffects::new();
        }
        let (sync_geom, mut effects) = self.coord.on_focus_change(focused);
        let mut geom = self.viewport_geometry();
        let (view_px, mut cell_px) = self.terminal_metrics_px();
        if !sync_geom {
            let committed = self.coord.committed_cell_pt();
            geom.cell_size_pt = committed;
            cell_px = (
                (committed.0 * self.dpi_scale).max(1.0),
                (committed.1 * self.dpi_scale).max(1.0),
            );
        }
        if let Some(rt) = &self.runtime {
            if !focused {
                rt.on_modifiers_changed(KeyMods::NONE);
                let _ = rt.pointer_cancel();
            }
            if sync_geom {
                rt.set_viewport_geometry(geom);
            }
            rt.on_focus_change(focused, view_px, cell_px);
        }
        if !focused {
            self.sync_status_anim_timer();
        }
        effects.extend(self.render_if_needed(false));
        effects
    }

    fn handle_capture_changed(&mut self) {
        self.pressed_caption_btn = None;
        if let Some(rt) = &self.runtime {
            let _ = rt.pointer_cancel();
        }
        self.sync_status_anim_timer();
    }

    fn handle_ime_start_composition(&mut self) {
        self.update_ime_position();
    }

    fn update_ime_position(&self) {
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.0.is_null() {
                return;
            }
            let (cx_dip, cy_dip, cw_dip, ch_dip) = self.last_cursor_dip;
            let x_px = (cx_dip * self.dpi_scale).round() as i32;
            let y_px = (cy_dip * self.dpi_scale).round() as i32;
            let w_px = (cw_dip * self.dpi_scale).round().max(2.0) as i32;
            let h_px = (ch_dip * self.dpi_scale).round().max(12.0) as i32;

            let comp = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: POINT { x: x_px, y: y_px },
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(himc, &comp);

            let cand = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_EXCLUDE,
                ptCurrentPos: POINT {
                    x: x_px,
                    y: y_px + h_px,
                },
                rcArea: RECT {
                    left: x_px,
                    top: y_px,
                    right: x_px + w_px.max(h_px),
                    bottom: y_px + h_px,
                },
            };
            let _ = ImmSetCandidateWindow(himc, &cand);
            let _ = ImmReleaseContext(self.hwnd, himc);
        }
    }

    fn handle_ime_composition(&mut self, lparam: LPARAM) -> (bool, HostEffects) {
        let flags = lparam.0 as u32;
        let mut handled = false;
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.0.is_null() {
                return (false, HostEffects::new());
            }

            if (flags & GCS_RESULTSTR.0) != 0 {
                let committed = read_ime_string(himc, GCS_RESULTSTR);
                self.ime_preedit = None;
                if !committed.is_empty()
                    && let Some(rt) = &self.runtime
                {
                    let unshifted = committed.chars().next().map_or(0, |c| c as u32);
                    let fallback = KeyInput {
                        action: KeyAction::Press,
                        key: 0,
                        mods: Mods(0),
                        consumed_mods: Mods(0),
                        composing: false,
                        utf8: committed.clone(),
                        unshifted_codepoint: unshifted,
                    };
                    let _ = rt.handle_text_commit_or_send_key(&committed, fallback);
                }
                handled = true;
            }

            if (flags & GCS_COMPSTR.0) != 0 {
                let text = read_ime_string(himc, GCS_COMPSTR);
                let consumed_by_ui = self.runtime.as_ref().is_some_and(|rt| {
                    if text.is_empty() {
                        rt.clear_text_preedit()
                    } else {
                        rt.handle_text_preedit(&text)
                    }
                });
                if consumed_by_ui {
                    self.ime_preedit = None;
                } else {
                    self.ime_preedit = if text.is_empty() { None } else { Some(text) };
                }
                handled = true;
            }

            let _ = ImmReleaseContext(self.hwnd, himc);
        }

        let effects = if handled {
            self.coord.mark_needs_surface_repaint();
            let effects = self.render_if_needed(true);
            self.update_ime_position();
            effects
        } else {
            HostEffects::new()
        };
        (handled, effects)
    }

    fn handle_key_down(&mut self, wparam: WPARAM, lparam: LPARAM) -> (bool, KeyDeferred) {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let is_repeat = ((lparam.0 >> 30) & 1) != 0;
        let mods = current_mods();
        let key_mods = KeyMods::from_ghostty_bits(mods.0);
        let ctrl = key_mods.ctrl;
        let alt = key_mods.alt;

        // Let Windows IME consume VK_PROCESSKEY (0xE5) untouched across terminal and UI text fields.
        if vk == 0xE5 {
            self.suppress_next_char = false;
            return (false, KeyDeferred::None);
        }
        self.coord.request_bypass_frame_pace();

        // Pure modifier key press: refresh stationary URL hover highlight/cursor, never dispatch chord.
        if is_modifier_vk(vk) {
            if let Some(rt) = &self.runtime {
                rt.on_modifiers_changed(key_mods);
            }
            return (false, KeyDeferred::None);
        }

        let key_code = win32_vk_to_key_code(u32::from(vk));
        let is_alt_f4 = vk == 0x73
            && key_mods.alt
            && !key_mods.ctrl
            && !key_mods.super_key
            && !key_mods.shift;
        let ghostty_key = vk_to_ghostty_key(vk, extended);
        let unshifted = vk_unshifted_codepoint(vk);
        self.last_keydown_ghostty = ghostty_key;
        self.last_keydown_unshifted = unshifted;

        let action = if is_repeat {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        };

        // Direct encoding for non-printable special keys and Ctrl/Alt modified chords
        // (excluding Windows AltGr = Ctrl+Alt, which produces printable WM_CHAR text).
        let is_altgr = ctrl && alt;
        let encode_directly = (!is_altgr && (ctrl || alt)) || is_non_char_terminal_vk(vk);

        // Single-lock dispatch collapsing shortcut recording, text-field capture, modal/menu
        // routing, keybinding matching, copy handling, and direct PTY key encoding into one call.
        if let Some(rt) = &self.runtime {
            let key_input = if encode_directly && !is_alt_f4 {
                Some(KeyInput {
                    action,
                    key: ghostty_key,
                    mods,
                    consumed_mods: Mods::default(),
                    composing: false,
                    utf8: String::new(),
                    unshifted_codepoint: unshifted,
                })
            } else {
                None
            };
            match rt.handle_key_down(KeyDownInput {
                mods: key_mods,
                key: key_code,
                is_macos: false,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: ghostty_key as u32,
                key_input,
             option_meta: None }) {
                KeyOutcome::Consumed => {
                    self.suppress_next_char = !is_non_char_terminal_vk(vk);
                    return (true, KeyDeferred::None);
                }
                KeyOutcome::RequestPaste { escaped } => {
                    self.suppress_next_char = !is_non_char_terminal_vk(vk);
                    return (true, KeyDeferred::PasteClipboard { escaped });
                }
                KeyOutcome::TextInput => {
                    // Printable key for focused text field: let paired WM_CHAR deliver to handle_text_commit.
                    self.suppress_next_char = false;
                    return (true, KeyDeferred::None);
                }
                KeyOutcome::PassThrough => {}
            }
        }

        // Preserve Windows native Alt+F4 single-window close via OS WM_CLOSE (except while recording,
        // which returned KeyOutcome::Consumed above).
        if is_alt_f4 {
            self.suppress_next_char = false;
            return (false, KeyDeferred::None);
        }

        self.suppress_next_char = false;
        (false, KeyDeferred::None)
    }

    fn handle_key_up(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let vk = (wparam.0 & 0xFFFF) as u16;
        let mods = current_mods();
        if is_modifier_vk(vk)
            && let Some(rt) = &self.runtime
        {
            rt.on_modifiers_changed(KeyMods::from_ghostty_bits(mods.0));
        }
        let extended = ((lparam.0 >> 24) & 1) != 0;
        let ghostty_key = vk_to_ghostty_key(vk, extended);
        if ghostty_key == 0 {
            return;
        }
        if let Some(rt) = &self.runtime {
            rt.handle_key_up(KeyInput {
                action: KeyAction::Release,
                key: ghostty_key,
                mods,
                consumed_mods: Mods(0),
                composing: self.ime_preedit.is_some(),
                utf8: String::new(),
                unshifted_codepoint: vk_unshifted_codepoint(vk),
            });
        }
    }

    fn handle_char(&mut self, wparam: WPARAM) {
        let code_unit = (wparam.0 & 0xFFFF) as u16;
        // Ignore control chars already encoded directly in WM_KEYDOWN (Enter/Tab/Backspace/Esc/Ctrl+*).
        if code_unit < 0x20 || code_unit == 0x7F {
            self.suppress_next_char = false;
            return;
        }
        if self.suppress_next_char {
            self.suppress_next_char = false;
            return;
        }

        let ch = if (0xD800..=0xDBFF).contains(&code_unit) {
            self.pending_high_surrogate = Some(code_unit);
            return;
        } else if (0xDC00..=0xDFFF).contains(&code_unit) {
            let Some(high) = self.pending_high_surrogate.take() else {
                return;
            };
            match char::decode_utf16([high, code_unit]).next() {
                Some(Ok(c)) => c,
                _ => return,
            }
        } else {
            self.pending_high_surrogate = None;
            match char::from_u32(u32::from(code_unit)) {
                Some(c) => c,
                None => return,
            }
        };

        let mut utf8 = String::with_capacity(4);
        utf8.push(ch);
        self.coord.request_bypass_frame_pace();

        if let Some(rt) = &self.runtime {
            // Route to active shortcut recorder / inline tab rename / modal text field FIRST,
            // falling back to PTY key encoding under the same `view` lock.
            let mods = current_mods();
            let consumed = Mods(mods.0 & (Mods::SHIFT | Mods::ALT | Mods::CTRL));
            let fallback = KeyInput {
                action: KeyAction::Press,
                key: self.last_keydown_ghostty,
                mods,
                consumed_mods: consumed,
                composing: false,
                utf8: utf8.clone(),
                unshifted_codepoint: self.last_keydown_unshifted,
            };
            let _ = rt.handle_text_commit_or_send_key(&utf8, fallback);
        }
    }

    fn client_pos_px(lparam: LPARAM) -> (f32, f32) {
        let px = (lparam.0 & 0xFFFF) as i16 as f32;
        let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
        (px, py)
    }

    fn apply_pointer_directive(&mut self, dir: PointerDirective) -> MouseDeferred {
        if dir.wake_animation {
            self.sync_status_anim_timer();
        }
        match dir.capture {
            PointerCapture::None => MouseDeferred::None,
            PointerCapture::Capture => MouseDeferred::SetCapture,
            PointerCapture::Release => MouseDeferred::ReleaseCapture,
        }
    }

    fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        click_count: u8,
        lparam: LPARAM,
        clipboard_has_content: Option<bool>,
    ) -> MouseDeferred {
        let (px, py) = Self::client_pos_px(lparam);
        let (lx, ly) = (px / self.dpi_scale, py / self.dpi_scale);
        self.coord.request_bypass_frame_pace();

        let ev = PointerButtonEvent {
            x_pt: lx,
            y_pt: ly,
            button,
            mods: current_mods(),
            click_count,
            clipboard_has_content,
        };
        let dir = self
            .runtime
            .as_ref()
            .map(|rt| {
                if pressed {
                    rt.pointer_down(ev)
                } else {
                    rt.pointer_up(ev)
                }
            })
            .unwrap_or_default();
        self.apply_pointer_directive(dir)
    }

    fn handle_mouse_move(&mut self, lparam: LPARAM) -> bool {
        let (px, py) = Self::client_pos_px(lparam);
        let (lx, ly) = (px / self.dpi_scale, py / self.dpi_scale);

        let dir = self
            .runtime
            .as_ref()
            .map(|rt| rt.pointer_move(lx, ly, current_mods()))
            .unwrap_or_default();
        let _ = self.apply_pointer_directive(dir);
        !self.tracking_client_mouse
    }

    fn handle_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM) {
        // WM_MOUSEWHEEL lparam carries screen coordinates -> convert to client physical pixels
        // and logical DIPs for unified WindowSessionView pointer scroll handling.
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
        let px = pt.x as f32;
        let py = pt.y as f32;
        let lx = px / self.dpi_scale;
        let ly = py / self.dpi_scale;

        let delta = ((wparam.0 >> 16) as i16) as i32;
        let modal_delta_y_pt = -(delta as f32) * (48.0 / WHEEL_DELTA_I32 as f32);
        let lines_per_notch = system_wheel_scroll_lines();
        let (_, (_, cell_h_px)) = self.terminal_metrics_px();
        let smooth_delta_px = match classify_win_wheel_scroll(
            delta,
            self.coord.config().smooth_scroll,
            false,
            lines_per_notch,
            cell_h_px,
        ) {
            WinWheelScrollAction::HighResPx(delta_px) => Some((delta_px, true)),
            WinWheelScrollAction::NotchedSmoothPx(delta_px) => Some((delta_px, false)),
            WinWheelScrollAction::DiscreteAccumulate => None,
        };
        let ev = PointerScrollEvent {
            x_pt: lx,
            y_pt: ly,
            mods: current_mods(),
            modal_delta_y_pt,
            smooth_delta_px,
            discrete_notches_delta: delta as f32 / WHEEL_DELTA_I32 as f32,
            lines_per_notch: lines_per_notch.max(1) as usize,
        };
        let dir = self
            .runtime
            .as_ref()
            .map(|rt| rt.pointer_scroll(ev))
            .unwrap_or_default();
        let _ = self.apply_pointer_directive(dir);
    }

    fn handle_nc_lbutton_down(&mut self, wparam: WPARAM, lparam: LPARAM) -> bool {
        let hit = wparam.0 as isize;
        if matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
            self.pressed_caption_btn = Some(hit);
            return true;
        }
        if hit == crate::win_chrome::HTCAPTION
            && let Some(rt) = &self.runtime
        {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
            let lx = pt.x as f32 / self.dpi_scale;
            let ly = pt.y as f32 / self.dpi_scale;
            let dir = rt.pointer_down(PointerButtonEvent {
                button: MouseButton::Left,
                x_pt: lx,
                y_pt: ly,
                mods: current_mods(),
                click_count: 1,
                clipboard_has_content: None,
            });
            let _ = self.apply_pointer_directive(dir);
        }
        false
    }

    fn handle_nc_lbutton_up(&mut self, wparam: WPARAM) -> NcUpDeferred {
        let hit = wparam.0 as isize;
        let pressed = self.pressed_caption_btn.take();
        if !matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
            return NcUpDeferred {
                handled: false,
                show_cmd: None,
                post_close: false,
            };
        }
        let mut show_cmd = None;
        let mut post_close = false;
        if pressed == Some(hit) {
            match hit {
                HTMINBUTTON => show_cmd = Some(SW_MINIMIZE),
                HTMAXBUTTON => {
                    show_cmd = Some(if unsafe { IsZoomed(self.hwnd).as_bool() } {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    });
                }
                HTCLOSE => post_close = true,
                _ => {}
            }
        }
        NcUpDeferred {
            handled: true,
            show_cmd,
            post_close,
        }
    }

    fn handle_nc_mouse_move(&mut self, wparam: WPARAM, lparam: LPARAM) -> bool {
        let hit = wparam.0 as isize;
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut pt = POINT { x: sx, y: sy };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
        let lx = pt.x as f32 / self.dpi_scale;
        let ly = pt.y as f32 / self.dpi_scale;
        let dir = self
            .runtime
            .as_ref()
            .map(|rt| rt.pointer_move(lx, ly, current_mods()))
            .unwrap_or_default();
        let _ = self.apply_pointer_directive(dir);
        matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) && !self.tracking_nc_mouse
    }
}

fn apply_mouse_deferred(hwnd: HWND, deferred: MouseDeferred) {
    match deferred {
        MouseDeferred::None => {}
        MouseDeferred::SetCapture => unsafe {
            let _ = SetCapture(hwnd);
        },
        MouseDeferred::ReleaseCapture => unsafe {
            let _ = ReleaseCapture();
        },
    }
}

pub(super) unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let init_ptr = cs.lpCreateParams as *mut CreateInit;
        if !init_ptr.is_null()
            && let Some(cell) = unsafe { (*init_ptr).state.take() }
        {
            cell.borrow_mut().hwnd = hwnd;
            let raw = Box::into_raw(cell);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<WindowState> };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_CREATE => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let min_size = unsafe { with_state_ref(hwnd, |state| state.min_track_size_px()) };
                if let Some((min_w_px, min_h_px)) = min_size {
                    let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                    mmi.ptMinTrackSize.x = min_w_px.max(100);
                    mmi.ptMinTrackSize.y = min_h_px.max(100);
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCCALCSIZE => unsafe {
            with_state_ref(hwnd, |state| state.handle_nc_calc_size(wparam, lparam))
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        },
        WM_NCHITTEST => unsafe {
            with_state_ref(hwnd, |state| state.handle_nc_hit_test(lparam))
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        },
        WM_NCMOUSEMOVE => {
            let need_track = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_mouse_move(wparam, lparam))
                    .unwrap_or(false)
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                    unsafe {
                        with_state_mut(hwnd, |state| {
                            state.tracking_nc_mouse = true;
                        });
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCMOUSELEAVE => {
            unsafe {
                with_state_mut(hwnd, |state| {
                    state.tracking_nc_mouse = false;
                    state.pressed_caption_btn = None;
                    if !state.tracking_client_mouse
                        && let Some(rt) = &state.runtime
                    {
                        let _ = rt.pointer_leave();
                    }
                });
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xFFFF) as u16 as isize;
            if hit == HTCLIENT {
                let hand = unsafe {
                    with_state_ref(hwnd, |state| state.coord.hand_cursor_active()).unwrap_or(false)
                };
                apply_client_cursor(hand);
                LRESULT(1)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_MOUSELEAVE_MSG => {
            let reset_cursor = unsafe {
                with_state_mut(hwnd, |state| {
                    state.tracking_client_mouse = false;
                    let was_hand = state.coord.set_hand_cursor_active(false);
                    if let Some(rt) = &state.runtime {
                        let _ = rt.pointer_leave();
                    }
                    was_hand
                })
                .unwrap_or(false)
            };
            if reset_cursor {
                apply_client_cursor(false);
            }
            LRESULT(0)
        }
        WM_NCLBUTTONDOWN => {
            let handled = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_lbutton_down(wparam, lparam))
                    .unwrap_or(false)
            };
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_NCLBUTTONUP => {
            let action = unsafe {
                with_state_mut(hwnd, |state| state.handle_nc_lbutton_up(wparam)).unwrap_or(
                    NcUpDeferred {
                        handled: false,
                        show_cmd: None,
                        post_close: false,
                    },
                )
            };
            if let Some(cmd) = action.show_cmd {
                unsafe {
                    let _ = ShowWindow(hwnd, cmd);
                }
            }
            if action.post_close {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            if action.handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let suggested = if lparam.0 != 0 {
                Some(unsafe { *(lparam.0 as *const RECT) })
            } else {
                None
            };
            unsafe {
                with_state_mut(hwnd, |state| state.apply_dpi_change_before_resize(new_dpi));
            }
            if let Some(suggested) = suggested {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            enforce_min_window_size_if_needed(hwnd);
            let effects = unsafe {
                with_state_mut(hwnd, |state| state.finish_dpi_change_after_resize())
                    .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            unsafe {
                with_state_mut(hwnd, |state| {
                    state.in_size_move = true;
                });
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    state.in_size_move = false;
                    state.schedule_geometry_save();
                    state.render_if_needed(false)
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            LRESULT(0)
        }
        WM_SIZE => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| state.handle_size(wparam, lparam)).unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    state.coord.mark_needs_surface_repaint();
                    state.render_if_needed(true)
                })
                .unwrap_or_default()
            };
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            apply_host_effects_at_depth_0(hwnd, effects);
            LRESULT(0)
        }
        WM_WAKE => {
            dispatch_wake(hwnd);
            LRESULT(0)
        }
        WM_SINGLE_INSTANCE => {
            dispatch_single_instance_cmds(hwnd);
            LRESULT(0)
        }
        WM_LOCAL_SWITCH_DONE => {
            dispatch_local_switch_done(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            dispatch_timer(hwnd, wparam.0);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| state.handle_focus(true)).unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| state.handle_focus(false)).unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0 && ((wparam.0 >> 16) & 0xFFFF) == 0;
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    if active {
                        state.reconcile_power_immediate();
                    }
                    state.handle_focus(active)
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_capture_changed());
            }
            LRESULT(0)
        }
        WM_CANCELMODE => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_capture_changed());
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_POWERBROADCAST => {
            let event = wparam.0 as u32;
            match event {
                PBT_APMPOWERSTATUSCHANGE => {
                    unsafe {
                        with_state_mut(hwnd, |state| state.handle_power_status_change());
                    }
                }
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    unsafe {
                        with_state_mut(hwnd, |state| state.reconcile_power_immediate());
                    }
                }
                _ => {}
            }
            LRESULT(1)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut c_void);
            let _guard = HdropGuard(hdrop);
            let paths = read_hdrop_paths(hdrop);
            if !paths.is_empty() {
                unsafe {
                    with_state_mut(hwnd, |state| {
                        state.coord.request_bypass_frame_pace();
                        if let Some(rt) = &state.runtime {
                            rt.handle_clipboard_paste(ClipboardPayload::Files(paths), false);
                        }
                    });
                }
            }
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_ime_start_composition());
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_IME_COMPOSITION => {
            let (handled, effects) = unsafe {
                with_state_mut(hwnd, |state| state.handle_ime_composition(lparam))
                    .unwrap_or((false, HostEffects::new()))
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_IME_ENDCOMPOSITION => {
            let effects = unsafe {
                with_state_mut(hwnd, |state| {
                    state.ime_preedit = None;
                    if let Some(rt) = &state.runtime {
                        let _ = rt.clear_text_preedit();
                    }
                    state.coord.mark_needs_surface_repaint();
                    state.render_if_needed(true)
                })
                .unwrap_or_default()
            };
            apply_host_effects_at_depth_0(hwnd, effects);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let (handled, deferred) = unsafe {
                with_state_mut(hwnd, |state| state.handle_key_down(wparam, lparam))
                    .unwrap_or((false, KeyDeferred::None))
            };
            match deferred {
                KeyDeferred::None => {}
                KeyDeferred::PasteClipboard { escaped } => {
                    apply_win_paste_clipboard(hwnd, escaped);
                }
            }
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_key_up(wparam, lparam));
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CHAR | WM_SYSCHAR => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_char(wparam));
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Left, true, 2, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Left, true, 1, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Left, false, 1, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            sync_window_taskbar_icon(hwnd);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let ready = Some(win_clipboard_has_content(hwnd));
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Right, true, 1, lparam, ready)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Right, false, 1, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Middle, true, 1, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let def = unsafe {
                with_state_mut(hwnd, |state| {
                    state.handle_mouse_button(MouseButton::Middle, false, 1, lparam, None)
                })
                .unwrap_or(MouseDeferred::None)
            };
            apply_mouse_deferred(hwnd, def);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let need_track = unsafe {
                with_state_mut(hwnd, |state| state.handle_mouse_move(lparam)).unwrap_or(false)
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                    unsafe {
                        with_state_mut(hwnd, |state| {
                            state.tracking_client_mouse = true;
                        });
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            unsafe {
                with_state_mut(hwnd, |state| state.handle_mouse_wheel(wparam, lparam));
            }
            LRESULT(0)
        }
        WM_SYSCOMMAND => {
            let cmd = (wparam.0 & 0xFFF0) as u32;
            match cmd {
                SC_MINIMIZE | SC_MAXIMIZE | SC_RESTORE | SC_CLOSE => {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_CLOSE => {
            let is_last_window = ACTIVE_WINDOWS.with(|list| list.borrow().len() <= 1);
            let prompt_for_quit = unsafe {
                with_state_mut(hwnd, |state| {
                    if is_last_window
                        && !state.quit_confirmed
                        && let Some(rt) = &state.runtime
                        && !rt.is_remote()
                    {
                        rt.execute(WindowCommand::QuitGui);
                        return true;
                    }
                    state.flush_geometry_save();
                    state.geometry_flushed_on_close = true;
                    false
                })
                .unwrap_or(false)
            };
            if !prompt_for_quit {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            kill_window_timers(hwnd);
            notifications::cleanup_window_notifications(hwnd);
            let _ = PRIMARY_WINDOW_HWND.compare_exchange(
                hwnd.0 as isize,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );

            let mut runtime_to_close: Option<Arc<ClientRuntime>> = None;
            let mut icons_to_destroy: (Option<HICON>, Option<HICON>) = (None, None);
            let can_drop = {
                let cell = unsafe { &*state_ptr };
                match cell.try_borrow_mut() {
                    Ok(mut state) => {
                        if !state.geometry_flushed_on_close {
                            state.flush_geometry_save();
                            state.geometry_flushed_on_close = true;
                        }
                        state.alive.store(false, Ordering::SeqCst);
                        state.occlusion_timer_armed = false;
                        state.sync_hold_timer_armed = false;
                        state.status_anim_timer_armed = false;
                        state.power_debounce_timer_armed = false;
                        state.frame_pace_timer_armed = false;
                        runtime_to_close = state.runtime.take();
                        icons_to_destroy = (state.icon_big.take(), state.icon_small.take());
                        true
                    }
                    Err(_) => {
                        tracing::error!(
                            "WM_DESTROY encountered active WindowState borrow; skipping unsafe drop"
                        );
                        false
                    }
                }
            };

            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }

            // Unbind BOTH ICON_BIG and ICON_SMALL via WM_SETICON(..., None) OUTSIDE any
            // RefCell<WindowState> borrow BEFORE destroying the owned HICON handles.
            if icons_to_destroy.0.is_some() {
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), None);
                }
            }
            if icons_to_destroy.1.is_some() {
                unsafe {
                    let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), None);
                }
            }
            if let Some(hbig) = icons_to_destroy.0 {
                unsafe {
                    let _ = DestroyIcon(hbig);
                }
            }
            if let Some(hsm) = icons_to_destroy.1 {
                unsafe {
                    let _ = DestroyIcon(hsm);
                }
            }

            // Drop `Box<RefCell<WindowState>>` ONLY when no borrow is active, releasing
            // DirectComposition / D3D11 resources cleanly while the HWND is still tearing down.
            if can_drop {
                let boxed = unsafe { Box::from_raw(state_ptr) };
                drop(boxed);
            }
            if let Some(rt) = runtime_to_close {
                rt.close();
            }

            let remaining = ACTIVE_WINDOWS.with(|list| {
                let mut v = list.borrow_mut();
                v.retain(|&h| h != hwnd.0 as isize);
                v.len()
            });
            if remaining == 0 {
                unsafe {
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn current_mods() -> Mods {
    let mut m: u16 = 0;
    unsafe {
        if (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 {
            m |= Mods::SHIFT;
        }
        if (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 {
            m |= Mods::CTRL;
        }
        if (GetKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0 {
            m |= Mods::ALT;
        }
        if (GetKeyState(i32::from(VK_LWIN.0)) as u16 & 0x8000) != 0
            || (GetKeyState(i32::from(VK_RWIN.0)) as u16 & 0x8000) != 0
        {
            m |= Mods::SUPER;
        }
        if (GetKeyState(i32::from(VK_CAPITAL.0)) as u16 & 0x0001) != 0 {
            m |= Mods::CAPS_LOCK;
        }
        if (GetKeyState(i32::from(VK_NUMLOCK.0)) as u16 & 0x0001) != 0 {
            m |= Mods::NUM_LOCK;
        }
    }
    Mods(m)
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn is_non_char_terminal_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x08 | 0x09 | 0x0D | 0x1B | 0x21..=0x28 | 0x2D | 0x2E | 0x70..=0x87
    )
}

fn vk_unshifted_codepoint(vk: u16) -> u32 {
    match vk {
        0x30..=0x39 => u32::from(vk),
        0x41..=0x5A => u32::from(vk + 32), // lowercase ASCII letter
        0x20 => ' ' as u32,
        0xBD => '-' as u32,
        0xBB => '=' as u32,
        0xDB => '[' as u32,
        0xDD => ']' as u32,
        0xDC => '\\' as u32,
        0xBA => ';' as u32,
        0xDE => '\'' as u32,
        0xBC => ',' as u32,
        0xBE => '.' as u32,
        0xBF => '/' as u32,
        0xC0 => '`' as u32,
        _ => 0,
    }
}

unsafe fn read_ime_string(
    himc: windows::Win32::UI::Input::Ime::HIMC,
    kind: IME_COMPOSITION_STRING,
) -> String {
    let byte_len = unsafe { ImmGetCompositionStringW(himc, kind, None, 0) };
    if byte_len <= 0 {
        return String::new();
    }
    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let copied = unsafe {
        ImmGetCompositionStringW(
            himc,
            kind,
            Some(buf.as_mut_ptr() as *mut c_void),
            byte_len as u32,
        )
    };
    if copied <= 0 {
        return String::new();
    }
    let actual_u16 = (copied as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..actual_u16])
}
