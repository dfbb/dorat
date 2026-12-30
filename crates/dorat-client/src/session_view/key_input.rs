use std::time::Instant;

use bytes::Bytes;
use dorat_core::config::ConfigPatch;
use dorat_core::i18n::{StrKey, t};
use dorat_core::keybindings::{KeyActionId, KeyBinding, KeyCode, KeyMods};
use dorat_core::protocol::{ClientControl, WireFrame};
use dorat_core::workspace::TabId;
use dorat_vt::{KeyAction, KeyInput, Mods, encode_paste};

use super::commands::CommandRouter;
use super::{PendingAttachmentBatch, ViewEffects, WindowSessionView, map_macos_option_as_alt};
use crate::chrome::{PopoverAction, PopoverKind};
use crate::local_echo::classify_printable_grapheme;
use crate::modals::{ActiveModal, ModalAction};
use crate::runtime::ClientAction;
use crate::text_field::{TextFieldKeyResult, TextFieldState};
use crate::view_input::{
    AttachmentPayload, ClipboardPayload, ConfigCommitPostAction, KeyDownInput, KeyOutcome,
    WindowCommand,
};

impl WindowSessionView {
    /// Encodes `text` for pasting into `tab_id` ONLY when `tab_id` is still the active viewed
    /// tab and no foreground modal, focused Search Bar, or Selection Mode is capturing input.
    pub fn encode_paste_for_tab(&mut self, tab_id: &str, text: &str) -> Option<WireFrame> {
        if self.viewed_tab_id.as_deref() != Some(tab_id) || self.is_blocking_terminal_input() {
            return None;
        }
        self.encode_paste(text)
    }

    /// Opens a localized error notice modal for attachment validation/save/upload failures.
    pub fn show_attachment_error(&mut self, message: String, effects: &mut ViewEffects) {
        let lang = self.resolved_language();
        self.replace_active_modal(
            ActiveModal::Notice {
                title: t(lang, StrKey::AttachmentErrorTitle).to_string(),
                message,
            },
            effects,
        );
    }

    /// Monotonic connection generation incremented on every disconnect or transport reset,
    /// allowing async background tasks (e.g. attachment readers) to abort across reconnects.
    pub fn connection_gen(&self) -> u64 {
        self.connection_gen
    }

    /// Registers a multi-file remote attachment upload batch, returning `(batch_id, request_ids)`.
    pub fn register_attachment_batch(
        &mut self,
        tab_id: TabId,
        total_slots: usize,
    ) -> (u64, Vec<u64>) {
        self.register_attachment_batch_with_error(tab_id, total_slots, None)
    }

    /// Registers a multi-file remote attachment upload batch with an optional deferred
    /// pre-validation error so valid items paste BEFORE the error modal opens on settle (P2-03).
    pub fn register_attachment_batch_with_error(
        &mut self,
        tab_id: TabId,
        total_slots: usize,
        initial_error: Option<String>,
    ) -> (u64, Vec<u64>) {
        let batch_id = self.next_attachment_batch_id;
        self.next_attachment_batch_id = self.next_attachment_batch_id.saturating_add(1).max(1);
        let mut req_ids = Vec::with_capacity(total_slots);
        for slot_idx in 0..total_slots {
            let req_id = self.next_attachment_request_id;
            self.next_attachment_request_id =
                self.next_attachment_request_id.saturating_add(1).max(1);
            self.attachment_request_to_batch
                .insert(req_id, (batch_id, slot_idx));
            req_ids.push(req_id);
        }
        self.pending_attachment_batches.insert(
            batch_id,
            PendingAttachmentBatch {
                tab_id,
                slots: vec![None; total_slots],
                remaining: total_slots,
                first_error: initial_error,
            },
        );
        (batch_id, req_ids)
    }

    pub(super) fn clear_pending_attachments(&mut self) {
        self.pending_attachment_batches.clear();
        self.attachment_request_to_batch.clear();
    }

    pub(super) fn settle_attachment_batch(
        &mut self,
        batch_id: u64,
        effects: &mut ViewEffects,
    ) {
        let Some(batch) = self.pending_attachment_batches.remove(&batch_id) else {
            return;
        };
        let escaped: Vec<String> = batch.slots.into_iter().flatten().collect();
        if !escaped.is_empty() {
            let joined = escaped.join(" ");
            if let Some(frame) = self.encode_paste_for_tab(&batch.tab_id, &joined) {
                effects.outbound.push(frame);
            }
        }
        if let Some(err_msg) = batch.first_error {
            self.show_attachment_error(err_msg, effects);
        }
        self.mark_dirty();
        effects.actions.push(ClientAction::Redraw);
    }


    /// Encodes a key event using the active tab's `KeyEncoder` (always forcing `WIN32_INPUT=false`).
    /// If the active viewport was scrolled up in scrollback, snaps to bottom and bumps `dirty_gen`.
    /// When connected to a remote host with `remote.local_echo = true`, also feeds the
    /// Confirm-First local echo predictor strictly from encoded `KeyEncoder` output bytes.
    pub fn encode_key(&mut self, input: KeyInput) -> Option<WireFrame> {
        self.encode_key_at(input, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::encode_key`] for Confirm-First local echo tests.
    pub fn encode_key_at(&mut self, input: KeyInput, now: Instant) -> Option<WireFrame> {
        if self.is_selection_mode_active() || self.is_search_bar_focused() {
            return None;
        }
        let tab_id = self.viewed_tab_id.clone()?;
        let allow_local_echo = self.is_remote
            && self.local_config.remote.local_echo
            && !self.terminal_ime_active;
        let mut echo_dirty = false;
        let mut snap_dirty = false;
        let bytes = {
            let opt_alt_mode = map_macos_option_as_alt(
                self.local_config.macos_option_as_alt,
                self.is_macos,
            );
            let replica = self.replicas.get_mut(&tab_id)?;
            replica.key_encoder.set_macos_option_as_alt(opt_alt_mode);
            replica.key_encoder.sync_from_terminal(replica.vt.terminal());
            let bytes = replica.key_encoder.encode(&input);
            if bytes.is_empty() {
                return None;
            }
            let cleared_smooth = replica.clear_smooth_scroll();
            let scrolled_back = replica.viewport_scroll_offset > 0 || cleared_smooth;
            let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
            replica.viewport_scroll_offset = 0;
            if !replica.vt.terminal().has_selection() {
                replica.vt.terminal_mut().clear_selection_anchor();
            }
            if scrolled_back {
                replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                replica.render_dirty = true;
                snap_dirty = true;
            }

            if allow_local_echo {
                let is_alt = replica.vt.terminal().is_alt_screen();
                if is_alt || input.composing || scrolled_back {
                    echo_dirty = replica.local_echo.reset_to_probing();
                } else if input.action != KeyAction::Release {
                    let has_ctrl_alt_super =
                        (input.mods.0 & (Mods::CTRL | Mods::ALT | Mods::SUPER)) != 0;
                    if bytes == b"\x7f" || bytes == b"\x08" {
                        echo_dirty = replica.local_echo.on_backspace();
                    } else if !has_ctrl_alt_super
                        && !input.utf8.is_empty()
                        && bytes == input.utf8.as_bytes()
                        && let Some((grapheme, span)) = classify_printable_grapheme(&input.utf8)
                    {
                        if replica.ensure_frame_fresh().is_ok()
                            && let Some(frame) = replica.last_frame.as_ref()
                        {
                            echo_dirty =
                                replica.local_echo.on_printable(grapheme, span, frame, now);
                        }
                    } else {
                        echo_dirty = replica.local_echo.reset_to_probing();
                    }
                }
            } else if replica.local_echo.has_pending() || replica.local_echo.has_probe() {
                echo_dirty = replica.local_echo.reset_to_probing();
            }
            bytes
        };
        self.left_click_tracker.reset();
        self.cursor_blink_epoch = now;
        if snap_dirty || echo_dirty {
            self.mark_dirty();
        }
        Some(WireFrame::PtyInput {
            tab_id,
            data: Bytes::from(bytes),
        })
    }


    /// Encodes pasted text using `dorat_vt::encode_paste`, automatically checking DEC mode 2004.
    /// If the active viewport was scrolled up in scrollback, snaps to bottom and bumps `dirty_gen`.
    pub fn encode_paste(&mut self, text: &str) -> Option<WireFrame> {
        let tab_id = self.viewed_tab_id.clone()?;
        let replica = self.replicas.get_mut(&tab_id)?;
        let bracketed = replica.vt.terminal().is_mode_enabled(2004, false);
        let bytes = encode_paste(text.as_bytes(), bracketed);
        if bytes.is_empty() {
            return None;
        }
        let cleared_smooth = replica.clear_smooth_scroll();
        let scrolled_back = replica.viewport_scroll_offset > 0 || cleared_smooth;
        let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
        replica.viewport_scroll_offset = 0;
        if !replica.vt.terminal().has_selection() {
            replica.vt.terminal_mut().clear_selection_anchor();
        }
        let echo_cleared = replica.local_echo.reset_to_probing();
        self.cursor_blink_epoch = Instant::now();
        if scrolled_back {
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
            replica.render_dirty = true;
            self.mark_dirty();
        } else if echo_cleared {
            self.mark_dirty();
        }
        Some(WireFrame::PtyInput {
            tab_id,
            data: Bytes::from(bytes),
        })
    }


    pub(super) fn suppress_key_up(&mut self, input: &KeyDownInput) {
        let eff_key = if input.physical_key != 0 {
            input.physical_key
        } else {
            input.key_input.as_ref().map_or(0, |k| k.key as u32)
        };
        if eff_key != 0 && !self.suppressed_key_ups.contains(&eff_key) {
            self.suppressed_key_ups.push(eff_key);
        }
    }

    pub(super) fn text_field_key_classification(
        &self,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
    ) -> (bool, bool, bool, bool, bool) {
        let is_altgr = !is_macos && mods.ctrl && mods.alt && !mods.shift && !mods.super_key;
        let is_macos_opt_printable = is_macos
            && mods.alt
            && !mods.ctrl
            && !mods.super_key
            && matches!(key, KeyCode::Char(_) | KeyCode::Space);
        let is_platform_paste = if is_macos {
            mods == KeyMods::SUPER && key == KeyCode::Char('v')
        } else {
            mods.ctrl && !mods.alt && !mods.shift && !mods.super_key && key == KeyCode::Char('v')
        };
        let bound = if is_altgr {
            None
        } else {
            self.local_config.keybindings.match_binding(mods, key)
        };
        let is_paste = is_platform_paste || bound == Some(KeyActionId::Paste);
        let is_paste_escaped = bound == Some(KeyActionId::PasteEscaped);
        let is_platform_copy = if is_macos {
            mods == KeyMods::SUPER && key == KeyCode::Char('c')
        } else {
            mods.ctrl && !mods.alt && !mods.shift && !mods.super_key && key == KeyCode::Char('c')
        };
        let is_copy = is_platform_copy || bound == Some(KeyActionId::Copy);
        (
            is_altgr,
            is_macos_opt_printable,
            is_paste,
            is_paste_escaped,
            is_copy,
        )
    }

    pub(super) fn paste_into_text_field(
        field: &mut TextFieldState,
        payload: ClipboardPayload,
        escaped: bool,
    ) -> bool {
        match payload {
            ClipboardPayload::Text(s) => {
                let text = if escaped {
                    dorat_core::attachment::escape_for_paste_escaped(&s)
                } else {
                    s
                };
                if text.is_empty() {
                    false
                } else {
                    field.paste(&text)
                }
            }
            ClipboardPayload::Files(paths) => {
                if !escaped {
                    return false;
                }
                let text = dorat_core::attachment::join_paste_escaped_paths(&paths);
                if text.is_empty() {
                    false
                } else {
                    field.paste(&text)
                }
            }
            ClipboardPayload::Png(_) | ClipboardPayload::Dib(_) => false,
        }
    }

    /// Single-lock physical key release handler matching the unified 8-layer focus hierarchy.
    pub fn handle_key_up(&mut self, key_input: KeyInput) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let code = key_input.key as u32;
        if code != 0
            && let Some(pos) = self.suppressed_key_ups.iter().position(|&k| k == code)
        {
            self.suppressed_key_ups.remove(pos);
            return eff;
        }
        if self.is_recording_shortcut()
            || self.overlays.modal().is_open()
            || self.overlays.inline_tab_rename().is_some()
            || self.is_search_bar_focused()
            || self.overlays.context_menu().is_some()
            || self.is_selection_mode_active()
            || self.terminal_ime_active()
        {
            return eff;
        }
        if let Some(frame) = self.encode_key_at(key_input, Instant::now()) {
            eff.outbound.push(frame);
        }
        eff
    }

    /// Single-lock key dispatch combining shortcut recording, text-field capture, modal/menu
    /// routing, configured keybindings, and optional raw PTY key encoding.
    pub fn handle_key_down(&mut self, input: KeyDownInput) -> (KeyOutcome, ViewEffects) {
        self.handle_key_down_at(input, Instant::now())
    }


    /// Deterministic-clock variant of [`Self::handle_key_down`].
    pub fn handle_key_down_at(
        &mut self,
        mut input: KeyDownInput,
        now: Instant,
    ) -> (KeyOutcome, ViewEffects) {
        if let Some(meta) = input.option_meta.take()
            && !self.is_capturing_text_input()
            && !self.overlays.modal().is_open()
            && match self.local_config.macos_option_as_alt {
                dorat_core::config::MacosOptionAsAlt::False => false,
                dorat_core::config::MacosOptionAsAlt::True => true,
                dorat_core::config::MacosOptionAsAlt::Left => meta.left,
                dorat_core::config::MacosOptionAsAlt::Right => meta.right && !meta.left,
            }
        {
            input.key_input = Some(meta.key_input);
        }
        let eff_key = if input.physical_key != 0 {
            input.physical_key
        } else {
            input.key_input.as_ref().map_or(0, |k| k.key as u32)
        };
        let (outcome, eff) = self.handle_key_down_at_inner(input, now);
        if outcome == KeyOutcome::TextInput
            && eff_key != 0
            && !self.suppressed_key_ups.contains(&eff_key)
        {
            self.suppressed_key_ups.push(eff_key);
        }
        (outcome, eff)
    }

    pub(super) fn handle_key_down_at_inner(
        &mut self,
        input: KeyDownInput,
        now: Instant,
    ) -> (KeyOutcome, ViewEffects) {
        let mut eff = ViewEffects::default();
        let mods = input.mods;
        let is_macos = input.is_macos;

        // macOS `performKeyEquivalent:` preflight: bare/shift-only keys pass through untouched
        // unless the shortcut recorder is active (preserves CJK IME Escape/Return handling).
        if input.is_key_equivalent
            && !mods.super_key
            && !mods.ctrl
            && !mods.alt
            && !self.is_recording_shortcut()
        {
            return (KeyOutcome::PassThrough, eff);
        }

        self.is_macos = is_macos;
        let is_altgr = !is_macos && mods.ctrl && mods.alt && !mods.shift && !mods.super_key;

        // 1. Shortcut recorder captures ALL keystrokes.
        if let ActiveModal::Settings {
            recording_action: Some(rec_action),
            ..
        } = *self.overlays.modal()
        {
            self.suppress_key_up(&input);
            let Some(key) = input.key else {
                return (KeyOutcome::Consumed, eff);
            };
            if key == KeyCode::Escape {
                if let Some(ActiveModal::Settings {
                    recording_action, ..
                }) = self.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    self.mark_dirty();
                }
                return (KeyOutcome::Consumed, eff);
            }
            if (key == KeyCode::Backspace || key == KeyCode::Delete) && mods.is_empty() {
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.prepare_config_commit(
                    &[ConfigPatch::Keybinding(rec_action, None)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
                return (KeyOutcome::Consumed, eff);
            }
            let candidate = KeyBinding::new(mods, key);
            if let Some(conflict) = self
                .local_config
                .keybindings
                .find_conflict(rec_action, candidate)
            {
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = Some((rec_action, conflict, candidate));
                    self.mark_dirty();
                }
            } else {
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.prepare_config_commit(
                    &[ConfigPatch::Keybinding(rec_action, Some(candidate))],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            return (KeyOutcome::Consumed, eff);
        }

        // 2. Command Palette sits directly below Shortcut Recorder and above all other layers;
        //    exclusive except for QuitGui and QuitStopServer.
        if matches!(*self.overlays.modal(), ActiveModal::CommandPalette { .. }) {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            let Some(key) = input.key else {
                if is_altgr || (!mods.ctrl && !mods.super_key) {
                    return (KeyOutcome::TextInput, eff);
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            };
            let (is_altgr, is_macos_opt_printable, is_paste, is_paste_escaped, is_copy) =
                self.text_field_key_classification(mods, key, is_macos);
            if !is_altgr && !is_macos_opt_printable {
                match self.local_config.keybindings.match_binding(mods, key) {
                    Some(KeyActionId::QuitGui) => {
                        eff.merge(self.execute_at(WindowCommand::QuitGui, now));
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    Some(KeyActionId::QuitStopServer) => {
                        eff.merge(self.execute_at(WindowCommand::QuitStopServer, now));
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    _ => {}
                }
            }
            match key {
                KeyCode::Escape => {
                    self.replace_active_modal(ActiveModal::None, &mut eff);
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                KeyCode::ArrowDown | KeyCode::ArrowUp => {
                    let lang = self.resolved_language();
                    let next_selected = match self.overlays.modal() {
                        ActiveModal::CommandPalette {
                            field, selected, ..
                        } => {
                            let len =
                                crate::modals::filter_command_palette_actions(&field.text, lang)
                                    .len();
                            if len == 0 {
                                None
                            } else if key == KeyCode::ArrowDown {
                                Some((*selected + 1).min(len - 1))
                            } else {
                                Some(selected.saturating_sub(1))
                            }
                        }
                        _ => None,
                    };
                    if let Some(next_sel) = next_selected {
                        let (platform, win_w, win_h) = self.chrome_layout_size();
                        let next_scroll_y = self
                            .ensure_chrome_layout(platform, win_w, win_h)
                            .modal
                            .as_ref()
                            .and_then(|layout| {
                                let vp = layout.scroll_viewport?;
                                let btn = layout.scroll_buttons.get(next_sel)?;
                                let cur_scroll_y = layout.scroll_y;
                                let max_scroll = layout.max_scroll();
                                let item_top = (btn.rect.y - vp.y) + cur_scroll_y;
                                let item_bottom = item_top + btn.rect.h;
                                let mut next = cur_scroll_y;
                                if item_top < cur_scroll_y {
                                    next = item_top;
                                } else if item_bottom > cur_scroll_y + vp.h {
                                    next = (item_bottom - vp.h).max(0.0);
                                }
                                Some(next.clamp(0.0, max_scroll))
                            });
                        if let Some(ActiveModal::CommandPalette {
                            selected, scroll_y, ..
                        }) = self.overlays.open_modal_mut()
                        {
                            *selected = next_sel;
                            if let Some(sy) = next_scroll_y {
                                *scroll_y = sy;
                            }
                        }
                        self.mark_dirty();
                    }
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                KeyCode::Enter => {
                    let lang = self.resolved_language();
                    let chosen = match self.overlays.modal() {
                        ActiveModal::CommandPalette {
                            field, selected, ..
                        } => crate::modals::filter_command_palette_actions(&field.text, lang)
                            .get(*selected)
                            .copied(),
                        _ => None,
                    };
                    // Close Command Palette BEFORE executing the chosen action.
                    self.replace_active_modal(ActiveModal::None, &mut eff);
                    if let Some(action) = chosen
                        && let Some(cmd) = CommandRouter::from_key_action(action)
                    {
                        eff.merge(self.execute_at(cmd, now));
                    }
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                _ => {
                    if is_paste {
                        self.suppress_key_up(&input);
                        return (KeyOutcome::RequestPaste { escaped: false }, eff);
                    }
                    if is_paste_escaped {
                        self.suppress_key_up(&input);
                        return (KeyOutcome::RequestPaste { escaped: true }, eff);
                    }
                    if is_copy {
                        if let ActiveModal::CommandPalette { field, .. } = self.overlays.modal()
                            && let Some(text) = field.copy()
                        {
                            eff.actions.push(ClientAction::CopyClipboard(text));
                        }
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    let is_functional_or_ctrl = (!is_altgr
                        && !is_macos_opt_printable
                        && (mods.ctrl || mods.alt || mods.super_key))
                        || matches!(
                            key,
                            KeyCode::Tab
                                | KeyCode::Backspace
                                | KeyCode::Delete
                                | KeyCode::ArrowLeft
                                | KeyCode::ArrowRight
                                | KeyCode::Home
                                | KeyCode::End
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                        );
                    if !is_functional_or_ctrl {
                        return (KeyOutcome::TextInput, eff);
                    }
                    if let Some(ActiveModal::CommandPalette {
                        field, selected, scroll_y
                    }) = self.overlays.open_modal_mut()
                    {
                        let before = field.text.clone();
                        if let TextFieldKeyResult::Copy(text) = field.handle_key(mods, key, is_macos) {
                            eff.actions.push(ClientAction::CopyClipboard(text));
                        }
                        if field.text != before {
                            *selected = 0;
                            *scroll_y = 0.0;
                        }
                        self.mark_dirty();
                    }
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
            }
        }

        // 3. Open foreground ActiveModal (focused TextField first, then non-text modal surface).
        //    Always takes priority over stale background InlineTabRename or SearchBar.
        if self.overlays.modal().is_open() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            if let Some(key) = input.key {
                let is_macos_opt_printable = is_macos
                    && mods.alt
                    && !mods.ctrl
                    && !mods.super_key
                    && matches!(key, KeyCode::Char(_) | KeyCode::Space);
                if !is_altgr
                    && !is_macos_opt_printable
                    && !matches!(
                        *self.overlays.modal(),
                        ActiveModal::ConfirmQuit { .. } | ActiveModal::ConfirmQuitStopServer
                    )
                {
                    match self.local_config.keybindings.match_binding(mods, key) {
                        Some(KeyActionId::QuitGui) => {
                            eff.merge(self.execute_at(WindowCommand::QuitGui, now));
                            self.suppress_key_up(&input);
                            return (KeyOutcome::Consumed, eff);
                        }
                        Some(KeyActionId::QuitStopServer) => {
                            eff.merge(self.execute_at(WindowCommand::QuitStopServer, now));
                            self.suppress_key_up(&input);
                            return (KeyOutcome::Consumed, eff);
                        }
                        _ => {}
                    }
                }
            }

            if self.overlays.modal().focused_text_field().is_some() {
                let Some(key) = input.key else {
                    if is_altgr || (!mods.ctrl && !mods.super_key) {
                        return (KeyOutcome::TextInput, eff);
                    }
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                };
                let (is_altgr, is_macos_opt_printable, is_paste, is_paste_escaped, is_copy) =
                    self.text_field_key_classification(mods, key, is_macos);
                if is_paste {
                    self.suppress_key_up(&input);
                    return (KeyOutcome::RequestPaste { escaped: false }, eff);
                }
                if is_paste_escaped {
                    self.suppress_key_up(&input);
                    return (KeyOutcome::RequestPaste { escaped: true }, eff);
                }
                if is_copy {
                    if let Some(field) = self.overlays.modal().focused_text_field()
                        && let Some(text) = field.copy()
                    {
                        eff.actions.push(ClientAction::CopyClipboard(text));
                    }
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                let is_functional_or_ctrl = (!is_altgr
                    && !is_macos_opt_printable
                    && (mods.ctrl || mods.alt || mods.super_key))
                    || matches!(
                        key,
                        KeyCode::Escape
                            | KeyCode::Enter
                            | KeyCode::Tab
                            | KeyCode::Backspace
                            | KeyCode::Delete
                            | KeyCode::ArrowLeft
                            | KeyCode::ArrowRight
                            | KeyCode::ArrowUp
                            | KeyCode::ArrowDown
                            | KeyCode::Home
                            | KeyCode::End
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                    );
                if !is_functional_or_ctrl {
                    return (KeyOutcome::TextInput, eff);
                }
                self.handle_modal_key(mods, key, is_macos, now, &mut eff);
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }

            if let Some(key) = input.key {
                if !is_altgr
                    && self.local_config.keybindings.match_binding(mods, key)
                        == Some(KeyActionId::CloseTab)
                    && let ActiveModal::ConfirmCloseTab { tab_id, .. } = self.overlays.modal()
                {
                    let tid = tab_id.clone();
                    self.apply_modal_action(ModalAction::CloseTabConfirm(tid), now, &mut eff);
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                self.handle_modal_key(mods, key, is_macos, now, &mut eff);
            }
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        // 4. Inline topbar tab rename input.
        if self.overlays.inline_tab_rename().is_some() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            let Some(key) = input.key else {
                if is_altgr || (!mods.ctrl && !mods.super_key) {
                    return (KeyOutcome::TextInput, eff);
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            };
            let (is_altgr, is_macos_opt_printable, is_paste, is_paste_escaped, is_copy) =
                self.text_field_key_classification(mods, key, is_macos);
            if is_paste {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: false }, eff);
            }
            if is_paste_escaped {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: true }, eff);
            }
            if is_copy {
                if let Some(inline) = self.overlays.inline_tab_rename()
                    && let Some(text) = inline.field.copy()
                {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            let is_functional_or_ctrl = (!is_altgr
                && !is_macos_opt_printable
                && (mods.ctrl || mods.alt || mods.super_key))
                || matches!(
                    key,
                    KeyCode::Escape
                        | KeyCode::Enter
                        | KeyCode::Tab
                        | KeyCode::Backspace
                        | KeyCode::Delete
                        | KeyCode::ArrowLeft
                        | KeyCode::ArrowRight
                        | KeyCode::ArrowUp
                        | KeyCode::ArrowDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                );
            if !is_functional_or_ctrl {
                return (KeyOutcome::TextInput, eff);
            }
            let res = self
                .overlays
                .edit_inline_rename_field(|field| field.handle_key(mods, key, is_macos))
                .expect("checked some");
            match res {
                TextFieldKeyResult::Submit => {
                    if let Some(inline) = self.overlays.take_inline_rename() {
                        let trimmed = inline.field.text.trim();
                        let custom_title = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        };
                        if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
                            tab_id: inline.tab_id,
                            custom_title,
                        }) {
                            eff.outbound.push(f);
                        }
                        self.mark_dirty();
                    }
                }
                TextFieldKeyResult::Cancel => {
                    let _ = self.overlays.take_inline_rename();
                    self.mark_dirty();
                }
                TextFieldKeyResult::Copy(text) => {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                    self.mark_dirty();
                }
                TextFieldKeyResult::Handled => {
                    self.mark_dirty();
                }
                TextFieldKeyResult::RequestPaste | TextFieldKeyResult::Ignored => {}
            }
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        // 5. Focused Search Bar input.
        if self.is_search_bar_focused() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            let Some(key) = input.key else {
                if is_altgr || (!mods.ctrl && !mods.super_key) {
                    return (KeyOutcome::TextInput, eff);
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            };
            let (is_altgr, is_macos_opt_printable, is_paste, is_paste_escaped, is_copy) =
                self.text_field_key_classification(mods, key, is_macos);
            if is_paste {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: false }, eff);
            }
            if is_paste_escaped {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: true }, eff);
            }
            if is_copy {
                if let Some(text) = self.search.field.copy() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            if key == KeyCode::Escape {
                self.close_search_bar();
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            if key == KeyCode::Enter {
                self.step_search_match(!mods.shift);
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            if is_macos
                && is_macos_opt_printable
                && let Some(action) = self.local_config.keybindings.match_binding(mods, key)
                && let Some(cmd) = CommandRouter::from_key_action(action)
            {
                eff.merge(self.execute_at(cmd, now));
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            if !is_macos
                && mods.ctrl
                && mods.shift
                && !mods.super_key
                && !mods.alt
                && let Some(action) = self.local_config.keybindings.match_binding(mods, key)
                && let Some(cmd) = CommandRouter::from_key_action(action)
            {
                eff.merge(self.execute_at(cmd, now));
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            let is_functional_or_ctrl = (!is_altgr
                && !is_macos_opt_printable
                && (mods.ctrl || mods.alt || mods.super_key))
                || matches!(
                    key,
                    KeyCode::Escape
                        | KeyCode::Enter
                        | KeyCode::Tab
                        | KeyCode::Backspace
                        | KeyCode::Delete
                        | KeyCode::ArrowLeft
                        | KeyCode::ArrowRight
                        | KeyCode::ArrowUp
                        | KeyCode::ArrowDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                );
            if !is_functional_or_ctrl {
                return (KeyOutcome::TextInput, eff);
            }
            let before_text = self.search.field.text.clone();
            let res = self.search.field.handle_key(mods, key, is_macos);
            match res {
                TextFieldKeyResult::Copy(text) => {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                    if self.search.field.text != before_text {
                        self.run_search_now(false);
                    }
                    self.mark_dirty();
                }
                TextFieldKeyResult::Handled => {
                    if self.search.field.text != before_text {
                        self.run_search_now(false);
                    }
                    self.mark_dirty();
                }
                TextFieldKeyResult::Ignored => {
                    if let Some(action) = self.local_config.keybindings.match_binding(mods, key)
                        && let Some(cmd) = CommandRouter::from_key_action(action)
                    {
                        eff.merge(self.execute_at(cmd, now));
                    }
                }
                TextFieldKeyResult::Submit
                | TextFieldKeyResult::Cancel
                | TextFieldKeyResult::RequestPaste => {}
            }
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        // 6. Open context menu (intercepts all keys) or popover (Esc and SshHosts nav only).
        if self.overlays.context_menu().is_some() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            if let Some(key) = input.key {
                self.handle_context_menu_key(key, now, &mut eff);
            }
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        if let Some(key) = input.key {
            if self.overlays.popover() == PopoverKind::SshHosts {
                if self.local_config.keybindings.match_binding(mods, key)
                    == Some(KeyActionId::OpenSshMenu)
                {
                    self.overlays.close_ssh_popover();
                    self.mark_dirty();
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                match key {
                    KeyCode::Escape => {
                        self.overlays.close_ssh_popover();
                        self.mark_dirty();
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    KeyCode::ArrowDown => {
                        self.move_ssh_popover_selection(1);
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    KeyCode::ArrowUp => {
                        self.move_ssh_popover_selection(-1);
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    KeyCode::Enter => {
                        let sel = self.overlays.ssh_popover_selected_index();
                        let action = if sel < self.effective_ssh_hosts().len() {
                            PopoverAction::ConnectSshHost(sel)
                        } else {
                            PopoverAction::OpenSshSettings
                        };
                        self.apply_popover_action(action, now, &mut eff);
                        self.suppress_key_up(&input);
                        return (KeyOutcome::Consumed, eff);
                    }
                    _ => {}
                }
            }
            if self.overlays.popover() != PopoverKind::None && key == KeyCode::Escape {
                self.overlays.set_popover(PopoverKind::None);
                self.mark_dirty();
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
        }

        // 7. Selection Mode (exclusive across press/release/text commit).
        if self.is_selection_mode_active() {
            if let Some(key) = input.key {
                if let Some(action) = self.local_config.keybindings.match_binding(mods, key) {
                    match action {
                        KeyActionId::Copy => {
                            if let Some(text) = self.copy_selection() {
                                eff.actions.push(ClientAction::CopyClipboard(text));
                            }
                            self.exit_selection_mode(false);
                            self.suppress_key_up(&input);
                            return (KeyOutcome::Consumed, eff);
                        }
                        KeyActionId::ToggleSelectionMode => {
                            self.exit_selection_mode(true);
                            self.suppress_key_up(&input);
                            return (KeyOutcome::Consumed, eff);
                        }
                        other => {
                            self.exit_selection_mode(false);
                            if let Some(cmd) = CommandRouter::from_key_action(other) {
                                eff.merge(self.execute_at(cmd, now));
                            }
                            self.suppress_key_up(&input);
                            return (KeyOutcome::Consumed, eff);
                        }
                    }
                }
                self.handle_selection_mode_key(mods, key, is_macos, &mut eff);
            }
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        // 8. TerminalSession / Shell Pass-through.
        //    Visible but unfocused Search Bar intercepts bare Esc only.
        if self.search.visible && input.key == Some(KeyCode::Escape) && mods.is_empty() {
            self.close_search_bar();
            self.suppress_key_up(&input);
            return (KeyOutcome::Consumed, eff);
        }

        // Global configurable Shortcut Actions routed through CommandRouter.
        if !input.has_marked_text
            && let Some(key) = input.key
            && let Some(action) = self.local_config.keybindings.match_binding(mods, key)
        {
            if action == KeyActionId::Paste {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: false }, eff);
            }
            if action == KeyActionId::PasteEscaped {
                self.suppress_key_up(&input);
                return (KeyOutcome::RequestPaste { escaped: true }, eff);
            }
            if action == KeyActionId::Copy {
                if let Some(text) = self.copy_selection() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                    self.suppress_key_up(&input);
                    return (KeyOutcome::Consumed, eff);
                }
                let bare_sigint = mods == KeyMods::CTRL && key == KeyCode::Char('c');
                if bare_sigint {
                    if let Some(ki) = input.key_input {
                        if let Some(frame) = self.encode_key_at(ki, now) {
                            eff.outbound.push(frame);
                        }
                        return (KeyOutcome::Consumed, eff);
                    }
                    return (KeyOutcome::PassThrough, eff);
                }
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
            if let Some(cmd) = CommandRouter::from_key_action(action) {
                eff.merge(self.execute_at(cmd, now));
                self.suppress_key_up(&input);
                return (KeyOutcome::Consumed, eff);
            }
        }

        // Unmatched terminal key (including `key: None`): encode immediately if caller supplied `key_input`.
        if !input.has_marked_text
            && let Some(ki) = input.key_input
        {
            if let Some(frame) = self.encode_key_at(ki, now) {
                eff.outbound.push(frame);
            }
            return (KeyOutcome::Consumed, eff);
        }

        (KeyOutcome::PassThrough, eff)
    }

    /// Commits text following the unified 8-layer static focus priority.
    pub fn handle_text_commit(&mut self, text: &str) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if let Some(ActiveModal::CommandPalette {
            field,
            selected,
            scroll_y,
        }) = self.overlays.open_modal_mut()
        {
            field.commit_text(text);
            *selected = 0;
            *scroll_y = 0.0;
            self.mark_dirty();
            return true;
        }
        if self.overlays.modal().is_open() {
            if let Some(field) = self
                .overlays
                .open_modal_mut()
                .and_then(ActiveModal::focused_text_field_mut)
            {
                field.commit_text(text);
                self.mark_dirty();
            }
            return true;
        }
        if self
            .overlays
            .edit_inline_rename_field(|field| field.commit_text(text))
            .is_some()
        {
            self.mark_dirty();
            return true;
        }
        if self.is_search_bar_focused() {
            self.search.field.commit_text(text);
            self.run_search_now(false);
            return true;
        }
        self.overlays.context_menu().is_some() || self.is_selection_mode_active()
    }

    /// Updates active IME preedit text following the unified 8-layer static focus priority.
    pub fn handle_text_preedit(&mut self, preedit: &str) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if self.overlays.modal().is_open() {
            if let Some(field) = self
                .overlays
                .open_modal_mut()
                .and_then(ActiveModal::focused_text_field_mut)
            {
                field.set_preedit(preedit);
                self.mark_dirty();
            }
            return true;
        }
        if self
            .overlays
            .edit_inline_rename_field(|field| field.set_preedit(preedit))
            .is_some()
        {
            self.mark_dirty();
            return true;
        }
        if self.is_search_bar_focused() {
            self.search.field.set_preedit(preedit);
            self.mark_dirty();
            return true;
        }
        if self.overlays.context_menu().is_some() || self.is_selection_mode_active() {
            return true;
        }
        self.set_terminal_ime_active(!preedit.is_empty());
        false
    }

    /// Clears active IME preedit without mutating text, following the unified focus priority.
    pub fn clear_text_preedit(&mut self) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if self.overlays.modal().is_open() {
            if let Some(field) = self
                .overlays
                .open_modal_mut()
                .and_then(ActiveModal::focused_text_field_mut)
                && field.clear_preedit()
            {
                self.mark_dirty();
            }
            return true;
        }
        if let Some(cleared) = self
            .overlays
            .edit_inline_rename_field(TextFieldState::clear_preedit)
        {
            if cleared {
                self.mark_dirty();
            }
            return true;
        }
        if self.is_search_bar_focused() {
            if self.search.field.clear_preedit() {
                self.mark_dirty();
            }
            return true;
        }
        if self.overlays.context_menu().is_some() || self.is_selection_mode_active() {
            return true;
        }
        self.set_terminal_ime_active(false);
        false
    }

    /// Routes clipboard paste and OS drag-drop payloads strictly under the 8-layer focus hierarchy.
    pub fn handle_clipboard_paste(
        &mut self,
        payload: ClipboardPayload,
        escaped: bool,
    ) -> (Option<(TabId, u64, AttachmentPayload)>, ViewEffects) {
        let mut eff = ViewEffects::default();
        if self.is_recording_shortcut() {
            return (None, eff);
        }
        if let Some(ActiveModal::CommandPalette {
            field,
            selected,
            scroll_y,
        }) = self.overlays.open_modal_mut()
        {
            if Self::paste_into_text_field(field, payload, escaped) {
                *selected = 0;
                *scroll_y = 0.0;
                self.mark_dirty();
            }
            return (None, eff);
        }
        if self.overlays.modal().is_open() {
            if let Some(field) = self
                .overlays
                .open_modal_mut()
                .and_then(ActiveModal::focused_text_field_mut)
                && Self::paste_into_text_field(field, payload, escaped)
            {
                self.mark_dirty();
            }
            return (None, eff);
        }
        if self.overlays.inline_tab_rename().is_some() {
            if self
                .overlays
                .edit_inline_rename_field(|field| {
                    Self::paste_into_text_field(field, payload, escaped)
                })
                == Some(true)
            {
                self.mark_dirty();
            }
            return (None, eff);
        }
        if self.is_search_bar_focused() {
            if Self::paste_into_text_field(&mut self.search.field, payload, escaped) {
                self.run_search_now(false);
            }
            return (None, eff);
        }
        if self.overlays.context_menu().is_some() {
            return (None, eff);
        }
        if self.is_selection_mode_active() {
            self.exit_selection_mode(false);
        }
        match payload {
            ClipboardPayload::Text(s) => {
                let text = if escaped {
                    dorat_core::attachment::escape_for_paste_escaped(&s)
                } else {
                    s
                };
                if !text.is_empty()
                    && let Some(frame) = self.encode_paste(&text)
                {
                    eff.outbound.push(frame);
                }
                (None, eff)
            }
            ClipboardPayload::Files(paths) => {
                if paths.is_empty() {
                    return (None, eff);
                }
                if escaped {
                    let text = dorat_core::attachment::join_paste_escaped_paths(&paths);
                    if !text.is_empty()
                        && let Some(frame) = self.encode_paste(&text)
                    {
                        eff.outbound.push(frame);
                    }
                    return (None, eff);
                }
                let Some(tab_id) = self.viewed_tab_id.clone() else {
                    return (None, eff);
                };
                (
                    Some((
                        tab_id,
                        self.connection_gen(),
                        AttachmentPayload::DroppedFiles { paths },
                    )),
                    eff,
                )
            }
            ClipboardPayload::Png(bytes) => {
                if escaped || bytes.is_empty() {
                    return (None, eff);
                }
                let Some(tab_id) = self.viewed_tab_id.clone() else {
                    return (None, eff);
                };
                (
                    Some((
                        tab_id,
                        self.connection_gen(),
                        AttachmentPayload::PastedImage {
                            raw_image_bytes: bytes,
                            filename_hint: "clipboard.png".to_string(),
                        },
                    )),
                    eff,
                )
            }
            ClipboardPayload::Dib(bytes) => {
                if escaped || bytes.is_empty() {
                    return (None, eff);
                }
                let Some(tab_id) = self.viewed_tab_id.clone() else {
                    return (None, eff);
                };
                (
                    Some((
                        tab_id,
                        self.connection_gen(),
                        AttachmentPayload::PastedDib { dib_bytes: bytes },
                    )),
                    eff,
                )
            }
        }
    }

    /// Returns selected text from the focused UI text field (never exposing masked passwords)
    /// or the active terminal selection when no modal is open.
    pub fn handle_copy_request(&self) -> Option<String> {
        if self.is_recording_shortcut() {
            return None;
        }
        if self.overlays.modal().is_open() {
            return self.overlays.modal().focused_text_field().and_then(|f| f.copy());
        }
        if let Some(inline) = self.overlays.inline_tab_rename() {
            return inline.field.copy();
        }
        if self.is_search_bar_focused() {
            return self.search.field.copy();
        }
        if self.overlays.context_menu().is_some() {
            return None;
        }
        self.copy_selection()
    }
}
