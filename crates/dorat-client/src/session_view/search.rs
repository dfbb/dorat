use std::time::Instant;

use dorat_vt::{AnchorId, Terminal};

use crate::text_field::TextFieldState;

use super::WindowSessionView;
use super::replica::pin_or_update;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchMatch {
    pub start: (u16, u32),
    pub end: (u16, u32),
}

#[derive(Default)]
pub(super) struct ReplicaSearchCache {
    pub(super) compiled_key: Option<(String, bool, bool)>,
    pub(super) matches: Vec<SearchMatch>,
    pub(super) current_idx: Option<usize>,
    pub(super) error: Option<String>,
    pub(super) dirty_after: Option<Instant>,
    pub(super) active_match_pin: Option<AnchorId>,
}

pub(crate) struct TerminalSearch {
    pub visible: bool,
    pub focused: bool,
    pub field: TextFieldState,
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub last_query: String,
}

impl Default for TerminalSearch {
    fn default() -> Self {
        Self {
            visible: false,
            focused: false,
            field: TextFieldState::new(String::new()),
            case_sensitive: false,
            regex_mode: false,
            last_query: String::new(),
        }
    }
}

impl TerminalSearch {
    pub(super) fn current_key(&self) -> (String, bool, bool) {
        (
            self.field.text.clone(),
            self.case_sensitive,
            self.regex_mode,
        )
    }

    pub(super) fn is_stale(&self, cache: &ReplicaSearchCache) -> bool {
        let key = self.current_key();
        cache.compiled_key.as_ref() != Some(&key) || cache.dirty_after.is_some()
    }

    pub(super) fn status(&self, cache: &ReplicaSearchCache) -> (Option<usize>, usize, bool) {
        (cache.current_idx, cache.matches.len(), cache.error.is_some())
    }

    pub(super) fn unfocus(&mut self) -> bool {
        if self.focused {
            self.focused = false;
            self.field.clear_preedit();
            true
        } else {
            false
        }
    }

    pub(super) fn open(&mut self, query_override: Option<String>, focus: bool) {
        let was_hidden = !self.visible;
        self.visible = true;
        self.focused = focus;
        if let Some(q) = query_override {
            self.field.set_text(q);
            self.last_query = self.field.text.clone();
            self.field.select_all();
        } else if was_hidden {
            let remembered = self.last_query.clone();
            self.field.set_text(remembered);
            self.field.select_all();
        }
    }

    pub(super) fn close_bar(&mut self) {
        self.last_query = self.field.text.clone();
        self.visible = false;
        self.focused = false;
        self.field.clear_preedit();
        self.field.set_error(None);
    }

    pub(super) fn clear_match_pin(term: &mut Terminal, cache: &mut ReplicaSearchCache) {
        if let Some(id) = cache.active_match_pin.take() {
            term.untrack_anchor(id);
        }
    }

    pub(super) fn clear(term: &mut Terminal, cache: &mut ReplicaSearchCache) {
        Self::clear_match_pin(term, cache);
        cache.compiled_key = None;
        cache.matches.clear();
        cache.current_idx = None;
        cache.error = None;
        cache.dirty_after = None;
    }

    /// Runs the current query against `target`, always updating `last_query` and clearing any
    /// prior field error first. Returns a viewport row to scroll to only when `!preserve_match`
    /// and the current match is off-screen.
    pub(super) fn run(
        &mut self,
        target: Option<(&mut Terminal, &mut ReplicaSearchCache)>,
        preserve_match: bool,
    ) -> Option<u32> {
        let query = self.field.text.clone();
        let key = (query.clone(), self.case_sensitive, self.regex_mode);
        self.last_query = query.clone();
        self.field.set_error(None);

        let (term, cache) = target?;
        cache.dirty_after = None;
        cache.error = None;
        cache.matches.clear();

        if query.is_empty() {
            Self::clear_match_pin(term, cache);
            cache.current_idx = None;
            cache.compiled_key = Some(key);
            return None;
        }

        let pattern = if self.regex_mode {
            query
        } else {
            regex_lite::escape(&query)
        };
        let re = match regex_lite::RegexBuilder::new(&pattern)
            .case_insensitive(!self.case_sensitive)
            .build()
        {
            Ok(re) => re,
            Err(e) => {
                let msg = e.to_string();
                cache.error = Some(msg.clone());
                cache.current_idx = None;
                cache.compiled_key = Some(key);
                Self::clear_match_pin(term, cache);
                self.field.set_error(Some(msg));
                return None;
            }
        };

        let prev_pos = if preserve_match {
            cache
                .active_match_pin
                .and_then(|id| term.resolve_screen_anchor(id))
        } else {
            None
        };
        let (matches, current_idx) = {
            let top_row = term.scrollbar().offset as u32;
            let mut matches = Vec::new();
            for line in term.logical_lines() {
                let ranges: Vec<(usize, usize)> = re
                    .find_iter(&line.text)
                    .filter(|m| m.end() > m.start())
                    .map(|m| (m.start(), m.end()))
                    .collect();
                if ranges.is_empty() {
                    continue;
                }
                for (start, end) in term
                    .map_logical_line_ranges(line.start_row, line.end_row, &ranges)
                    .into_iter()
                    .flatten()
                {
                    matches.push(SearchMatch { start, end });
                }
            }
            let current_idx = if matches.is_empty() {
                None
            } else if let Some(prev) = prev_pos {
                matches
                    .iter()
                    .position(|m| m.start == prev)
                    .or_else(|| matches.iter().position(|m| m.start.1 >= prev.1))
                    .or(Some(0))
            } else {
                matches
                    .iter()
                    .position(|m| m.start.1 >= top_row)
                    .or(Some(0))
            };
            (matches, current_idx)
        };
        if let Some(m) = current_idx.and_then(|i| matches.get(i)) {
            let mut pin = cache.active_match_pin;
            pin_or_update(term, &mut pin, m.start);
            cache.active_match_pin = pin;
        } else {
            Self::clear_match_pin(term, cache);
        }
        cache.matches = matches;
        cache.current_idx = current_idx;
        cache.compiled_key = Some(key);
        if preserve_match {
            None
        } else {
            scroll_target(term, cache)
        }
    }

    pub(super) fn step(
        &self,
        term: &mut Terminal,
        cache: &mut ReplicaSearchCache,
        forward: bool,
    ) -> Option<u32> {
        let len = cache.matches.len();
        if len == 0 {
            return None;
        }
        let next = match cache.current_idx {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        cache.current_idx = Some(next);
        if let Some(start) = cache.matches.get(next).map(|m| m.start) {
            let mut pin = cache.active_match_pin;
            pin_or_update(term, &mut pin, start);
            cache.active_match_pin = pin;
        }
        scroll_target(term, cache)
    }

    pub(super) fn visible_highlights(
        &self,
        term: &Terminal,
        cache: &ReplicaSearchCache,
    ) -> Vec<(u16, u16, u16, bool)> {
        if !self.visible || cache.matches.is_empty() {
            return Vec::new();
        }
        let cols = term.size().0.max(1);
        let sb = term.scrollbar();
        let top = sb.offset as u32;
        let end_excl = top.saturating_add(sb.len as u32);
        let mut out = Vec::new();
        for (idx, m) in cache.matches.iter().enumerate() {
            if m.end.1 < top || m.start.1 >= end_excl {
                continue;
            }
            let is_cur = cache.current_idx == Some(idx);
            let r0 = m.start.1.max(top);
            let r1 = m.end.1.min(end_excl.saturating_sub(1));
            for r in r0..=r1 {
                let sc = if r == m.start.1 { m.start.0 } else { 0 };
                let ec = if r == m.end.1 { m.end.0 } else { cols - 1 };
                out.push((sc, ec, (r - top) as u16, is_cur));
            }
        }
        out
    }
}

fn scroll_target(term: &Terminal, cache: &ReplicaSearchCache) -> Option<u32> {
    let idx = cache.current_idx?;
    let m = cache.matches.get(idx)?;
    let sb = term.scrollbar();
    let top = sb.offset as u32;
    let len = (sb.len as u32).max(1);
    if m.start.1 < top {
        Some(m.start.1)
    } else if m.end.1 >= top.saturating_add(len) {
        Some(m.end.1.saturating_sub(len - 1))
    } else {
        None
    }
}


impl WindowSessionView {
    pub fn is_search_bar_visible(&self) -> bool {
        self.search.visible
    }

    pub fn is_search_bar_focused(&self) -> bool {
        self.search.visible && self.search.focused
    }

    pub fn search_match_status(&self) -> (Option<usize>, usize, bool) {
        let Some(search) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .map(|r| &r.overlay.search)
        else {
            return (None, 0, false);
        };
        self.search.status(search)
    }

    pub(crate) fn reconcile_search_if_stale(&mut self, preserve_match: bool) {
        if !self.search.visible {
            return;
        }
        let stale = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .is_some_and(|r| self.search.is_stale(&r.overlay.search));
        if stale {
            self.run_search_now(preserve_match);
        }
    }

    pub(crate) fn unfocus_search_bar(&mut self) {
        if self.search.unfocus() {
            self.mark_dirty();
        }
    }

    pub(crate) fn open_search_bar(&mut self, query_override: Option<String>, focus: bool) {
        if focus {
            let _ = self.overlays.dismiss_transient_overlays();
            self.exit_selection_mode(false);
        }
        self.search.open(query_override, focus);
        self.run_search_now(false);
        self.mark_dirty();
    }

    pub(crate) fn close_search_bar(&mut self) {
        if !self.search.visible {
            return;
        }
        for replica in self.replicas.values_mut() {
            replica.clear_search_cache();
        }
        self.search.close_bar();
        self.mark_dirty();
    }

    pub(crate) fn run_search_now(&mut self, preserve_match: bool) {
        if let Some(replica) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get_mut(id))
        {
            let row = self.search.run(
                Some((replica.vt.terminal_mut(), &mut replica.overlay.search)),
                preserve_match,
            );
            if let Some(r) = row {
                replica.scroll_viewport_to_row(r);
            }
        } else {
            let _ = self.search.run(None, preserve_match);
        }
        self.mark_dirty();
    }

    pub(crate) fn step_search_match(&mut self, forward: bool) {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        if replica.overlay.search.matches.is_empty() {
            return;
        }
        if let Some(row) = self.search.step(
            replica.vt.terminal_mut(),
            &mut replica.overlay.search,
            forward,
        ) {
            replica.scroll_viewport_to_row(row);
        }
        self.mark_dirty();
    }

    pub(super) fn visible_search_highlights(&self) -> Vec<(u16, u16, u16, bool)> {
        if !self.search.visible {
            return Vec::new();
        }
        let Some(replica) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
        else {
            return Vec::new();
        };
        self.search
            .visible_highlights(replica.vt.terminal(), &replica.overlay.search)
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

    #[test]
    fn run_without_target_resets_last_query_and_clears_field_error() {
        let mut search = TerminalSearch::default();
        search.field.set_text("needle".to_string());
        search.field.set_error(Some("old err".to_string()));
        assert_eq!(search.run(None, false), None);
        assert_eq!(search.last_query, "needle");
        assert_eq!(search.field.error.as_deref(), None);
    }

    #[test]
    fn literal_case_and_regex_search_collect_matches_and_step_wraps() {
        let mut term = make_term(30, 5);
        term.vt_write(b"Alpha alpha ALPHA\r\n");
        let mut cache = ReplicaSearchCache::default();
        let mut search = TerminalSearch::default();
        search.open(Some("alpha".to_string()), true);

        assert_eq!(search.run(Some((&mut term, &mut cache)), false), None);
        assert_eq!(search.status(&cache), (Some(0), 3, false));
        assert!(!search.is_stale(&cache));

        search.case_sensitive = true;
        assert!(search.is_stale(&cache));
        assert_eq!(search.run(Some((&mut term, &mut cache)), false), None);
        assert_eq!(search.status(&cache), (Some(0), 1, false));

        search.case_sensitive = false;
        search.regex_mode = true;
        search.field.set_text("al[a-z]+".to_string());
        assert_eq!(search.run(Some((&mut term, &mut cache)), false), None);
        assert_eq!(search.status(&cache), (Some(0), 3, false));

        assert_eq!(search.step(&mut term, &mut cache, true), None);
        assert_eq!(search.status(&cache), (Some(1), 3, false));
        assert_eq!(search.step(&mut term, &mut cache, true), None);
        assert_eq!(search.status(&cache), (Some(2), 3, false));
        assert_eq!(search.step(&mut term, &mut cache, true), None);
        assert_eq!(search.status(&cache), (Some(0), 3, false));
        assert_eq!(search.step(&mut term, &mut cache, false), None);
        assert_eq!(search.status(&cache), (Some(2), 3, false));
    }

    #[test]
    fn regex_compile_error_sets_cache_and_field_error_without_dropping_query() {
        let mut term = make_term(30, 5);
        term.vt_write(b"abc\r\n");
        let mut cache = ReplicaSearchCache::default();
        let mut search = TerminalSearch::default();
        search.open(Some("[unclosed".to_string()), true);
        search.regex_mode = true;

        assert_eq!(search.run(Some((&mut term, &mut cache)), false), None);
        assert_eq!(search.field.text, "[unclosed");
        assert!(cache.error.is_some());
        assert!(search.field.error.is_some());
        assert!(cache.active_match_pin.is_none());
        assert_eq!(search.status(&cache), (None, 0, true));
    }

    #[test]
    fn offscreen_match_returns_scroll_target_unless_preserve_match_is_true() {
        let mut term = make_term(20, 3);
        term.vt_write(b"needle zero\r\n");
        for i in 1..10 {
            term.vt_write(format!("row {i}\r\n").as_bytes());
        }
        let mut cache = ReplicaSearchCache::default();
        let mut search = TerminalSearch::default();
        search.open(Some("needle".to_string()), true);

        let scroll_row = search.run(Some((&mut term, &mut cache)), false);
        assert_eq!(scroll_row, Some(0));

        // preserve_match == true never requests a scroll.
        cache.compiled_key = None;
        assert_eq!(search.run(Some((&mut term, &mut cache)), true), None);
        let highlights = search.visible_highlights(&term, &cache);
        assert!(highlights.is_empty());
        let _ = term.scroll_viewport_row(0);
        let highlights = search.visible_highlights(&term, &cache);
        assert_eq!(highlights, vec![(0, 5, 0, true)]);
    }
}
