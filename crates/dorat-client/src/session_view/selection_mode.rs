use dorat_core::keybindings::{KeyCode, KeyMods};
use dorat_core::workspace::TabId;
use dorat_vt::{AnchorId, SelectionGranularity, Terminal};

use super::WindowSessionView;
use super::replica::pin_or_update;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionModeGranularity {
    None,
    Char,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionKeyIntent {
    Exit { clear_selection: bool },
    CopyAndExit,
    Toggle(SelectionModeGranularity),
    Move { target: (u16, u32), extend: bool },
    Ignore,
}

pub(super) struct SelectionMode {
    cursor: (u16, u32),
    anchor: Option<(u16, u32)>,
    granularity: SelectionModeGranularity,
    is_alt_screen: bool,
    cursor_pin: Option<AnchorId>,
    anchor_pin: Option<AnchorId>,
    viewport_pin: Option<AnchorId>,
}

impl SelectionMode {
    pub(super) fn enter(term: &mut Terminal) -> Self {
        let _ = term.clear_selection();
        let sb = term.scrollbar();
        let top = sb.offset as u32;
        let len = (sb.len as u32).max(1);
        let bottom_excl = top.saturating_add(len);
        let cur = term.cursor_screen_pos();
        let cursor = if cur.1 >= top && cur.1 < bottom_excl {
            (term.clamp_screen_col(cur.0, cur.1), cur.1)
        } else {
            (0, bottom_excl.saturating_sub(1))
        };
        let is_alt_screen = term.is_alt_screen();
        let cursor_pin = term.track_screen_anchor(cursor);
        let viewport_pin = term.track_screen_anchor((0, top));
        Self {
            cursor,
            anchor: None,
            granularity: SelectionModeGranularity::None,
            is_alt_screen,
            cursor_pin,
            anchor_pin: None,
            viewport_pin,
        }
    }

    #[allow(dead_code)]
    pub(super) fn cursor(&self) -> (u16, u32) {
        self.cursor
    }

    pub(super) fn release(self, term: &mut Terminal, clear_selection: bool) {
        for id in [self.cursor_pin, self.anchor_pin, self.viewport_pin]
            .into_iter()
            .flatten()
        {
            term.untrack_anchor(id);
        }
        if clear_selection {
            let _ = term.clear_selection();
        }
    }

    /// Moves the virtual selection cursor, updates pins, and returns `Some(new_top)` when the
    /// cursor moved off-screen so the caller can scroll the viewport.
    pub(super) fn move_cursor(
        &mut self,
        term: &mut Terminal,
        target: (u16, u32),
        extend: bool,
    ) -> Option<u32> {
        let max_row = term.total_rows().saturating_sub(1) as u32;
        let row = target.1.min(max_row);
        let col = term.clamp_screen_col(target.0, row);
        let next_cursor = (col, row);
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
                pin_or_update(term, &mut self.anchor_pin, self.cursor);
            }
        } else if self.granularity == SelectionModeGranularity::None {
            self.anchor = None;
            if let Some(ap) = self.anchor_pin.take() {
                term.untrack_anchor(ap);
            }
            let _ = term.clear_selection();
        }
        self.cursor = next_cursor;
        pin_or_update(term, &mut self.cursor_pin, next_cursor);
        if let Some(anchor) = self.anchor {
            apply_selection(term, self.granularity, anchor, next_cursor);
        }
        // Screen anchors are absolute and independent of scroll offset, so re-pinning before
        // returning `new_top` matches pinning after scroll.
        let sb = term.scrollbar();
        let top = sb.offset as u32;
        let len = (sb.len as u32).max(1);
        let new_top = if row < top {
            Some(row)
        } else if row >= top.saturating_add(len) {
            Some(row.saturating_sub(len - 1))
        } else {
            None
        };
        if let Some(t) = new_top {
            pin_or_update(term, &mut self.viewport_pin, (0, t));
        }
        new_top
    }

    pub(super) fn toggle_granularity(
        &mut self,
        term: &mut Terminal,
        gran: SelectionModeGranularity,
    ) {
        if self.granularity == gran {
            self.granularity = SelectionModeGranularity::None;
            self.anchor = None;
            if let Some(ap) = self.anchor_pin.take() {
                term.untrack_anchor(ap);
            }
            let _ = term.clear_selection();
        } else {
            self.granularity = gran;
            let anchor = self.anchor.unwrap_or(self.cursor);
            self.anchor = Some(anchor);
            pin_or_update(term, &mut self.anchor_pin, anchor);
            if gran != SelectionModeGranularity::None {
                apply_selection(term, gran, anchor, self.cursor);
            }
        }
    }

    /// Re-anchors selection state after terminal output/resize/snapshot mutation, returning `None`
    /// if an alt-screen transition tore down Selection Mode.
    pub(super) fn reconcile_after_mutation(
        mut self,
        term: &mut Terminal,
        prev_alt: bool,
    ) -> Option<Self> {
        let is_alt_now = term.is_alt_screen();
        if prev_alt != is_alt_now || self.is_alt_screen != is_alt_now {
            self.release(term, false);
            return None;
        }
        if let Some(vp) = self.viewport_pin {
            if let Some((_, top_y)) = term.resolve_screen_anchor(vp) {
                let _ = term.scroll_viewport_row(top_y as usize);
            } else {
                let _ = term.scroll_viewport_row(0);
                let _ = term.update_screen_anchor(vp, (0, 0));
            }
        }
        if let Some(cp) = self.cursor_pin {
            if let Some(pos) = term.resolve_screen_anchor(cp) {
                self.cursor = pos;
            } else {
                self.cursor = (0, 0);
                let _ = term.update_screen_anchor(cp, (0, 0));
            }
        }
        if let Some(ap) = self.anchor_pin {
            if let Some(pos) = term.resolve_screen_anchor(ap) {
                self.anchor = Some(pos);
            } else {
                self.anchor = Some((0, 0));
                let _ = term.update_screen_anchor(ap, (0, 0));
            }
        }
        if let Some(anchor) = self.anchor {
            apply_selection(term, self.granularity, anchor, self.cursor);
        }
        Some(self)
    }

    pub(super) fn cursor_viewport(&self, term: &Terminal) -> Option<(u16, u16)> {
        let sb = term.scrollbar();
        let top = sb.offset as u32;
        let end = top.saturating_add(sb.len as u32);
        if self.cursor.1 >= top && self.cursor.1 < end {
            Some((self.cursor.0, (self.cursor.1 - top) as u16))
        } else {
            None
        }
    }

    pub(super) fn key_intent(
        &self,
        term: &Terminal,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
    ) -> SelectionKeyIntent {
        let cursor = self.cursor;
        let (c, r) = term.size();
        let cols = c.max(1);
        let rows = r.max(1);
        let total_rows = term.total_rows().max(1) as u32;
        let no_cmd = !mods.ctrl && !mods.super_key && !mods.alt;
        let word_ext_left = if is_macos {
            mods.alt && mods.shift && !mods.ctrl && !mods.super_key && key == KeyCode::ArrowLeft
        } else {
            mods.ctrl && mods.shift && !mods.alt && !mods.super_key && key == KeyCode::ArrowLeft
        };
        let word_ext_right = if is_macos {
            mods.alt && mods.shift && !mods.ctrl && !mods.super_key && key == KeyCode::ArrowRight
        } else {
            mods.ctrl && mods.shift && !mods.alt && !mods.super_key && key == KeyCode::ArrowRight
        };

        if word_ext_left {
            return SelectionKeyIntent::Move {
                target: term.move_word_prev_start(cursor),
                extend: true,
            };
        }
        if word_ext_right {
            return SelectionKeyIntent::Move {
                target: term.move_word_end(cursor),
                extend: true,
            };
        }

        let mv = |target, extend| SelectionKeyIntent::Move { target, extend };
        match key {
            KeyCode::Escape => SelectionKeyIntent::Exit {
                clear_selection: true,
            },
            KeyCode::Char('q') if no_cmd && !mods.shift => SelectionKeyIntent::Exit {
                clear_selection: true,
            },
            KeyCode::Enter | KeyCode::Char('y') if no_cmd && !mods.shift => {
                SelectionKeyIntent::CopyAndExit
            }
            KeyCode::Char('v') if no_cmd && !mods.shift => {
                SelectionKeyIntent::Toggle(SelectionModeGranularity::Char)
            }
            KeyCode::Char('v') if no_cmd && mods.shift => {
                SelectionKeyIntent::Toggle(SelectionModeGranularity::Line)
            }
            KeyCode::Char('V') if no_cmd => {
                SelectionKeyIntent::Toggle(SelectionModeGranularity::Line)
            }
            KeyCode::ArrowLeft => mv((cursor.0.saturating_sub(1), cursor.1), mods.shift),
            KeyCode::ArrowRight => mv(term.step_screen_right(cursor), mods.shift),
            KeyCode::ArrowUp => mv((cursor.0, cursor.1.saturating_sub(1)), mods.shift),
            KeyCode::ArrowDown => mv((cursor.0, (cursor.1 + 1).min(total_rows - 1)), mods.shift),
            KeyCode::Char('h') if no_cmd && !mods.shift => {
                mv((cursor.0.saturating_sub(1), cursor.1), false)
            }
            KeyCode::Char('l') if no_cmd && !mods.shift => mv(term.step_screen_right(cursor), false),
            KeyCode::Char('k') if no_cmd && !mods.shift => {
                mv((cursor.0, cursor.1.saturating_sub(1)), false)
            }
            KeyCode::Char('j') if no_cmd && !mods.shift => {
                mv((cursor.0, (cursor.1 + 1).min(total_rows - 1)), false)
            }
            KeyCode::Home => mv((0, cursor.1), mods.shift),
            KeyCode::End => mv((cols - 1, cursor.1), mods.shift),
            KeyCode::Char('0') if no_cmd && !mods.shift => mv((0, cursor.1), false),
            KeyCode::Char('$') if no_cmd => mv((cols - 1, cursor.1), false),
            KeyCode::Char('4') if no_cmd && mods.shift => mv((cols - 1, cursor.1), false),
            KeyCode::PageUp => {
                let step = u32::from(rows.saturating_sub(1).max(1));
                mv((cursor.0, cursor.1.saturating_sub(step)), mods.shift)
            }
            KeyCode::PageDown => {
                let step = u32::from(rows.saturating_sub(1).max(1));
                mv(
                    (cursor.0, cursor.1.saturating_add(step).min(total_rows - 1)),
                    mods.shift,
                )
            }
            KeyCode::Char('g') if no_cmd && !mods.shift => mv((0, 0), false),
            KeyCode::Char('g') if no_cmd && mods.shift => mv((0, total_rows - 1), false),
            KeyCode::Char('G') if no_cmd => mv((0, total_rows - 1), false),
            KeyCode::Char('w') if no_cmd && !mods.shift => {
                mv(term.move_word_next_start(cursor), false)
            }
            KeyCode::Char('b') if no_cmd && !mods.shift => {
                mv(term.move_word_prev_start(cursor), false)
            }
            KeyCode::Char('e') if no_cmd && !mods.shift => mv(term.move_word_end(cursor), false),
            _ => SelectionKeyIntent::Ignore,
        }
    }
}

fn apply_selection(
    term: &mut Terminal,
    granularity: SelectionModeGranularity,
    anchor: (u16, u32),
    cursor: (u16, u32),
) {
    match granularity {
        SelectionModeGranularity::Line => {
            let _ = term.set_line_selection_screen(anchor.1, cursor.1);
        }
        SelectionModeGranularity::Char | SelectionModeGranularity::None => {
            let _ = term.set_selection_screen(anchor, cursor);
        }
    }
}


impl WindowSessionView {
    pub fn set_selection(&mut self, start: (u16, u16), end: (u16, u16), rectangle: bool) {
        if let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
        {
            let _ = replica
                .vt
                .terminal_mut()
                .set_selection_viewport(start, end, rectangle);
            replica.render_dirty = true;
            self.mark_dirty();
        }
    }

    pub fn clear_selection(&mut self) {
        self.left_click_tracker.reset();
        if let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
        {
            replica.selecting_drag = false;
            replica.selection_granularity = SelectionGranularity::Cell;
            replica.selection_gesture_changed = false;
            replica.selection_shift_extended = false;
            let _ = replica.vt.terminal_mut().clear_selection();
            replica.render_dirty = true;
            self.mark_dirty();
        }
    }

    pub fn copy_selection(&self) -> Option<String> {
        let tab_id = self.viewed_tab_id.as_deref()?;
        let replica = self.replicas.get(tab_id)?;
        let text = replica.vt.terminal().extract_active_selection_text().ok()??;
        if text.is_empty() { None } else { Some(text) }
    }

    pub fn select_all_active(&mut self) -> bool {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return false;
        };
        let ok = replica.vt.terminal_mut().select_all().unwrap_or(false);
        replica.render_dirty = true;
        self.mark_dirty();
        ok
    }

    pub fn is_selection_mode_active(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .is_some_and(|r| r.overlay.selection_mode.is_some())
    }

    #[allow(dead_code)]
    pub(crate) fn active_selection_cursor(&self) -> Option<((u16, u32), TabId)> {
        let tid = self.viewed_tab_id.clone()?;
        let sm = self.replicas.get(&tid)?.overlay.selection_mode.as_ref()?;
        Some((sm.cursor(), tid))
    }

    pub(crate) fn selection_mode_key_intent(
        &self,
        mods: KeyMods,
        key: dorat_core::keybindings::KeyCode,
        is_macos: bool,
    ) -> Option<SelectionKeyIntent> {
        let replica = self
            .viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))?;
        let sm = replica.overlay.selection_mode.as_ref()?;
        Some(sm.key_intent(replica.vt.terminal(), mods, key, is_macos))
    }

    pub fn selection_mode_cursor_viewport(&self) -> Option<(u16, u16)> {
        let replica = self
            .viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))?;
        replica
            .overlay
            .selection_mode
            .as_ref()?
            .cursor_viewport(replica.vt.terminal())
    }


    pub(crate) fn enter_selection_mode(&mut self) {
        self.unfocus_search_bar();
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        replica.clear_selection_mode(false);
        replica.overlay.selection_mode = Some(SelectionMode::enter(replica.vt.terminal_mut()));
        replica.render_dirty = true;
        self.mark_dirty();
    }

    pub(crate) fn exit_selection_mode(&mut self, clear_selection: bool) {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        if let Some(replica) = self.replicas.get_mut(&tab_id) {
            replica.clear_selection_mode(clear_selection);
        }
        self.mark_dirty();
    }

    pub(crate) fn selection_mode_move(&mut self, target: (u16, u32), extend: bool) {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        let Some(mut sm) = replica.overlay.selection_mode.take() else {
            return;
        };
        if let Some(t) = sm.move_cursor(replica.vt.terminal_mut(), target, extend) {
            replica.scroll_viewport_to_row(t);
        }
        replica.overlay.selection_mode = Some(sm);
        replica.render_dirty = true;
        self.mark_dirty();
    }

    pub(crate) fn selection_mode_toggle_granularity(&mut self, gran: SelectionModeGranularity) {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        let Some(mut sm) = replica.overlay.selection_mode.take() else {
            return;
        };
        sm.toggle_granularity(replica.vt.terminal_mut(), gran);
        replica.overlay.selection_mode = Some(sm);
        replica.render_dirty = true;
        self.mark_dirty();
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use dorat_vt::TerminalConfig;

    fn make_term(cols: u16, rows: u16) -> Terminal {
        Terminal::new(
            TerminalConfig {
                cols,
                rows,
                ..TerminalConfig::default()
            },
            None,
        )
        .unwrap()
    }

    fn no_mods() -> KeyMods {
        KeyMods::default()
    }

    #[test]
    fn enter_positions_cursor_at_terminal_cursor_and_reports_viewport_pos() {
        let mut term = make_term(20, 5);
        term.vt_write(b"hello");
        let sm = SelectionMode::enter(&mut term);
        assert_eq!(sm.cursor(), (5, 0));
        assert_eq!(sm.cursor_viewport(&term), Some((5, 0)));
    }

    #[test]
    fn key_intent_maps_vi_arrow_word_granularity_and_exit_keys() {
        let mut term = make_term(40, 6);
        term.vt_write(b"alpha beta gamma");
        let mut sm = SelectionMode::enter(&mut term);
        assert_eq!(sm.move_cursor(&mut term, (0, 0), false), None);

        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('l'), false),
            SelectionKeyIntent::Move {
                target: (1, 0),
                extend: false
            }
        );
        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('w'), false),
            SelectionKeyIntent::Move {
                target: (6, 0),
                extend: false
            }
        );
        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('e'), false),
            SelectionKeyIntent::Move {
                target: (4, 0),
                extend: false
            }
        );
        let shift = KeyMods {
            shift: true,
            ..KeyMods::default()
        };
        assert_eq!(
            sm.key_intent(&term, shift, KeyCode::Char('v'), false),
            SelectionKeyIntent::Toggle(SelectionModeGranularity::Line)
        );
        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('v'), false),
            SelectionKeyIntent::Toggle(SelectionModeGranularity::Char)
        );
        let alt_shift = KeyMods {
            alt: true,
            shift: true,
            ..KeyMods::default()
        };
        assert_eq!(
            sm.key_intent(&term, alt_shift, KeyCode::ArrowRight, true),
            SelectionKeyIntent::Move {
                target: (4, 0),
                extend: true
            }
        );
        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('q'), false),
            SelectionKeyIntent::Exit {
                clear_selection: true
            }
        );
        assert_eq!(
            sm.key_intent(&term, no_mods(), KeyCode::Char('y'), false),
            SelectionKeyIntent::CopyAndExit
        );
        let ctrl = KeyMods {
            ctrl: true,
            ..KeyMods::default()
        };
        assert_eq!(
            sm.key_intent(&term, ctrl, KeyCode::Char('l'), false),
            SelectionKeyIntent::Ignore
        );
    }

    #[test]
    fn toggle_granularity_and_move_select_chars_and_lines() {
        let mut term = make_term(20, 4);
        term.vt_write(b"abcde\r\nfghij\r\n");
        let mut sm = SelectionMode::enter(&mut term);
        assert_eq!(sm.move_cursor(&mut term, (1, 0), false), None);
        sm.toggle_granularity(&mut term, SelectionModeGranularity::Char);
        assert_eq!(sm.move_cursor(&mut term, (3, 0), false), None);
        assert_eq!(
            term.extract_active_selection_text().unwrap().as_deref(),
            Some("bcd")
        );

        sm.toggle_granularity(&mut term, SelectionModeGranularity::Line);
        assert_eq!(
            term.extract_active_selection_text().unwrap().as_deref(),
            Some("abcde")
        );

        sm.toggle_granularity(&mut term, SelectionModeGranularity::Line);
        assert_eq!(term.extract_active_selection_text().unwrap(), None);
        sm.release(&mut term, true);
    }

    #[test]
    fn offscreen_move_returns_new_top_and_updates_viewport_pin_for_reconcile() {
        let mut term = make_term(20, 3);
        for i in 0..10 {
            term.vt_write(format!("line {i}\r\n").as_bytes());
        }
        let mut sm = SelectionMode::enter(&mut term);
        let initial_top = term.scrollbar().offset as u32;
        assert!(initial_top > 0);

        let new_top = sm.move_cursor(&mut term, (0, 2), false);
        assert_eq!(new_top, Some(2));
        let _ = term.scroll_viewport_row(2);

        // Streamed output must keep viewport pinned to row 2 via updated viewport_pin.
        let prev_alt = term.is_alt_screen();
        term.vt_write(b"more output\r\n");
        let sm = sm
            .reconcile_after_mutation(&mut term, prev_alt)
            .expect("selection mode survives main-screen output");
        assert_eq!(term.scrollbar().offset as u32, 2);
        assert_eq!(sm.cursor(), (0, 2));
        sm.release(&mut term, true);
    }

    #[test]
    fn alt_screen_flip_tears_down_selection_mode() {
        let mut term = make_term(20, 4);
        term.vt_write(b"main");
        let sm = SelectionMode::enter(&mut term);
        let prev_alt = term.is_alt_screen();
        term.vt_write(b"\x1b[?1049h");
        assert!(sm.reconcile_after_mutation(&mut term, prev_alt).is_none());
    }
}
