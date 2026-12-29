//! Pure synchronous client window session state machine (`WindowSessionView`).
//!
//! Owns independent per-window view selection (Decision 2A), visible-tab + bounded LRU
//! `dorat_vt::Terminal` replicas (`<= 3` total live replicas: 1 visible + 2 background LRU),
//! protocol version & VT build skew detection, record-aligned snapshot restoration with
//! immediate local theme `.default` override (Decision 4A), Decision 3 desktop auto-resize,
//! and inverse-scaled mouse/key/paste encoding.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::config::{
    Config, CursorBlinkMode, CursorStyleConfig, NotificationPolicy, SshHostConfig, UrlClickMode,
    effective_scrollback_max_bytes, order_available_fonts,
};
use dorat_core::grid::{
    MIN_COLS, MIN_ROWS, ViewportTransform, compute_desktop_target_grid, compute_viewport_transform,
    inverse_map_point,
};
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::icons::{normalize_workspace_icon_id, workspace_icon_index};
use dorat_core::keybindings::KeyMods;
use dorat_core::power::PowerTier;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ProtocolError, RemoteHostConfig,
    RemoteTunnelState, ResizeReason, ServerControl, SnapshotPhase, TabGridSize, TunnelLogEntry,
    ValidatedHostConfigPatch, WireFrame,
};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, derive_chrome_palette, list_available_themes, resolve_theme_spec,
};
use dorat_core::workspace::{
    TabAgentStatus, TabExitState, TabId, TabMeta, TaskState, Workspace, WorkspaceId,
};
use dorat_vt::{
    AnchorId, CursorStyle, KeyAction, KeyEncoder, KeyInput, Mods, MouseAction, MouseButton,
    MouseEncoder, MouseInput, RenderFrame, RenderState, SelectionGranularity, SnapshotRestore,
    Terminal, TerminalConfig, ThemeColors, VtError, encode_paste,
};
use thiserror::Error;

use crate::chrome::{
    ChromeLayout, ChromeViewState, EXIT_BANNER_HEIGHT, HitTarget, PlatformChrome, PopoverKind,
    SearchBarChrome, TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT,
    TopBarMetrics, UiMetrics, ViewportGeometry, max_visible_ssh_hosts,
};
use crate::content_processor::{
    ContentAction, ContentMatch, LocalFileContext, LogicalLineCache, is_safe_external_url,
    match_at_with_context,
};
use crate::local_echo::{EchoMode, LocalEchoState, classify_printable_grapheme};
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuKind, ContextMenuState, FontBrowserTarget,
    InlineTabRename, RemoteLoginReturn, RemoteStopReason, SettingsCategory, SettingsFields,
    ThemeFilter, build_theme_swatches, confirm_quit_remaining_secs,
};
use crate::render_scene::{
    SceneFrame, SceneRenderOpts, SnappedGrid, UiFontMetrics, build_scene_with_opts,
    cursor_alpha_at, effective_cursor_step_ms, tab_status_anim_frame_at_elapsed_scaled,
    tab_status_anim_step_ms_scaled,
};
use crate::runtime::ClientAction;
use crate::view_input::{
    PointerButtonEvent, PointerCapture, PointerDirective, PointerScrollEvent, PointerWindowOp,
};
use crate::text_field::TextFieldState;
use crate::transport::RemoteConnectStage;

/// Maximum number of background (non-visible) tab VT replicas kept warm in LRU.
pub const MAX_BACKGROUND_LRU_REPLICAS: usize = 2;
/// Maximum total live VT replicas per window (`1` visible + `2` background LRU).
pub const MAX_LIVE_REPLICAS: usize = 1 + MAX_BACKGROUND_LRU_REPLICAS;
/// Maximum safety hold duration for DEC Mode 2026 Synchronized Output (BSU/ESU).
pub const SYNC_OUTPUT_MAX_HOLD: Duration = Duration::from_millis(150);
/// Long-press threshold on top-bar `+` button to reveal SSH Quick Connect popover.
pub const NEW_TAB_LONG_PRESS_DELAY: Duration = Duration::from_millis(350);
/// Minimum sub-row pixel offset delta required before bumping `dirty_gen` during smooth scroll.
pub const SMOOTH_SCROLL_DIRTY_THRESHOLD_PX: f32 = 0.25;
const SMOOTH_SCROLL_EASE_HALF_LIFE_MS: f32 = 55.0;
const DEFAULT_CONTINUATION_MAX_BYTES: usize = 65536;

/// Active press-and-hold state on top-bar `+` (`HitTarget::NewTabButton`).
#[derive(Debug, Clone, PartialEq)]
pub struct NewTabPressState {
    pub deadline: Instant,
    pub triggered_long_press: bool,
}

#[derive(Debug, Clone)]
enum PendingLinkClick {
    OpenUrl(String),
    OpenLocalFile(PathBuf),
}

#[derive(Debug, Clone)]
struct PendingAttachmentBatch {
    tab_id: TabId,
    slots: Vec<Option<String>>,
    remaining: usize,
    first_error: Option<String>,
}

fn map_cursor_style_config(style: CursorStyleConfig) -> CursorStyle {
    match style {
        CursorStyleConfig::Block => CursorStyle::Block,
        CursorStyleConfig::Bar => CursorStyle::Bar,
        CursorStyleConfig::Underline => CursorStyle::Underline,
        CursorStyleConfig::Hollow => CursorStyle::BlockHollow,
    }
}

fn map_macos_option_as_alt(mode: dorat_core::config::MacosOptionAsAlt, is_macos: bool) -> dorat_vt::OptionAsAlt {
    if !is_macos {
        return dorat_vt::OptionAsAlt::False;
    }
    match mode {
        dorat_core::config::MacosOptionAsAlt::False => dorat_vt::OptionAsAlt::False,
        dorat_core::config::MacosOptionAsAlt::True => dorat_vt::OptionAsAlt::True,
        dorat_core::config::MacosOptionAsAlt::Left => dorat_vt::OptionAsAlt::Left,
        dorat_core::config::MacosOptionAsAlt::Right => dorat_vt::OptionAsAlt::Right,
    }
}

fn sync_replica_cursor_and_overscan(replica: &mut TabReplica, cfg: &Config) {
    let term = replica.vt.terminal_mut();
    let _ = term.set_default_cursor_style(map_cursor_style_config(cfg.cursor_style));
    let _ = term.set_default_cursor_blink(cfg.cursor_blink != CursorBlinkMode::Off);
    let overscan = if cfg.smooth_scroll { 1 } else { 0 };
    let _ = replica.render_state.set_overscan(overscan, overscan);
    if !cfg.smooth_scroll {
        replica.clear_smooth_scroll();
    }
    replica
        .key_encoder
        .set_macos_option_as_alt(map_macos_option_as_alt(
            cfg.macos_option_as_alt,
            cfg!(target_os = "macos"),
        ));
    replica.render_dirty = true;
}

#[derive(Debug, Error)]
pub enum ClientViewError {
    #[error("server protocol version {actual} does not match client version {expected}")]
    ProtocolVersionMismatch { expected: u32, actual: u32 },
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("vt error: {0}")]
    Vt(#[from] VtError),
}

/// Side effects emitted synchronously by `WindowSessionView` state transitions.
#[must_use]
#[derive(Debug, Default)]
pub struct ViewEffects {
    pub outbound: Vec<WireFrame>,
    pub actions: Vec<ClientAction>,
    pub runtime_ops: Vec<crate::view_input::RuntimeOp>,
}

impl ViewEffects {
    pub fn merge(&mut self, other: ViewEffects) {
        self.outbound.extend(other.outbound);
        self.actions.extend(other.actions);
        self.runtime_ops.extend(other.runtime_ops);
    }

    fn push_control(&mut self, msg: &ClientControl) {
        if let Ok(frame) = WireFrame::client_control(msg) {
            self.outbound.push(frame);
        }
    }
}

/// Private mutual-exclusion coordinator owning all transient window overlays.
#[derive(Debug, Default)]
pub(crate) struct OverlayCoordinator {
    active_modal: ActiveModal,
    active_popover: PopoverKind,
    context_menu: Option<ContextMenuState>,
    inline_tab_rename: Option<InlineTabRename>,
}

impl OverlayCoordinator {
    pub(crate) fn modal(&self) -> &ActiveModal {
        &self.active_modal
    }

    pub(crate) fn modal_mut(&mut self) -> &mut ActiveModal {
        &mut self.active_modal
    }

    pub(crate) fn replace_modal(&mut self, next: ActiveModal) -> ActiveModal {
        if next.is_open() {
            self.active_popover = PopoverKind::None;
            self.context_menu = None;
            self.inline_tab_rename = None;
        }
        std::mem::replace(&mut self.active_modal, next)
    }

    pub(crate) fn popover(&self) -> PopoverKind {
        self.active_popover
    }

    pub(crate) fn set_popover(&mut self, kind: PopoverKind) {
        self.active_popover = kind;
        if kind != PopoverKind::None {
            self.context_menu = None;
            self.inline_tab_rename = None;
        }
    }

    pub(crate) fn context_menu(&self) -> Option<&ContextMenuState> {
        self.context_menu.as_ref()
    }

    pub(crate) fn context_menu_mut(&mut self) -> Option<&mut ContextMenuState> {
        self.context_menu.as_mut()
    }

    pub(crate) fn open_context_menu(&mut self, menu: ContextMenuState) {
        self.active_popover = PopoverKind::None;
        self.inline_tab_rename = None;
        self.context_menu = Some(menu);
    }

    pub(crate) fn take_context_menu(&mut self) -> Option<ContextMenuState> {
        self.context_menu.take()
    }

    pub(crate) fn inline_tab_rename(&self) -> Option<&InlineTabRename> {
        self.inline_tab_rename.as_ref()
    }

    pub(crate) fn inline_tab_rename_mut(&mut self) -> Option<&mut InlineTabRename> {
        self.inline_tab_rename.as_mut()
    }

    pub(crate) fn open_inline_rename(&mut self, rename: InlineTabRename) {
        self.active_popover = PopoverKind::None;
        self.context_menu = None;
        self.inline_tab_rename = Some(rename);
    }

    pub(crate) fn take_inline_rename(&mut self) -> Option<InlineTabRename> {
        self.inline_tab_rename.take()
    }
}

enum ReplicaVt {
    Restoring(SnapshotRestore),
    Live(Terminal),
    Transitioning,
}

impl ReplicaVt {
    fn terminal(&self) -> &Terminal {
        match self {
            Self::Restoring(r) => r.terminal(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }

    fn terminal_mut(&mut self) -> &mut Terminal {
        match self {
            Self::Restoring(r) => r.terminal_mut(),
            Self::Live(t) => t,
            Self::Transitioning => unreachable!("ReplicaVt transitioned cleanly"),
        }
    }
}

/// Maximum interval between consecutive left-button presses to count as a double- or
/// triple-click (matches Ghostty's default `click-repeat-interval = 500ms` and WispTerm's
/// `MULTI_CLICK_INTERVAL_MS = 500`).
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Pure monotonic time + distance multi-click tracker (cycles `1 -> 2 -> 3 -> 1`).
/// Modeled on Ghostty's `SelectionGesture` and WispTerm's `ClickTracker` so macOS,
/// Windows, and unit tests share identical double-/triple-click detection.
#[derive(Debug, Default)]
struct LeftClickTracker {
    count: u8,
    last_time: Option<Instant>,
    last_x: f32,
    last_y: f32,
    last_tab_id: TabId,
    last_viewport_gen: u64,
    last_is_alt_screen: bool,
    last_shift: bool,
}

impl LeftClickTracker {
    #[allow(clippy::too_many_arguments)]
    fn register(
        &mut self,
        x: f32,
        y: f32,
        now: Instant,
        max_distance: f32,
        tab_id: &str,
        viewport_gen: u64,
        is_alt_screen: bool,
        shift: bool,
    ) -> u8 {
        let within_interval = self.count > 0
            && self
                .last_time
                .and_then(|prev| now.checked_duration_since(prev))
                .is_some_and(|d| d <= MULTI_CLICK_INTERVAL);
        let within_distance =
            self.count > 0 && (x - self.last_x).hypot(y - self.last_y) <= max_distance;
        let same_context = self.last_tab_id == tab_id
            && self.last_viewport_gen == viewport_gen
            && self.last_is_alt_screen == is_alt_screen
            && self.last_shift == shift;

        let next = if within_interval && within_distance && same_context {
            (self.count % 3) + 1
        } else {
            1
        };

        self.count = next;
        self.last_time = Some(now);
        self.last_x = x;
        self.last_y = y;
        if self.last_tab_id != tab_id {
            self.last_tab_id = tab_id.to_string();
        }
        self.last_viewport_gen = viewport_gen;
        self.last_is_alt_screen = is_alt_screen;
        self.last_shift = shift;
        next
    }

    fn reset(&mut self) {
        self.count = 0;
        self.last_time = None;
    }
}

fn content_match_viewport_span(m: &ContentMatch) -> Option<((u16, u16), (u16, u16))> {
    let first = m.segments.first()?;
    let last = m.segments.last()?;
    if first.col_end <= first.col_start || last.col_end <= last.col_start {
        return None;
    }
    Some(((first.col_start, first.row), (last.col_end - 1, last.row)))
}

struct TabReplica {
    vt: ReplicaVt,
    render_state: RenderState,
    key_encoder: KeyEncoder,
    mouse_encoder: MouseEncoder,
    last_seq: u64,
    active_sync_id: Option<u64>,
    cols: u16,
    rows: u16,
    cell_w_px: u32,
    cell_h_px: u32,
    selecting_drag: bool,
    selection_granularity: SelectionGranularity,
    selection_gesture_changed: bool,
    selection_shift_extended: bool,
    viewport_scroll_offset: usize,
    scroll_offset_px: f32,
    scroll_offset_rendered_px: f32,
    smooth_scroll_target_rem_px: f32,
    smooth_scroll_last_tick: Option<Instant>,
    smooth_scroll_cell_h_px: f32,
    viewport_gen: u64,
    last_frame: Option<RenderFrame>,
    render_dirty: bool,
    local_echo: LocalEchoState,
    overlay: ReplicaOverlay,
}

impl TabReplica {
    fn from_snapshot_restore(
        restore: SnapshotRestore,
        sync_id: u64,
        snapshot_seq: u64,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<Self, VtError> {
        let (cols, rows) = restore.terminal().size();
        let render_state = RenderState::new()?;
        let mut key_encoder = KeyEncoder::new()?;
        let mut mouse_encoder = MouseEncoder::new()?;
        key_encoder.sync_from_terminal(restore.terminal());
        mouse_encoder.sync_from_terminal(restore.terminal());
        Ok(Self {
            vt: ReplicaVt::Restoring(restore),
            render_state,
            key_encoder,
            mouse_encoder,
            last_seq: snapshot_seq,
            active_sync_id: Some(sync_id),
            cols,
            rows,
            cell_w_px: cell_w_px.max(1),
            cell_h_px: cell_h_px.max(1),
            selecting_drag: false,
            selection_granularity: SelectionGranularity::Cell,
            selection_gesture_changed: false,
            selection_shift_extended: false,
            viewport_scroll_offset: 0,
            scroll_offset_px: 0.0,
            scroll_offset_rendered_px: 0.0,
            smooth_scroll_target_rem_px: 0.0,
            smooth_scroll_last_tick: None,
            smooth_scroll_cell_h_px: cell_h_px.max(1) as f32,
            viewport_gen: 1,
            last_frame: None,
            render_dirty: true,
            local_echo: LocalEchoState::new(),
            overlay: ReplicaOverlay::default(),
        })
    }

    fn from_live_terminal(
        term: Terminal,
        sync_id: Option<u64>,
        seq: u64,
        cell_w_px: u32,
        cell_h_px: u32,
    ) -> Result<Self, VtError> {
        let (cols, rows) = term.size();
        let render_state = RenderState::new()?;
        let mut key_encoder = KeyEncoder::new()?;
        let mut mouse_encoder = MouseEncoder::new()?;
        key_encoder.sync_from_terminal(&term);
        mouse_encoder.sync_from_terminal(&term);
        Ok(Self {
            vt: ReplicaVt::Live(term),
            render_state,
            key_encoder,
            mouse_encoder,
            last_seq: seq,
            active_sync_id: sync_id,
            cols,
            rows,
            cell_w_px: cell_w_px.max(1),
            cell_h_px: cell_h_px.max(1),
            selecting_drag: false,
            selection_granularity: SelectionGranularity::Cell,
            selection_gesture_changed: false,
            selection_shift_extended: false,
            viewport_scroll_offset: 0,
            scroll_offset_px: 0.0,
            scroll_offset_rendered_px: 0.0,
            smooth_scroll_target_rem_px: 0.0,
            smooth_scroll_last_tick: None,
            smooth_scroll_cell_h_px: cell_h_px.max(1) as f32,
            viewport_gen: 1,
            last_frame: None,
            render_dirty: true,
            local_echo: LocalEchoState::new(),
            overlay: ReplicaOverlay::default(),
        })
    }

    fn clear_search_match_pin(&mut self) {
        if let Some(id) = self.overlay.search.active_match_pin.take() {
            self.vt.terminal_mut().untrack_anchor(id);
        }
    }

    fn clear_search_cache(&mut self) {
        self.clear_search_match_pin();
        self.overlay.search.compiled_key = None;
        self.overlay.search.matches.clear();
        self.overlay.search.current_idx = None;
        self.overlay.search.error = None;
        self.overlay.search.dirty_after = None;
    }

    fn clear_selection_mode(&mut self, clear_selection: bool) {
        let Some(sm) = self.overlay.selection_mode.take() else {
            return;
        };
        let term = self.vt.terminal_mut();
        for id in [sm.cursor_pin, sm.anchor_pin, sm.viewport_pin]
            .into_iter()
            .flatten()
        {
            term.untrack_anchor(id);
        }
        if clear_selection {
            let _ = term.clear_selection();
        }
        self.render_dirty = true;
    }

    fn pin_or_update(&mut self, slot: &mut Option<AnchorId>, pos: (u16, u32)) {
        if let Some(id) = *slot {
            if !self.vt.terminal_mut().update_screen_anchor(id, pos) {
                self.vt.terminal_mut().untrack_anchor(id);
                *slot = self.vt.terminal_mut().track_screen_anchor(pos);
            }
        } else {
            *slot = self.vt.terminal_mut().track_screen_anchor(pos);
        }
    }

    fn reconcile_selection_after_mutation(&mut self, prev_alt: bool) {
        let is_alt_now = self.vt.terminal().is_alt_screen();
        let Some(mut sm) = self.overlay.selection_mode.take() else {
            return;
        };
        if prev_alt != is_alt_now || sm.is_alt_screen != is_alt_now {
            let term = self.vt.terminal_mut();
            for id in [sm.cursor_pin, sm.anchor_pin, sm.viewport_pin]
                .into_iter()
                .flatten()
            {
                term.untrack_anchor(id);
            }
            self.render_dirty = true;
            return;
        }

        if let Some(vp) = sm.viewport_pin {
            if let Some((_, top_y)) = self.vt.terminal().resolve_screen_anchor(vp) {
                let _ = self.vt.terminal_mut().scroll_viewport_row(top_y as usize);
            } else {
                let _ = self.vt.terminal_mut().scroll_viewport_row(0);
                let _ = self.vt.terminal_mut().update_screen_anchor(vp, (0, 0));
            }
        }
        if let Some(cp) = sm.cursor_pin {
            if let Some(pos) = self.vt.terminal().resolve_screen_anchor(cp) {
                sm.cursor = pos;
            } else {
                sm.cursor = (0, 0);
                let _ = self.vt.terminal_mut().update_screen_anchor(cp, (0, 0));
            }
        }
        if let Some(ap) = sm.anchor_pin {
            if let Some(pos) = self.vt.terminal().resolve_screen_anchor(ap) {
                sm.anchor = Some(pos);
            } else {
                sm.anchor = Some((0, 0));
                let _ = self.vt.terminal_mut().update_screen_anchor(ap, (0, 0));
            }
        }
        if let Some(anchor) = sm.anchor {
            match sm.granularity {
                SelectionModeGranularity::Line => {
                    let _ = self
                        .vt
                        .terminal_mut()
                        .set_line_selection_screen(anchor.1, sm.cursor.1);
                }
                SelectionModeGranularity::Char | SelectionModeGranularity::None => {
                    let _ = self
                        .vt
                        .terminal_mut()
                        .set_selection_screen(anchor, sm.cursor);
                }
            }
        }
        self.overlay.selection_mode = Some(sm);
        self.render_dirty = true;
    }

    fn clear_smooth_scroll(&mut self) -> bool {
        let had = self.scroll_offset_px != 0.0
            || self.scroll_offset_rendered_px != 0.0
            || self.smooth_scroll_target_rem_px != 0.0
            || self.smooth_scroll_last_tick.is_some();
        self.scroll_offset_px = 0.0;
        self.scroll_offset_rendered_px = 0.0;
        self.smooth_scroll_target_rem_px = 0.0;
        self.smooth_scroll_last_tick = None;
        had
    }

    /// Synchronizes `viewport_scroll_offset` from `libghostty-vt`'s authoritative `scrollbar()`
    /// and clears/clamps sub-row smooth-scroll offsets whenever a hard scrollback boundary or
    /// alt-screen/mouse-tracking mode is active.
    fn sync_viewport_scroll_from_vt(&mut self) -> bool {
        let term = self.vt.terminal();
        if term.is_alt_screen() || term.is_mouse_tracking_enabled() {
            self.viewport_scroll_offset = 0;
            return self.clear_smooth_scroll();
        }
        let sb = term.scrollbar();
        let max_scroll = sb.total.saturating_sub(sb.len) as usize;
        let real_offset = max_scroll.saturating_sub(sb.offset as usize);
        self.viewport_scroll_offset = real_offset;
        if max_scroll == 0 {
            return self.clear_smooth_scroll();
        }
        let mut changed = false;
        if self.scroll_offset_px > 0.0 && (sb.at_top() || real_offset >= max_scroll) {
            self.scroll_offset_px = 0.0;
            self.scroll_offset_rendered_px = 0.0;
            if self.smooth_scroll_target_rem_px > 0.0 {
                self.smooth_scroll_target_rem_px = 0.0;
                self.smooth_scroll_last_tick = None;
            }
            changed = true;
        }
        if self.scroll_offset_px < 0.0 && (sb.at_bottom() || real_offset == 0) {
            self.scroll_offset_px = 0.0;
            self.scroll_offset_rendered_px = 0.0;
            if self.smooth_scroll_target_rem_px < 0.0 {
                self.smooth_scroll_target_rem_px = 0.0;
                self.smooth_scroll_last_tick = None;
            }
            changed = true;
        }
        changed
    }

    fn promote_to_live_if_restoring(&mut self) {
        if matches!(self.vt, ReplicaVt::Restoring(_)) {
            let prev = std::mem::replace(&mut self.vt, ReplicaVt::Transitioning);
            if let ReplicaVt::Restoring(mut sr) = prev {
                sr.finish_history();
                self.vt = ReplicaVt::Live(sr.into_terminal());
            }
        }
    }

    fn ensure_frame_fresh(&mut self) -> Result<(), VtError> {
        if self.render_dirty || self.last_frame.is_none() {
            let frame = self.render_state.update(self.vt.terminal())?;
            self.last_frame = Some(frame);
            self.render_dirty = false;
        }
        Ok(())
    }

    fn render_frame(&mut self) -> Result<&RenderFrame, VtError> {
        self.ensure_frame_fresh()?;
        Ok(self.last_frame.as_ref().expect("last_frame populated"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionModeGranularity {
    None,
    Char,
    Line,
}

#[derive(Default)]
struct ReplicaOverlay {
    selection_mode: Option<ReplicaSelectionMode>,
    search: ReplicaSearchCache,
}

struct ReplicaSelectionMode {
    cursor: (u16, u32),
    anchor: Option<(u16, u32)>,
    granularity: SelectionModeGranularity,
    is_alt_screen: bool,
    cursor_pin: Option<AnchorId>,
    anchor_pin: Option<AnchorId>,
    viewport_pin: Option<AnchorId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchMatch {
    pub start: (u16, u32),
    pub end: (u16, u32),
}

#[derive(Default)]
struct ReplicaSearchCache {
    compiled_key: Option<(String, bool, bool)>,
    matches: Vec<SearchMatch>,
    current_idx: Option<usize>,
    error: Option<String>,
    dirty_after: Option<Instant>,
    active_match_pin: Option<AnchorId>,
}

pub(crate) struct SearchBarQueryState {
    pub visible: bool,
    pub focused: bool,
    pub field: TextFieldState,
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub last_query: String,
}

impl Default for SearchBarQueryState {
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

/// Transient auto-dismissing status toast shown exclusively for `ReloadConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadToast {
    pub message: String,
    pub is_error: bool,
    pub deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChromeLayoutCacheKey {
    platform: PlatformChrome,
    dirty_gen: u64,
    viewport_w_bits: u32,
    viewport_h_bits: u32,
    ui_cell_w_bits: u32,
    ui_cell_h_bits: u32,
}

#[derive(Debug, Clone)]
struct ActiveTabDrag {
    workspace_id: WorkspaceId,
    tab_id: TabId,
    last_target_idx: Option<usize>,
}

#[derive(Debug, Default)]
struct PointerGestureState {
    buttons_down: u8,
    drag_tab: Option<ActiveTabDrag>,
    terminal_captured: bool,
    new_tab_captured: bool,
    wheel_notch_accum: f32,
    last_mouse_pt: Option<(f32, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncOutputHold {
    None,
    Holding { since: Instant },
    TimedOut,
}

pub struct WindowSessionView {
    pub viewed_workspace_id: Option<WorkspaceId>,
    pub viewed_tab_id: Option<TabId>,
    pub focused: bool,
    pub is_remote: bool,
    pub version_skew_notice: bool,
    vt_build_mismatch: bool,
    pub conpty_fallback: bool,
    pub history_encryption_paused: bool,
    pub remote_listening: Option<String>,
    pub remote_tunnel: RemoteTunnelState,
    pub remote_tunnel_logs: Vec<TunnelLogEntry>,
    pub connected_clients: usize,

    pub client_kind: ClientKind,
    pub connected: bool,
    pub client_id: Option<u64>,
    pub server_version: Option<String>,
    pub server_pid: Option<u32>,
    pub server_os: Option<String>,
    pub max_attachment_bytes: Option<usize>,
    pub closed_tab_count: usize,
    pub remote_host_label: Option<String>,

    pub resize_pull_scrollback: bool,
    pub scrollback_max_bytes: usize,
    pub continuation_max_bytes: usize,

    pub workspaces: Vec<Workspace>,
    pub tabs: HashMap<TabId, TabMeta>,
    pub tab_sizes: BTreeMap<TabId, TabGridSize>,

    pub local_config: Config,
    /// Host-authoritative A-class configuration received from a remote `dorat-server`
    /// (`Welcome.host_config` / `HostConfigChanged`). Always `None` in local mode.
    pub remote_host_config: Option<RemoteHostConfig>,
    pub dark_appearance: bool,
    pub resolved_theme: GhosttyTheme,
    pub chrome_palette: ChromePalette,
    pub available_themes: Vec<String>,
    pub available_fonts: Vec<String>,
    pub available_all_fonts: Vec<String>,
    pub font_preview: Option<String>,
    pub ui_font_preview: Option<String>,
    pub ui_cell_w: f32,
    pub ui_cell_h: f32,
    pub ui_font_metrics: Arc<UiFontMetrics>,
    pub(crate) overlays: OverlayCoordinator,
    pub pending_delete_workspace: Option<WorkspaceId>,
    pub icon_picker_workspace: Option<WorkspaceId>,
    pub pending_stop_server_confirm: bool,
    pub status_message: Option<String>,
    pub reload_toast: Option<ReloadToast>,
    pub(crate) search_bar: SearchBarQueryState,
    pub(crate) suppressed_key_ups: Vec<u32>,
    pub history_dir_display: String,
    pub is_macos: bool,
    pub metrics: TopBarMetrics,
    pub new_tab_press: Option<NewTabPressState>,
    pub ssh_popover_selected_index: usize,
    pub ssh_popover_scroll_offset: usize,

    hovered_target: Option<HitTarget>,
    power_tier: PowerTier,
    cursor_blink_epoch: Instant,
    delivered_notification_slots: HashMap<TabId, Vec<String>>,
    pending_actions: Vec<ClientAction>,
    connection_gen: u64,
    next_attachment_request_id: u64,
    next_attachment_batch_id: u64,
    pending_attachment_batches: HashMap<u64, PendingAttachmentBatch>,
    attachment_request_to_batch: HashMap<u64, (u64, usize)>,
    ui_metrics_measured_for_size: Option<f32>,
    extra_theme_dirs: Vec<PathBuf>,
    config_path: Option<PathBuf>,
    state_dir: PathBuf,
    viewport_geometry: Option<ViewportGeometry>,
    pending_auto_attached_tab_id: Option<TabId>,
    pending_new_tab: Option<(WorkspaceId, HashSet<TabId>)>,
    terminal_ime_active: bool,
    initial_remote_login_completed: bool,
    switching_to_local: bool,
    allow_edit_url_on_fail: bool,
    remote_login_return_on_fail: Option<RemoteLoginReturn>,
    last_remote_stop: Option<(String, RemoteStopReason)>,
    last_remote_connect_failed: Option<(String, String, String, bool, bool, Option<RemoteLoginReturn>)>,
    last_remote_login_draft: Option<(String, bool)>,
    pending_remember_choice: Option<(Option<String>, bool)>,
    last_win_size: (f32, f32),
    last_terminal_viewport_origin: (f32, f32),
    last_snapped_grid: Option<SnappedGrid>,
    pointer: PointerGestureState,
    cached_chrome_layout: Option<(ChromeLayoutCacheKey, ChromeLayout)>,
    last_sent_resize: Option<(TabId, u16, u16, u32, u32)>,
    last_server_instance_id: Option<String>,
    last_server_pid: Option<u32>,
    first_snapshot_applied: bool,
    attached_tab_id: Option<TabId>,
    replicas: HashMap<TabId, TabReplica>,
    background_lru: VecDeque<TabId>,
    sync_hold: SyncOutputHold,
    url_line_cache: LogicalLineCache,
    hovered_url: Option<ContentMatch>,
    hovered_url_clickable: bool,
    cursor_hand_active: bool,
    last_mouse_cell: Option<(u16, u16)>,
    last_mouse_mods: KeyMods,
    url_mouse_down: Option<(f32, f32, PendingLinkClick)>,
    suppressed_url_mouse_down: bool,
    left_click_tracker: LeftClickTracker,
    anim_epoch: Instant,
    dirty_gen: u64,
    config_gen: u64,
}

impl WindowSessionView {
    pub fn new(
        client_kind: ClientKind,
        local_config: Config,
        dark_appearance: bool,
        remote_host_label: Option<String>,
    ) -> Self {
        let resolved_theme = resolve_theme_spec(&local_config.theme, dark_appearance, &[]);
        let chrome_palette = derive_chrome_palette(&resolved_theme);
        let available_themes = list_available_themes(&[]);
        let is_remote = !client_kind.is_local();
        let scrollback_max_bytes = effective_scrollback_max_bytes(&local_config);
        let available_fonts = default_font_list(&local_config.font_family);
        let history_dir_display = dorat_core::ipc_path::history_dir(None)
            .to_string_lossy()
            .into_owned();
        let initial_remote_connecting = client_kind == ClientKind::RemoteDesktop;
        let active_modal = if initial_remote_connecting {
            let lang = local_config.resolved_language();
            let host_display = remote_host_label
                .clone()
                .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            }
        } else {
            ActiveModal::None
        };

        let is_macos = cfg!(target_os = "macos");
        let ui_metrics = UiMetrics::from_font_size(local_config.ui_font_size);
        let topbar_metrics = TopBarMetrics::for_ui_font_size(local_config.ui_font_size, is_macos);

        Self {
            viewed_workspace_id: None,
            viewed_tab_id: None,
            focused: true,
            is_remote,
            version_skew_notice: false,
            vt_build_mismatch: false,
            conpty_fallback: false,
            history_encryption_paused: false,
            remote_listening: None,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
            connected_clients: 0,
            client_kind,
            connected: false,
            client_id: None,
            server_version: None,
            server_pid: None,
            server_os: None,
            max_attachment_bytes: None,
            closed_tab_count: 0,
            remote_host_label,
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            scrollback_max_bytes,
            continuation_max_bytes: DEFAULT_CONTINUATION_MAX_BYTES,
            workspaces: Vec::new(),
            tabs: HashMap::new(),
            tab_sizes: BTreeMap::new(),
            local_config,
            remote_host_config: None,
            dark_appearance,
            resolved_theme,
            chrome_palette,
            available_themes,
            available_fonts,
            available_all_fonts: Vec::new(),
            font_preview: None,
            ui_font_preview: None,
            ui_cell_w: ui_metrics.char_w,
            ui_cell_h: ui_metrics.cell_h,
            ui_font_metrics: Arc::new(UiFontMetrics::fallback(ui_metrics.char_w, ui_metrics.cell_h)),
            overlays: OverlayCoordinator {
                active_modal,
                ..OverlayCoordinator::default()
            },
            pending_delete_workspace: None,
            icon_picker_workspace: None,
            pending_stop_server_confirm: false,
            status_message: None,
            reload_toast: None,
            search_bar: SearchBarQueryState::default(),
            suppressed_key_ups: Vec::new(),
            history_dir_display,
            is_macos,
            metrics: topbar_metrics,
            new_tab_press: None,
            ssh_popover_selected_index: 0,
            ssh_popover_scroll_offset: 0,
            hovered_target: None,
            power_tier: PowerTier::Full,
            cursor_blink_epoch: Instant::now(),
            delivered_notification_slots: HashMap::new(),
            pending_actions: Vec::new(),
            connection_gen: 1,
            next_attachment_request_id: 1,
            next_attachment_batch_id: 1,
            pending_attachment_batches: HashMap::new(),
            attachment_request_to_batch: HashMap::new(),
            ui_metrics_measured_for_size: None,
            extra_theme_dirs: Vec::new(),
            config_path: None,
            state_dir: dorat_core::state_dir(),
            viewport_geometry: None,
            pending_auto_attached_tab_id: None,
            pending_new_tab: None,
            terminal_ime_active: false,
            initial_remote_login_completed: !initial_remote_connecting,
            switching_to_local: false,
            allow_edit_url_on_fail: false,
            remote_login_return_on_fail: None,
            last_remote_stop: None,
            last_remote_connect_failed: None,
            last_remote_login_draft: None,
            pending_remember_choice: None,
            last_win_size: (1040.0, 680.0),
            last_terminal_viewport_origin: (
                crate::chrome::TERMINAL_SIDE_PADDING_PT,
                topbar_metrics.height_pt + TERMINAL_TOP_PADDING_PT,
            ),
            last_snapped_grid: None,
            pointer: PointerGestureState::default(),
            cached_chrome_layout: None,
            last_sent_resize: None,
            last_server_instance_id: None,
            last_server_pid: None,
            first_snapshot_applied: false,
            attached_tab_id: None,
            replicas: HashMap::new(),
            background_lru: VecDeque::new(),
            sync_hold: SyncOutputHold::None,
            url_line_cache: LogicalLineCache::new(),
            hovered_url: None,
            hovered_url_clickable: false,
            cursor_hand_active: false,
            last_mouse_cell: None,
            last_mouse_mods: KeyMods::NONE,
            url_mouse_down: None,
            suppressed_url_mouse_down: false,
            left_click_tracker: LeftClickTracker::default(),
            anim_epoch: Instant::now(),
            dirty_gen: 1,
            config_gen: 1,
        }
    }

    /// Registers `config_path.parent()/themes` as an extra theme search directory
    /// and immediately re-resolves the active theme and available themes list.
    pub fn with_config_path(mut self, config_path: &Path) -> Self {
        self.set_config_path(config_path);
        self
    }

    /// Updates extra theme directories from `config_path` (`config_path.parent()/themes`)
    /// and re-applies the local theme.
    pub fn set_config_path(&mut self, config_path: &Path) {
        self.config_path = Some(config_path.to_path_buf());
        self.extra_theme_dirs.clear();
        if let Some(parent) = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            self.extra_theme_dirs.push(parent.join("themes"));
        }
        self.reapply_local_theme();
    }

    pub(crate) fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn extra_theme_dirs(&self) -> &[PathBuf] {
        &self.extra_theme_dirs
    }

    /// Overrides the state directory used for encrypted remembered remote login storage
    /// (`remote_login.enc`). Defaults to `dorat_core::state_dir()`.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = state_dir;
        self
    }

    pub fn set_state_dir(&mut self, state_dir: PathBuf) {
        self.state_dir = state_dir;
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn resolved_language(&self) -> Language {
        self.local_config.resolved_language()
    }

    pub fn initial_remote_login_completed(&self) -> bool {
        self.initial_remote_login_completed
    }

    pub fn is_switching_to_local(&self) -> bool {
        self.switching_to_local
    }

    pub fn hello_frame(&self) -> WireFrame {
        let initial_attach_size =
            if self.viewport_geometry.is_some() && self.client_kind.is_desktop() {
                let (cols, rows, cell_w_px, cell_h_px) =
                    self.compute_grid_for_banner(self.active_tab_has_exit_banner());
                Some(TabGridSize {
                    cols,
                    rows,
                    cell_w_px,
                    cell_h_px,
                })
            } else {
                None
            };
        WireFrame::client_control(&ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: self.client_kind,
            vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(self.dark_appearance),
            supports_compression: self.is_remote,
            initial_attach_size,
        })
        .expect("Hello serializes cleanly")
    }

    pub fn dirty_gen(&self) -> u64 {
        self.dirty_gen
    }

    pub fn config_gen(&self) -> u64 {
        self.config_gen
    }

    /// Monotonic base instant used to compute tab agent status icon animation frames.
    pub fn anim_epoch(&self) -> Instant {
        self.anim_epoch
    }

    fn viewed_workspace_tab_metas(&self) -> impl Iterator<Item = &TabMeta> {
        let ws = self
            .viewed_workspace_id
            .as_deref()
            .and_then(|ws_id| self.workspaces.iter().find(|w| w.id == ws_id));
        ws.into_iter()
            .flat_map(|ws| ws.tab_ids.iter())
            .filter_map(|tid| self.tabs.get(tid))
    }

    #[inline]
    fn status_anim_elapsed_ms_at(&self, now: Instant) -> u64 {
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
    fn cursor_blink_active(&self) -> bool {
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

    fn effective_cursor_alpha_at(&self, now: Instant) -> f32 {
        if !self.focused || !self.cursor_blink_active() {
            return 1.0;
        }
        let elapsed_ms = now
            .saturating_duration_since(self.cursor_blink_epoch)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        cursor_alpha_at(self.local_config.cursor_blink, self.power_tier, elapsed_ms)
    }

    pub fn reset_cursor_blink_epoch_at(&mut self, now: Instant) {
        self.cursor_blink_epoch = now;
    }

    pub fn power_tier(&self) -> PowerTier {
        self.power_tier
    }

    pub fn set_power_tier(&mut self, tier: PowerTier) -> bool {
        if self.power_tier != tier {
            self.power_tier = tier;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    pub fn active_scroll_offset_px(&self) -> f32 {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .map_or(0.0, |r| r.scroll_offset_px)
    }

    pub fn tab_has_exit_banner(&self, tab_id: &str) -> bool {
        self.tabs
            .get(tab_id)
            .is_some_and(|t| matches!(t.exit_state, TabExitState::ExitedAbnormal { .. }))
    }

    pub fn active_tab_has_exit_banner(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .is_some_and(|tid| self.tab_has_exit_banner(tid))
    }

    /// Returns whether the tab that [`Self::select_workspace`] would activate for `ws_id`
    /// currently displays an abnormal-exit banner.
    pub fn workspace_target_tab_has_exit_banner(&self, ws_id: &str) -> bool {
        let target_tab = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|ws| {
                ws.last_active_tab_id
                    .as_deref()
                    .filter(|tid| ws.tab_ids.iter().any(|id| id == tid))
                    .or_else(|| ws.tab_ids.first().map(String::as_str))
            });
        target_tab.is_some_and(|tid| self.tab_has_exit_banner(tid))
    }

    pub fn is_active_mouse_or_alt_screen(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| {
                let t = r.vt.terminal();
                t.is_alt_screen() || t.is_mouse_tracking_enabled()
            })
    }

    fn has_active_smooth_scroll(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| r.smooth_scroll_target_rem_px.abs() >= 0.01)
    }

    /// Drains any pending UI side-effect actions (such as notification slot withdrawals)
    /// queued by synchronous view methods whose signatures return `Vec<WireFrame>` or `bool`.
    pub fn drain_pending_actions(&mut self) -> Vec<ClientAction> {
        std::mem::take(&mut self.pending_actions)
    }

    fn record_delivered_notification_slot(&mut self, tab_id: &str, slot_id: &str) {
        if slot_id.is_empty() {
            return;
        }
        let slots = self
            .delivered_notification_slots
            .entry(tab_id.to_string())
            .or_default();
        if !slots.iter().any(|s| s == slot_id) {
            slots.push(slot_id.to_string());
        }
    }

    fn withdraw_tab_notification_slots(
        &mut self,
        tab_id: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        if let Some(slots) = self.delivered_notification_slots.remove(tab_id)
            && !slots.is_empty()
        {
            actions.push(ClientAction::WithdrawNotifications(slots));
        }
    }

    fn withdraw_tab_notification_slots_prefix(
        &mut self,
        tab_id: &str,
        prefix: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        let mut withdrawn = Vec::new();
        if let Some(slots) = self.delivered_notification_slots.get_mut(tab_id) {
            let mut i = 0;
            while i < slots.len() {
                if slots[i].starts_with(prefix) {
                    withdrawn.push(slots.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            if slots.is_empty() {
                self.delivered_notification_slots.remove(tab_id);
            }
        }
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
    }

    fn withdraw_all_notification_slots_prefix(
        &mut self,
        prefix: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        let mut withdrawn = Vec::new();
        self.delivered_notification_slots.retain(|_, slots| {
            let mut i = 0;
            while i < slots.len() {
                if slots[i].starts_with(prefix) {
                    withdrawn.push(slots.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            !slots.is_empty()
        });
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
    }

    fn withdraw_all_notification_slots(&mut self, actions: &mut Vec<ClientAction>) {
        let mut withdrawn = Vec::new();
        for (_, slots) in self.delivered_notification_slots.drain() {
            withdrawn.extend(slots);
        }
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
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
            .new_tab_press
            .as_ref()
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

    /// Begins press-and-hold on top-bar `+`. Returns `true` when entering the 350ms
    /// long-press wait, or `false` if `PopoverKind::SshHosts` was already open and has now closed.
    pub fn begin_new_tab_press_at(&mut self, now: Instant) -> bool {
        if self.overlays.popover() == PopoverKind::SshHosts {
            self.overlays.set_popover(PopoverKind::None);
            self.new_tab_press = None;
            self.mark_dirty();
            return false;
        }
        let had_overlay = self.overlays.popover() != PopoverKind::None
            || self.overlays.context_menu().is_some()
            || self.icon_picker_workspace.is_some()
            || self.pending_delete_workspace.is_some();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        self.icon_picker_workspace = None;
        self.pending_delete_workspace = None;
        if had_overlay {
            self.mark_dirty();
        }
        self.new_tab_press = Some(NewTabPressState {
            deadline: now + NEW_TAB_LONG_PRESS_DELAY,
            triggered_long_press: false,
        });
        true
    }

    /// Updates pointer hover during an active `+` press. Cancels before threshold if pointer
    /// leaves `HitTarget::NewTabButton`; once triggered, tracks hover onto popover items.
    pub fn update_new_tab_press_hover(&mut self, hit: Option<HitTarget>) -> bool {
        let Some(press) = &self.new_tab_press else {
            return false;
        };
        if !press.triggered_long_press {
            if !matches!(hit, Some(HitTarget::NewTabButton)) {
                self.new_tab_press = None;
                return true;
            }
            return false;
        }
        self.set_hovered_target(hit)
    }

    /// Cancels any active `+` press state (e.g. on focus loss / capture loss).
    pub fn cancel_new_tab_press(&mut self) -> bool {
        self.new_tab_press.take().is_some()
    }

    pub(crate) fn open_ssh_popover(&mut self) {
        let _ = self.overlays.take_context_menu();
        self.unfocus_search_bar();
        self.icon_picker_workspace = None;
        self.pending_delete_workspace = None;
        self.pending_stop_server_confirm = false;
        self.overlays.set_popover(PopoverKind::SshHosts);
        self.ssh_popover_selected_index = 0;
        self.ssh_popover_scroll_offset = 0;
        self.mark_dirty();
    }

    pub fn clamp_ssh_popover_state(&mut self) {
        let host_count = self.effective_ssh_hosts().len();
        if self.ssh_popover_selected_index > host_count {
            self.ssh_popover_selected_index = host_count;
        }
        let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
        let anchor_y = self.metrics.height_pt.max(ui.bar_h).max(24.0) + 4.0;
        let max_vis = max_visible_ssh_hosts(self.last_win_size.1, anchor_y, &ui);
        let max_off = host_count.saturating_sub(max_vis);
        if self.ssh_popover_scroll_offset > max_off {
            self.ssh_popover_scroll_offset = max_off;
        }
    }

    pub fn move_ssh_popover_selection(&mut self, delta: isize) {
        let host_count = self.effective_ssh_hosts().len();
        let total = host_count + 1; // hosts + pinned Manage button
        let cur = self.ssh_popover_selected_index.min(host_count) as isize;
        let next = (cur + delta).rem_euclid(total as isize) as usize;
        self.ssh_popover_selected_index = next;
        if next < host_count {
            let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
            let anchor_y = self.metrics.height_pt.max(ui.bar_h).max(24.0) + 4.0;
            let max_vis = max_visible_ssh_hosts(self.last_win_size.1, anchor_y, &ui);
            if next < self.ssh_popover_scroll_offset {
                self.ssh_popover_scroll_offset = next;
            } else if next >= self.ssh_popover_scroll_offset.saturating_add(max_vis) {
                self.ssh_popover_scroll_offset = next + 1 - max_vis;
            }
        }
        self.clamp_ssh_popover_state();
        self.mark_dirty();
    }

    pub fn scroll_ssh_popover(&mut self, delta_rows: isize) -> bool {
        let host_count = self.effective_ssh_hosts().len();
        if host_count == 0 || delta_rows == 0 {
            return false;
        }
        let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
        let anchor_y = self.metrics.height_pt.max(ui.bar_h).max(24.0) + 4.0;
        let max_vis = max_visible_ssh_hosts(self.last_win_size.1, anchor_y, &ui);
        let max_off = host_count.saturating_sub(max_vis);
        let next = if delta_rows > 0 {
            self.ssh_popover_scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_off)
        } else {
            self.ssh_popover_scroll_offset
                .saturating_sub(delta_rows.unsigned_abs())
        };
        if next != self.ssh_popover_scroll_offset {
            self.ssh_popover_scroll_offset = next;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    // --- Track 3: Attachment Batch Correlation & Paste Helpers ---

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

    fn clear_pending_attachments(&mut self) {
        self.pending_attachment_batches.clear();
        self.attachment_request_to_batch.clear();
    }

    fn settle_attachment_batch(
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

    pub fn mark_dirty(&mut self) {
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn mark_config_dirty(&mut self) {
        self.config_gen = self.config_gen.saturating_add(1);
        self.dirty_gen = self.dirty_gen.saturating_add(1);
    }

    pub fn set_hovered_target(&mut self, target: Option<HitTarget>) -> bool {
        let mut submenu_changed = false;
        if let Some(menu) = self.overlays.context_menu_mut()
            && matches!(menu.kind, ContextMenuKind::Tab { .. })
        {
            match &target {
                Some(HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToSubmenu)) => {
                    if !menu.submenu_open
                        || menu.hovered_idx.is_some()
                        || menu.submenu_hovered_idx.is_some()
                    {
                        menu.submenu_open = true;
                        menu.hovered_idx = None;
                        menu.submenu_hovered_idx = None;
                        submenu_changed = true;
                    }
                }
                Some(HitTarget::ContextMenuItem(
                    ContextMenuAction::TabNew | ContextMenuAction::TabRename,
                )) => {
                    if menu.submenu_open
                        || menu.hovered_idx.is_some()
                        || menu.submenu_hovered_idx.is_some()
                    {
                        menu.submenu_open = false;
                        menu.hovered_idx = None;
                        menu.submenu_hovered_idx = None;
                        menu.submenu_scroll_y = 0.0;
                        submenu_changed = true;
                    }
                }
                Some(HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToWorkspace(_)))
                    if menu.hovered_idx.is_some() || menu.submenu_hovered_idx.is_some() =>
                {
                    menu.hovered_idx = None;
                    menu.submenu_hovered_idx = None;
                    submenu_changed = true;
                }
                _ => {}
            }
        }
        if self.hovered_target != target || submenu_changed {
            self.hovered_target = target;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    pub fn hovered_target(&self) -> Option<&HitTarget> {
        self.hovered_target.as_ref()
    }

    pub fn server_instance_id(&self) -> Option<&str> {
        self.last_server_instance_id.as_deref()
    }

    /// Returns the 0..63 preset icon index of this window's active workspace,
    /// matching `chrome::build_layout`'s fallback to the first workspace.
    pub fn active_workspace_icon_index(&self) -> Option<u8> {
        let active_ws = self
            .viewed_workspace_id
            .as_deref()
            .and_then(|id| self.workspaces.iter().find(|w| w.id == id))
            .or_else(|| self.workspaces.first())?;
        Some(workspace_icon_index(&active_ws.icon))
    }

    /// Opens or closes the foreground 64-icon picker modal for `ws_id`.
    pub fn toggle_workspace_icon_picker(&mut self, ws_id: WorkspaceId) {
        let already_open_for_ws = matches!(
            self.overlays.modal(),
            ActiveModal::WorkspaceIconPicker { workspace_id, .. } if workspace_id == &ws_id
        );
        if already_open_for_ws {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(ActiveModal::None, &mut eff);
            self.icon_picker_workspace = None;
        } else {
            let _ = self.open_workspace_icon_picker(ws_id);
        }
    }

    /// Opens the foreground self-drawn 64-icon picker modal for `workspace_id`.
    pub(crate) fn open_workspace_icon_picker(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id).cloned() else {
            return eff;
        };
        let workspace_name = ws
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("(Unnamed)")
            .to_string();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.icon_picker_workspace = None;
        self.pending_delete_workspace = None;
        self.replace_active_modal(
            ActiveModal::WorkspaceIconPicker {
                workspace_id,
                workspace_name,
                current_icon: ws.icon,
                scroll_y: 0.0,
            },
            &mut eff,
        );
        eff
    }

    /// Applies a chosen preset workspace icon, emitting `ClientControl::UpdateWorkspace`
    /// and closing the icon picker modal.
    pub fn select_workspace_icon(&mut self, ws_id: WorkspaceId, icon_id: &str) -> Vec<WireFrame> {
        let normalized = normalize_workspace_icon_id(icon_id);
        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
            workspace_id: ws_id.clone(),
            name: None,
            color: None,
            icon: Some(normalized.to_string()),
        }) {
            outbound.push(frame);
        }
        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == ws_id) {
            ws.icon = normalized.to_string();
        }
        self.icon_picker_workspace = None;
        if matches!(*self.overlays.modal(), ActiveModal::WorkspaceIconPicker { .. }) {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(ActiveModal::None, &mut eff);
        } else {
            self.mark_dirty();
        }
        outbound
    }

    fn active_terminal_sync_output_enabled(&self) -> bool {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .is_some_and(|r| r.vt.terminal().is_synchronized_output_enabled())
    }

    fn refresh_active_sync_hold(&mut self, now: Instant) {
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

    fn effective_geometry_scale(&self) -> f32 {
        self.viewport_geometry
            .map(|g| g.dpi_scale)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0)
    }

    fn geometry_from_viewport_px(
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

    /// Synchronizes whether an OS IME composition preedit is active for the terminal viewport.
    /// Activating IME immediately resets the active tab's local echo predictor back to `Probing`.
    pub(crate) fn terminal_ime_active(&self) -> bool {
        self.terminal_ime_active
    }

    pub fn set_terminal_ime_active(&mut self, active: bool) {
        if self.terminal_ime_active == active {
            return;
        }
        self.terminal_ime_active = active;
        if active
            && let Some(tab_id) = self.viewed_tab_id.as_deref()
            && let Some(replica) = self.replicas.get_mut(tab_id)
            && replica.local_echo.reset_to_probing()
        {
            self.mark_dirty();
        }
    }

    /// Returns the earliest deadline at which an active tab's unconfirmed local-echo
    /// prediction or probe expires, or `None` when local echo is idle/disabled.
    pub fn local_echo_expiry_deadline(&self) -> Option<Instant> {
        if !self.is_remote || !self.local_config.remote.local_echo {
            return None;
        }
        let tab_id = self.viewed_tab_id.as_deref()?;
        let replica = self.replicas.get(tab_id)?;
        replica.local_echo.expiry_deadline()
    }

    /// Expires stale unconfirmed local-echo predictions/probes at `now`.
    /// Returns `true` when visible predicted cells were cleared and a redraw is needed.
    pub fn expire_local_echo_if_due(&mut self, now: Instant) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let changed = replica.local_echo.expire_if_due(now);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// Returns the active tab's current Confirm-First local echo mode (if a replica exists).
    pub fn active_local_echo_mode(&self) -> Option<EchoMode> {
        let tab_id = self.viewed_tab_id.as_deref()?;
        self.replicas.get(tab_id).map(|r| r.local_echo.mode())
    }

    /// Resolves the concrete shell syntax family for `tab_id` using live foreground process,
    /// server-reported tab shell, configured local shell, and OS fallback (P2-6 & P2-7).
    pub fn shell_flavor_for_tab(&self, tab_id: &str) -> dorat_core::attachment::ShellFlavor {
        use dorat_core::attachment::{ShellFlavor, ShellOs};
        let tab = self.tabs.get(tab_id);
        let fg = tab.and_then(|t| t.runtime_status.foreground_process.as_deref());
        let tab_shell = tab.and_then(|t| t.shell.as_deref());
        let cfg_shell = if self.is_remote {
            self.remote_host_config
                .as_ref()
                .and_then(|r| r.shell.as_deref())
        } else {
            self.local_config.shell.as_deref()
        };
        let fallback_os = if self.is_remote {
            ShellOs::from_server_os(self.server_os.as_deref())
        } else {
            ShellOs::current()
        };
        let env_shell = if !self.is_remote && fallback_os == ShellOs::Posix {
            std::env::var("SHELL").ok()
        } else {
            None
        };
        ShellFlavor::resolve_for_tab(
            fg,
            tab_shell,
            cfg_shell.or(env_shell.as_deref()),
            fallback_os,
        )
    }

    /// Returns the total number of live `dorat_vt::Terminal` replicas held by this window
    /// (always `<= MAX_LIVE_REPLICAS`, i.e. `<= 3`).
    pub fn live_replica_count(&self) -> usize {
        self.replicas.len()
    }

    pub fn background_lru_len(&self) -> usize {
        self.background_lru.len()
    }

    pub fn has_replica(&self, tab_id: &str) -> bool {
        self.replicas.contains_key(tab_id)
    }

    pub fn replica_last_seq(&self, tab_id: &str) -> Option<u64> {
        self.replicas.get(tab_id).map(|r| r.last_seq)
    }

    pub fn replica_terminal(&self, tab_id: &str) -> Option<&Terminal> {
        self.replicas.get(tab_id).map(|r| r.vt.terminal())
    }

    pub fn prefer_snapshot(&self) -> bool {
        !self.vt_build_mismatch
    }

    /// Converts the resolved local `GhosttyTheme` into `dorat_vt::ThemeColors`.
    pub fn vt_theme_colors(&self) -> ThemeColors {
        let mut palette = [dorat_vt::Rgb::default(); 256];
        for (i, c) in self.resolved_theme.palette.iter().enumerate() {
            palette[i] = dorat_vt::Rgb::new(c.r, c.g, c.b);
        }
        ThemeColors {
            fg: dorat_vt::Rgb::new(
                self.resolved_theme.foreground.r,
                self.resolved_theme.foreground.g,
                self.resolved_theme.foreground.b,
            ),
            bg: dorat_vt::Rgb::new(
                self.resolved_theme.background.r,
                self.resolved_theme.background.g,
                self.resolved_theme.background.b,
            ),
            cursor: self
                .resolved_theme
                .cursor_color
                .map(|c| dorat_vt::Rgb::new(c.r, c.g, c.b)),
            palette,
            is_dark: self.resolved_theme.is_dark(),
        }
    }

    /// Called when the underlying transport disconnects before automatic reconnect.
    pub fn on_disconnected(&mut self) {
        self.connected = false;
        self.connection_gen = self.connection_gen.wrapping_add(1).max(1);
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.clear_pending_attachments();
        let mut withdrawn = Vec::new();
        self.withdraw_all_notification_slots(&mut withdrawn);
        self.pending_actions.extend(withdrawn);
        for replica in self.replicas.values_mut() {
            replica.local_echo.reset_to_probing();
        }
        self.mark_dirty();
    }

    fn is_tab_subscribed(&self, tab_id: &str) -> bool {
        self.viewed_tab_id.as_deref() == Some(tab_id)
            || self.background_lru.iter().any(|id| id == tab_id)
    }

    fn handle_seq_gap(&mut self, tab_id: &str, effects: &mut ViewEffects) {
        self.replicas.remove(tab_id);
        self.remove_from_lru(tab_id);
        if self.attached_tab_id.as_deref() == Some(tab_id) {
            self.attached_tab_id = None;
        }
        if self.viewed_tab_id.as_deref() == Some(tab_id) {
            self.clear_active_url_hover_on_content_change(&mut effects.actions);
            self.sync_hold = SyncOutputHold::None;
            self.emit_attach_for_tab_with_snapshot(
                tab_id,
                None,
                self.prefer_snapshot(),
                &mut effects.outbound,
            );
            self.attached_tab_id = Some(tab_id.to_string());
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
        } else {
            effects.push_control(&ClientControl::DetachTab {
                tab_id: tab_id.to_string(),
            });
        }
    }

    /// Processes a single `WireFrame` received from `dorat server`.
    pub fn handle_server_frame(&mut self, frame: WireFrame) -> Result<ViewEffects, ClientViewError> {
        self.handle_server_frame_at(frame, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::handle_server_frame`] for local echo
    /// reconciliation and DEC Mode 2026 hold timing.
    pub fn handle_server_frame_at(
        &mut self,
        frame: WireFrame,
        now: Instant,
    ) -> Result<ViewEffects, ClientViewError> {
        let mut effects = ViewEffects::default();

        match frame {
            WireFrame::ControlJson(_) => {
                if let Some(ctrl) = frame.parse_server_control()? {
                    self.handle_server_control(ctrl, &mut effects)?;
                }
            }
            WireFrame::PtyOutput { tab_id, seq, data } => {
                let gap = self
                    .replicas
                    .get(&tab_id)
                    .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyOutput sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id) {
                    if seq <= replica.last_seq {
                        return Ok(effects);
                    }
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    replica.vt.terminal_mut().vt_write(&data);
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    let is_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.last_seq = seq;
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    if is_viewed && self.is_remote && self.local_config.remote.local_echo {
                        let is_alt = replica.vt.terminal().is_alt_screen();
                        if is_alt {
                            replica.local_echo.reset_to_probing();
                        } else if replica.local_echo.needs_reconciliation()
                            && replica.ensure_frame_fresh().is_ok()
                            && let Some(frame) = replica.last_frame.as_ref()
                        {
                            replica.local_echo.reconcile_with_frame(frame, false, now);
                        }
                    }
                    if is_viewed {
                        if self.search_bar.visible
                            && !self.search_bar.field.text.is_empty()
                            && replica.overlay.search.dirty_after.is_none()
                        {
                            replica.overlay.search.dirty_after =
                                Some(now + Duration::from_millis(200));
                        }
                        self.clear_active_url_hover_on_content_change(&mut effects.actions);
                        self.refresh_active_sync_hold(now);
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::PtyResizeEvent {
                tab_id,
                seq,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            } => {
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }

                let gap = seq > 0
                    && self
                        .replicas
                        .get(&tab_id)
                        .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyResizeEvent sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && (seq > replica.last_seq
                        || (seq == 0 && (replica.cols != cols || replica.rows != rows)))
                {
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    let _ = replica.vt.terminal_mut().resize(
                        cols.max(1),
                        rows.max(1),
                        cell_w_px.max(1),
                        cell_h_px.max(1),
                    );
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    replica.cols = cols;
                    replica.rows = rows;
                    replica.cell_w_px = cell_w_px.max(1);
                    replica.cell_h_px = cell_h_px.max(1);
                    replica.clear_smooth_scroll();
                    let _ = replica.sync_viewport_scroll_from_vt();
                    if seq > replica.last_seq {
                        replica.last_seq = seq;
                    }
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    replica.local_echo.reset_to_probing();
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        if self.search_bar.visible {
                            self.run_search_now(true);
                        }
                        self.clear_active_url_hover_on_content_change(&mut effects.actions);
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::SnapshotChunk {
                tab_id,
                sync_id,
                snapshot_seq,
                phase,
                data,
            } => {
                self.handle_snapshot_chunk(tab_id, sync_id, snapshot_seq, phase, &data, &mut effects)?;
            }
            WireFrame::FormatterSync {
                tab_id,
                sync_id,
                seq,
                cols,
                rows,
                data,
            } => {
                self.handle_formatter_sync(tab_id, sync_id, seq, cols, rows, &data, &mut effects)?;
            }
            WireFrame::PtyInput { .. } | WireFrame::AttachmentUpload { .. } => {}
        }

        Ok(effects)
    }

    fn handle_server_control(
        &mut self,
        ctrl: ServerControl,
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        match ctrl {
            ServerControl::Welcome {
                protocol_version,
                vt_build_id,
                server_version,
                server_pid,
                server_instance_id,
                resize_pull_scrollback,
                scrollback_max_bytes,
                continuation_max_bytes,
                is_local,
                conpty_fallback,
                client_id,
                search_url_template: _,
                auto_attached_tab_id,
                server_os,
                max_attachment_bytes,
                theme: _,
                host_config,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ClientViewError::ProtocolVersionMismatch {
                        expected: PROTOCOL_VERSION,
                        actual: protocol_version,
                    });
                }

                let instance_changed = !server_instance_id.is_empty()
                    && self
                        .last_server_instance_id
                        .as_deref()
                        .is_some_and(|prev| !prev.is_empty() && prev != server_instance_id);
                let pid_changed = self
                    .last_server_pid
                    .is_some_and(|prev| prev != server_pid);
                let server_restarted = instance_changed || pid_changed;

                self.connected = true;
                self.client_id = Some(client_id);
                self.server_version = Some(server_version);
                self.server_pid = Some(server_pid);
                self.server_os = server_os;
                self.max_attachment_bytes = max_attachment_bytes;
                self.last_server_pid = Some(server_pid);
                if !server_instance_id.is_empty() {
                    self.last_server_instance_id = Some(server_instance_id);
                } else if pid_changed {
                    self.last_server_instance_id = None;
                }
                self.resize_pull_scrollback = resize_pull_scrollback;
                self.scrollback_max_bytes = scrollback_max_bytes;
                self.continuation_max_bytes = if continuation_max_bytes > 0 {
                    continuation_max_bytes
                } else {
                    DEFAULT_CONTINUATION_MAX_BYTES
                };
                self.is_remote = !is_local || !self.client_kind.is_local();
                if self.is_remote {
                    if let Some(hc) = host_config {
                        self.apply_remote_host_config(*hc);
                    } else {
                        self.remote_host_config = None;
                        self.clamp_ssh_popover_state();
                    }
                } else {
                    self.remote_host_config = None;
                }
                self.conpty_fallback = conpty_fallback;
                let vt_mismatch = vt_build_id != dorat_vt::vt_build_id();
                let build_mismatch = self
                    .server_version
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v != dorat_core::DORAT_BUILD_VERSION);
                self.vt_build_mismatch = vt_mismatch;
                self.version_skew_notice = vt_mismatch || build_mismatch;
                if build_mismatch {
                    tracing::warn!(
                        server_version = self.server_version.as_deref().unwrap_or(""),
                        client_version = dorat_core::DORAT_BUILD_VERSION,
                        server_pid,
                        "connected to an older/mismatched dorat server build; restart server when idle"
                    );
                }
                self.attached_tab_id = None;
                self.pending_auto_attached_tab_id = auto_attached_tab_id;
                self.last_sent_resize = None;

                if server_restarted {
                    tracing::info!(
                        server_pid,
                        server_instance_id = self.last_server_instance_id.as_deref().unwrap_or(""),
                        "server restart detected on Welcome; wiping stale replicas"
                    );
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.pending_new_tab = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(tab_id) = self.viewed_tab_id.clone() {
                        if self.pending_auto_attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                            self.attached_tab_id = Some(tab_id);
                        } else {
                            self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                            self.attached_tab_id = Some(tab_id);
                        }
                    }
                } else {
                    // Re-apply authoritative Welcome options onto any warm replicas.
                    for replica in self.replicas.values_mut() {
                        let term = replica.vt.terminal_mut();
                        let _ = term.set_resize_pull_scrollback(self.resize_pull_scrollback);
                        let _ = term.set_scrollback_max_bytes(self.scrollback_max_bytes);
                        let _ = term.set_continuation_max_bytes(self.continuation_max_bytes);
                    }
                }

                self.mark_dirty();
                effects.push_control(&ClientControl::QueryServerStatus);
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes,
                active_workspace_id,
                closed_tab_count,
            } => {
                self.workspaces = workspaces;
                if let Some(drag) = &self.pointer.drag_tab
                    && let Some(target_idx) = drag.last_target_idx
                    && let Some(ws) = self
                        .workspaces
                        .iter_mut()
                        .find(|w| w.id == drag.workspace_id)
                    && let Some(cur_idx) = ws.tab_ids.iter().position(|id| id == &drag.tab_id)
                {
                    let moved = ws.tab_ids.remove(cur_idx);
                    let insert_at = target_idx.min(ws.tab_ids.len());
                    ws.tab_ids.insert(insert_at, moved);
                }
                self.tabs = tabs.into_iter().map(|t| (t.id.clone(), t)).collect();
                self.tab_sizes = tab_sizes;
                self.closed_tab_count = closed_tab_count;

                // Withdraw notification slots for any tabs that disappeared from server state.
                let stale_slot_tabs: Vec<TabId> = self
                    .delivered_notification_slots
                    .keys()
                    .filter(|tid| !self.tabs.contains_key(*tid))
                    .cloned()
                    .collect();
                for tid in stale_slot_tabs {
                    self.withdraw_tab_notification_slots(&tid, &mut effects.actions);
                }

                // Auto-dismiss ConfirmCloseTab if the target tab no longer exists.
                if let ActiveModal::ConfirmCloseTab { tab_id, .. } = self.overlays.modal()
                    && !self.tabs.contains_key(tab_id)
                {
                    self.replace_active_modal(ActiveModal::None, effects);
                }

                if let Some(picker_ws) = self.icon_picker_workspace.as_deref()
                    && !self.workspaces.iter().any(|w| w.id == picker_ws)
                {
                    self.icon_picker_workspace = None;
                }
                if let ActiveModal::WorkspaceIconPicker { workspace_id, .. } = self.overlays.modal()
                    && !self.workspaces.iter().any(|w| w.id == *workspace_id)
                {
                    self.replace_active_modal(ActiveModal::None, effects);
                }
                if let Some(del_ws) = self.pending_delete_workspace.as_deref()
                    && !self.workspaces.iter().any(|w| w.id == del_ws)
                {
                    self.pending_delete_workspace = None;
                }
                if let Some(inline) = self.overlays.inline_tab_rename()
                    && !self.tabs.contains_key(&inline.tab_id)
                {
                    let _ = self.overlays.take_inline_rename();
                }

                // Prune dead replicas no longer present on the server.
                self.replicas.retain(|tid, _| self.tabs.contains_key(tid));
                self.background_lru.retain(|tid| self.tabs.contains_key(tid));

                // First confirmed remote StateSnapshot completes login, dismisses the
                // connecting modal, and commits any pending save/clear remember preference.
                if self.is_remote && !self.initial_remote_login_completed {
                    self.initial_remote_login_completed = true;
                    self.switching_to_local = false;
                    self.allow_edit_url_on_fail = false;
                    self.remote_login_return_on_fail = None;
                    self.last_remote_stop = None;
                    self.last_remote_connect_failed = None;
                    self.clear_remote_login_draft();
                    if matches!(*self.overlays.modal(), ActiveModal::RemoteConnecting { .. }) {
                        self.replace_active_modal(ActiveModal::None, effects);
                    }
                    self.commit_pending_remember_choice(effects);
                } else if !self.is_remote
                    && matches!(
                        *self.overlays.modal(),
                        ActiveModal::RemoteConnecting {
                            stage: RemoteConnectStage::StartingLocal,
                            ..
                        }
                    )
                {
                    self.switching_to_local = false;
                    self.replace_active_modal(ActiveModal::None, effects);
                }

                // Consume one-shot 0-RTT auto-attached tab id from Welcome.
                let auto_attached = self.pending_auto_attached_tab_id.take();

                // Honor persisted `StateSnapshot.active_workspace_id` ONLY on the very first
                // snapshot; subsequent snapshots strictly preserve independent per-window focus.
                let is_first_snapshot = !self.first_snapshot_applied;
                self.first_snapshot_applied = true;
                if is_first_snapshot
                    && self.viewed_workspace_id.is_none()
                    && let Some(ref persisted_ws) = active_workspace_id
                    && self.workspaces.iter().any(|w| w.id == *persisted_ws)
                {
                    self.viewed_workspace_id = Some(persisted_ws.clone());
                }

                // Independent per-window view selection (Decision 2A).
                let ws_still_exists = self
                    .viewed_workspace_id
                    .as_deref()
                    .is_some_and(|id| self.workspaces.iter().any(|w| w.id == id));
                if !ws_still_exists {
                    self.viewed_workspace_id = self.workspaces.first().map(|w| w.id.clone());
                }

                if let Some(inline) = self.overlays.inline_tab_rename() {
                    let still_in_viewed_ws = self.tabs.get(&inline.tab_id).is_some_and(|t| {
                        Some(t.workspace_id.as_str()) == self.viewed_workspace_id.as_deref()
                    });
                    if !still_in_viewed_ws {
                        let _ = self.overlays.take_inline_rename();
                    }
                }
                if let Some(menu) = self.overlays.context_menu()
                    && let ContextMenuKind::Tab { ref tab_id, .. } = menu.kind
                {
                    let still_in_viewed_ws = self.tabs.get(tab_id).is_some_and(|t| {
                        Some(t.workspace_id.as_str()) == self.viewed_workspace_id.as_deref()
                    });
                    if !still_in_viewed_ws {
                        let _ = self.overlays.take_context_menu();
                    }
                }

                if self.workspaces.is_empty() {
                    if let Some(wrong_tab) = auto_attached {
                        effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                    }
                    self.viewed_workspace_id = None;
                    self.viewed_tab_id = None;
                    self.attached_tab_id = None;
                    self.pending_new_tab = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    self.clear_url_hover_into(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                    return Ok(());
                }

                let pending_created_tab =
                    if let Some((ref pending_ws, ref prev_ids)) = self.pending_new_tab {
                        if self.viewed_workspace_id.as_deref() == Some(pending_ws.as_str()) {
                            self.workspaces
                                .iter()
                                .find(|w| w.id == *pending_ws)
                                .and_then(|ws| {
                                    ws.tab_ids
                                        .iter()
                                        .find(|id| !prev_ids.contains(*id))
                                        .cloned()
                                })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                if pending_created_tab.is_some()
                    || self
                        .pending_new_tab
                        .as_ref()
                        .is_some_and(|(ws_id, _)| !self.workspaces.iter().any(|w| w.id == *ws_id))
                {
                    self.pending_new_tab = None;
                }

                let desired_tab = if let Some(created) = pending_created_tab {
                    Some(created)
                } else {
                    self.viewed_workspace_id
                        .as_deref()
                        .and_then(|wid| self.workspaces.iter().find(|w| w.id == wid))
                        .and_then(|ws| {
                            if let Some(cur) = self.viewed_tab_id.as_deref()
                                && ws.tab_ids.iter().any(|id| id == cur)
                            {
                                return Some(cur.to_string());
                            }
                            if let Some(last) = ws.last_active_tab_id.as_deref()
                                && ws.tab_ids.iter().any(|id| id == last)
                            {
                                return Some(last.to_string());
                            }
                            ws.tab_ids.first().cloned()
                        })
                };

                let tab_changed = desired_tab != self.viewed_tab_id;
                if tab_changed {
                    let prev_tab = self.viewed_tab_id.take();
                    self.viewed_tab_id = desired_tab.clone();
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    self.pointer.wheel_notch_accum = 0.0;
                    if let Some(old_id) = prev_tab {
                        if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                            old_replica.clear_selection_mode(false);
                            old_replica.local_echo.reset_to_probing();
                            old_replica.clear_smooth_scroll();
                            self.push_background_lru(old_id, &mut effects.outbound);
                        } else if self.attached_tab_id.as_deref() == Some(old_id.as_str()) {
                            effects.push_control(&ClientControl::DetachTab { tab_id: old_id });
                        }
                    }
                    if let Some(new_id) = desired_tab.as_deref() {
                        self.remove_from_lru(new_id);
                        if let Some(new_replica) = self.replicas.get_mut(new_id) {
                            new_replica.local_echo.reset_to_probing();
                            new_replica.clear_smooth_scroll();
                            let _ = new_replica.sync_viewport_scroll_from_vt();
                        }
                    }
                    self.reconcile_search_if_stale(false);
                    self.refresh_active_sync_hold(Instant::now());
                }

                if let Some(tab_id) = self.viewed_tab_id.clone() {
                    if auto_attached.as_deref() == Some(tab_id.as_str()) {
                        // Server already auto-attached this tab on Hello (0-RTT); skip redundant
                        // AttachTab while still emitting SetFocus when this window is focused.
                        self.attached_tab_id = Some(tab_id.clone());
                        if self.focused {
                            effects.push_control(&ClientControl::SetFocus {
                                tab_id: Some(tab_id),
                                focused: true,
                            });
                        }
                    } else {
                        if let Some(wrong_tab) = auto_attached {
                            effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                        }
                        let needs_attach = self.attached_tab_id.as_deref()
                            != Some(tab_id.as_str())
                            || !self.replicas.contains_key(&tab_id);
                        if needs_attach {
                            self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                            if self.focused {
                                effects.push_control(&ClientControl::SetFocus {
                                    tab_id: Some(tab_id.clone()),
                                    focused: true,
                                });
                            }
                            self.attached_tab_id = Some(tab_id);
                        }
                    }
                } else {
                    if let Some(wrong_tab) = auto_attached {
                        effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                    }
                    self.attached_tab_id = None;
                    if tab_changed && self.focused {
                        effects.push_control(&ClientControl::SetFocus {
                            tab_id: None,
                            focused: true,
                        });
                    }
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabResized {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                seq: _,
            } => {
                // Control-plane `TabResized` is strictly metadata-only: NEVER call
                // `replica.vt.terminal_mut().resize(...)` out-of-band here! Only ordered
                // data-plane frames (`PtyResizeEvent`, `SnapshotPhase::Ready`, `FormatterSync`)
                // may resize a live replica VT.
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }
                if self.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                    && !self.replicas.contains_key(&tab_id)
                {
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::TabExited {
                tab_id,
                code,
                signal,
                auto_closed,
            } => {
                if auto_closed {
                    self.withdraw_tab_notification_slots(&tab_id, &mut effects.actions);
                    if let ActiveModal::ConfirmCloseTab {
                        tab_id: modal_tid, ..
                    } = self.overlays.modal()
                        && modal_tid == &tab_id
                    {
                        self.replace_active_modal(ActiveModal::None, effects);
                    }
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    self.tabs.remove(&tab_id);
                    for ws in &mut self.workspaces {
                        ws.tab_ids.retain(|id| id != &tab_id);
                    }
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                    }
                } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.exit_state = TabExitState::ExitedAbnormal { code, signal };
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabAttention { tab_id, attention } => {
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.attention = attention;
                }
                if attention {
                    effects.actions.push(ClientAction::Bell);
                } else {
                    self.withdraw_tab_notification_slots(&tab_id, &mut effects.actions);
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabStatus {
                tab_id,
                status,
                runtime_status,
            } => {
                if !matches!(
                    status,
                    TabAgentStatus::Blocked | TabAgentStatus::Done | TabAgentStatus::Error
                ) {
                    self.withdraw_tab_notification_slots_prefix(
                        &tab_id,
                        "dorat-agent-",
                        &mut effects.actions,
                    );
                }
                if !matches!(
                    runtime_status.task_state,
                    TaskState::Blocked | TaskState::Done | TaskState::Error
                ) {
                    self.withdraw_tab_notification_slots_prefix(
                        &tab_id,
                        "dorat-task-",
                        &mut effects.actions,
                    );
                }
                if let Some(tab) = self.tabs.get_mut(&tab_id)
                    && (tab.agent_status != status || tab.runtime_status != runtime_status)
                {
                    tab.agent_status = status;
                    tab.runtime_status = runtime_status;
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::DesktopNotification {
                tab_id,
                title,
                body,
                subtitle,
                slot_id,
                category: _,
            } => {
                if let Some(ref slot) = slot_id {
                    self.record_delivered_notification_slot(&tab_id, slot);
                }
                effects.actions.push(ClientAction::Notify {
                    tab_id,
                    title,
                    subtitle,
                    body,
                    slot_id,
                });
            }
            ServerControl::TabReopened {
                workspace_id,
                tab_id,
                closed_tab_count,
            } => {
                self.closed_tab_count = closed_tab_count;
                self.viewed_workspace_id = Some(workspace_id);
                let out = self.select_tab(tab_id);
                effects.outbound.extend(out);
                effects.actions.extend(self.drain_pending_actions());
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::AttachmentUploaded {
                request_id,
                tab_id,
                remote_path: _,
                escaped_path,
            } => {
                if let Some((batch_id, slot_idx)) =
                    self.attachment_request_to_batch.remove(&request_id)
                {
                    let ready = if let Some(batch) = self.pending_attachment_batches.get_mut(&batch_id) {
                        if batch.tab_id == tab_id && slot_idx < batch.slots.len() {
                            batch.slots[slot_idx] = Some(escaped_path);
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        batch.remaining == 0
                    } else {
                        false
                    };
                    if ready {
                        self.settle_attachment_batch(batch_id, effects);
                    }
                }
            }
            ServerControl::AttachmentUploadFailed {
                request_id,
                tab_id: _,
                code,
                message,
            } => {
                let lang = self.resolved_language();
                let formatted = if code == "unsafe_shell_path" {
                    t(lang, StrKey::AttachmentUnsafeShellPath).to_string()
                } else {
                    tf(
                        lang,
                        StrKey::AttachmentUploadFailed,
                        &[("reason", message.as_str())],
                    )
                };
                if let Some((batch_id, _slot_idx)) =
                    self.attachment_request_to_batch.remove(&request_id)
                {
                    let ready = if let Some(batch) = self.pending_attachment_batches.get_mut(&batch_id) {
                        if batch.first_error.is_none() {
                            batch.first_error = Some(formatted);
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        batch.remaining == 0
                    } else {
                        false
                    };
                    if ready {
                        self.settle_attachment_batch(batch_id, effects);
                    }
                } else {
                    self.show_attachment_error(formatted, effects);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::ClipboardWrite { tab_id: _, text } => {
                effects.actions.push(ClientAction::CopyClipboard(text));
            }
            ServerControl::ResyncRequired { tab_id, .. } => {
                if tab_id.is_empty() {
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.attached_tab_id = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(viewed) = self.viewed_tab_id.clone() {
                        self.emit_attach_for_tab(&viewed, None, &mut effects.outbound);
                        self.attached_tab_id = Some(viewed);
                    }
                } else {
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                        self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                        self.attached_tab_id = Some(tab_id);
                    }
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::OpenNewWindow => {
                effects.actions.push(ClientAction::OpenNewWindow);
            }
            ServerControl::ServerStatusReport {
                local_clients,
                remote_clients,
                remote_enabled,
                remote_listen_addr,
                conpty_fallback,
                remote_tunnel,
                remote_tunnel_logs,
                ..
            } => {
                let new_connected_clients = local_clients + remote_clients;
                let new_remote_listening = if remote_enabled {
                    remote_listen_addr
                } else {
                    None
                };
                let changed = self.connected_clients != new_connected_clients
                    || self.remote_listening != new_remote_listening
                    || self.conpty_fallback != conpty_fallback
                    || self.remote_tunnel != remote_tunnel
                    || self.remote_tunnel_logs != remote_tunnel_logs;
                if changed {
                    self.connected_clients = new_connected_clients;
                    self.remote_listening = new_remote_listening;
                    self.conpty_fallback = conpty_fallback;
                    self.remote_tunnel = remote_tunnel;
                    self.remote_tunnel_logs = remote_tunnel_logs;
                    if self.is_remote_status_visible() {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            ServerControl::RemoteTunnelStatus { state, logs } => {
                let changed = self.remote_tunnel != state || self.remote_tunnel_logs != logs;
                if changed {
                    self.remote_tunnel = state;
                    self.remote_tunnel_logs = logs;
                    if self.is_remote_status_visible() {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            ServerControl::HistoryEncryptionStatus { paused } => {
                if self.history_encryption_paused != paused {
                    self.history_encryption_paused = paused;
                    let lang = self.resolved_language();
                    let warning = t(lang, StrKey::SettingsHistoryEncryptPausedWarning);
                    if paused {
                        self.status_message = Some(warning.to_string());
                    } else if self.status_message.as_deref() == Some(warning) {
                        self.status_message = None;
                    }
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::Error { code, message } => {
                if code == "workspace_not_empty" {
                    let lang = self.resolved_language();
                    self.overlays.set_popover(PopoverKind::None);
                    self.replace_active_modal(
                        ActiveModal::Notice {
                            title: t(lang, StrKey::ModalCannotDeleteWorkspaceTitle).to_string(),
                            message: message.clone(),
                        },
                        effects,
                    );
                }
                self.status_message = Some(format!("{code}: {message}"));
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::Pong { .. } => {}
            ServerControl::ThemeChanged { .. } => {}
            ServerControl::HostConfigChanged { config } => {
                if self.is_remote {
                    self.apply_remote_host_config(config);
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::ServerShuttingDown { reason } => {
                if self.is_remote {
                    let stop_reason = match reason.as_str() {
                        "remote_disabled" => RemoteStopReason::RemoteDisabled,
                        "password_changed" | "credentials_revoked" => {
                            RemoteStopReason::CredentialsRevoked
                        }
                        _ => RemoteStopReason::HostStopped,
                    };
                    self.handle_remote_stopped(stop_reason, effects);
                }
            }
        }
        Ok(())
    }

    fn handle_snapshot_chunk(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        snapshot_seq: u64,
        phase: SnapshotPhase,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                ?phase,
                "dropping late SnapshotChunk for unsubscribed/detached tab"
            );
            return Ok(());
        }

        match phase {
            SnapshotPhase::Ready => {
                let max_cont = self.continuation_max_bytes.max(DEFAULT_CONTINUATION_MAX_BYTES);
                let mut restore = match SnapshotRestore::from_ready_chunk(data, true, max_cont) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(
                            tab_id = %tab_id,
                            error = %e,
                            "snapshot Ready chunk decode failed; falling back to FormatterSync"
                        );
                        self.replicas.remove(&tab_id);
                        self.remove_from_lru(&tab_id);
                        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                            self.clear_active_url_hover_on_content_change(&mut effects.actions);
                            self.sync_hold = SyncOutputHold::None;
                            self.emit_attach_for_tab_with_snapshot(
                                &tab_id,
                                None,
                                false,
                                &mut effects.outbound,
                            );
                            self.attached_tab_id = Some(tab_id);
                            self.mark_dirty();
                            effects.actions.push(ClientAction::Redraw);
                        } else {
                            effects.push_control(&ClientControl::DetachTab { tab_id });
                        }
                        return Ok(());
                    }
                };

                // Immediately re-apply Welcome state-affecting options.
                {
                    let term = restore.terminal_mut();
                    term.set_resize_pull_scrollback(self.resize_pull_scrollback)?;
                    term.set_scrollback_max_bytes(self.scrollback_max_bytes)?;
                    term.set_continuation_max_bytes(self.continuation_max_bytes)?;
                    // Decision 4A: immediately override `.default` with local theme colors
                    // without clobbering any dynamic OSC 4/10/11 overrides!
                    let vt_colors = self.vt_theme_colors();
                    term.apply_default_theme(&vt_colors)?;
                }

                let (cw, ch) = self
                    .tab_sizes
                    .get(&tab_id)
                    .map(|s| (s.cell_w_px, s.cell_h_px))
                    .unwrap_or_else(|| self.fallback_cell_px());

                let mut replica = TabReplica::from_snapshot_restore(
                    restore,
                    sync_id,
                    snapshot_seq,
                    cw,
                    ch,
                )?;
                sync_replica_cursor_and_overscan(&mut replica, &self.local_config);
                let (cols, rows) = (replica.cols, replica.rows);
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px: cw,
                        cell_h_px: ch,
                    },
                );

                self.replicas.insert(tab_id.clone(), replica);
                if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
                    self.push_background_lru(tab_id.clone(), &mut effects.outbound);
                } else {
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.remove_from_lru(&tab_id);
                    self.enforce_replica_cap(&mut effects.outbound);
                    if self.search_bar.visible {
                        self.run_search_now(true);
                    }
                    self.sync_hold = SyncOutputHold::None;
                    self.refresh_active_sync_hold(Instant::now());
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            SnapshotPhase::HistoryRecord => {
                let mut refresh_viewed = false;
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    let finished = match &mut replica.vt {
                        ReplicaVt::Restoring(sr) => match sr.decode_history_record(data) {
                            Ok(done) => done,
                            Err(e) => {
                                tracing::warn!(
                                    tab_id = %tab_id,
                                    error = %e,
                                    "snapshot history chunk decode failed; keeping ready screen"
                                );
                                true
                            }
                        },
                        ReplicaVt::Live(_) | ReplicaVt::Transitioning => false,
                    };
                    if finished {
                        replica.promote_to_live_if_restoring();
                        replica.active_sync_id = None;
                    }
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    refresh_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                }
                if refresh_viewed {
                    if self.search_bar.visible {
                        self.run_search_now(true);
                    }
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            SnapshotPhase::Finish => {
                let mut refresh_viewed = false;
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    replica.promote_to_live_if_restoring();
                    replica.active_sync_id = None;
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    refresh_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                }
                if refresh_viewed {
                    if self.search_bar.visible {
                        self.run_search_now(true);
                    }
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_formatter_sync(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        seq: u64,
        cols: u16,
        rows: u16,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                "dropping late FormatterSync for unsubscribed/detached tab"
            );
            return Ok(());
        }

        let (cw, ch) = self
            .tab_sizes
            .get(&tab_id)
            .map(|s| (s.cell_w_px, s.cell_h_px))
            .unwrap_or_else(|| self.fallback_cell_px());

        let mut term = Terminal::new(
            TerminalConfig {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
                scrollback_max_bytes: self.scrollback_max_bytes,
                continuation_max_bytes: self.continuation_max_bytes,
                resize_pull_scrollback: self.resize_pull_scrollback,
                enable_write_pty: false,
                is_dark: self.resolved_theme.is_dark(),
            },
            None,
        )?;
        let vt_colors = self.vt_theme_colors();
        term.apply_default_theme(&vt_colors)?;
        term.vt_write(data);

        let mut replica = TabReplica::from_live_terminal(term, Some(sync_id), seq, cw, ch)?;
        sync_replica_cursor_and_overscan(&mut replica, &self.local_config);
        self.tab_sizes.insert(
            tab_id.clone(),
            TabGridSize {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
            },
        );
        self.replicas.insert(tab_id.clone(), replica);
        if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
            self.push_background_lru(tab_id.clone(), &mut effects.outbound);
        } else {
            if self.search_bar.visible {
                self.run_search_now(false);
            }
            self.clear_active_url_hover_on_content_change(&mut effects.actions);
            self.remove_from_lru(&tab_id);
            self.enforce_replica_cap(&mut effects.outbound);
            self.sync_hold = SyncOutputHold::None;
            self.refresh_active_sync_hold(Instant::now());
        }

        self.mark_dirty();
        effects.actions.push(ClientAction::Redraw);
        Ok(())
    }

    fn remove_from_lru(&mut self, tab_id: &str) {
        self.background_lru.retain(|id| id != tab_id);
    }

    fn push_background_lru(&mut self, tab_id: TabId, outbound: &mut Vec<WireFrame>) {
        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
            return;
        }
        if !self.replicas.contains_key(&tab_id) {
            return;
        }
        self.remove_from_lru(&tab_id);
        self.background_lru.push_back(tab_id);
        self.enforce_replica_cap(outbound);
    }

    fn enforce_replica_cap(&mut self, outbound: &mut Vec<WireFrame>) {
        while self.background_lru.len() > MAX_BACKGROUND_LRU_REPLICAS
            || self.replicas.len() > MAX_LIVE_REPLICAS
        {
            let Some(evicted) = self.background_lru.pop_front() else {
                break;
            };
            if self.viewed_tab_id.as_deref() == Some(evicted.as_str()) {
                continue;
            }
            if self.replicas.remove(&evicted).is_some()
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: evicted })
            {
                outbound.push(frame);
            }
        }
    }

    fn compute_desktop_resize(
        &self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> (u16, u16, u32, u32) {
        let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
        let cw = cell_px.0.round().max(1.0) as u32;
        let ch = cell_px.1.round().max(1.0) as u32;
        (target.cols, target.rows, cw, ch)
    }

    fn emit_attach_for_tab(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        outbound: &mut Vec<WireFrame>,
    ) {
        self.emit_attach_for_tab_with_snapshot(
            tab_id,
            explicit_reason,
            self.prefer_snapshot(),
            outbound,
        );
    }

    fn emit_attach_for_tab_with_snapshot(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        prefer_snapshot: bool,
        outbound: &mut Vec<WireFrame>,
    ) {
        let last_seq = self.replicas.get(tab_id).map(|r| r.last_seq);
        let target_has_banner = self.tab_has_exit_banner(tab_id);
        let (cols, rows, cell_w_px, cell_h_px, reason) = if let Some(reason) = explicit_reason {
            let (c, r, cw, ch) = self.compute_grid_for_banner(target_has_banner);
            (Some(c), Some(r), Some(cw), Some(ch), Some(reason))
        } else if self.focused && self.client_kind.is_desktop() && self.viewport_geometry.is_some()
        {
            let (c, r, cw, ch) = self.compute_grid_for_banner(target_has_banner);
            (
                Some(c),
                Some(r),
                Some(cw),
                Some(ch),
                Some(ResizeReason::DesktopFocus),
            )
        } else {
            (None, None, None, None, None)
        };

        if let Ok(frame) = WireFrame::client_control(&ClientControl::AttachTab {
            tab_id: tab_id.to_string(),
            last_seq,
            prefer_snapshot,
            cols,
            rows,
            cell_w_px,
            cell_h_px,
            reason,
        }) {
            outbound.push(frame);
        }
    }

    /// Decision 3: focus transitions emit `SetFocus`, and on desktop focus gain emit
    /// `ResizeTab(..., ResizeReason::DesktopFocus)` with unscaled base cell pixels.
    pub fn on_focus_change(
        &mut self,
        focused: bool,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.focused = focused;
        if !focused {
            self.suppressed_key_ups.clear();
        }
        if focused {
            self.cursor_blink_epoch = Instant::now();
            if let Some(tab_id) = self.viewed_tab_id.clone() {
                let mut withdrawn = Vec::new();
                self.withdraw_tab_notification_slots(&tab_id, &mut withdrawn);
                self.pending_actions.extend(withdrawn);
            }
        }
        if self.font_preview.is_none() {
            self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
            self.last_sent_resize = None;
        }
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
            tab_id: self.viewed_tab_id.clone(),
            focused,
        }) {
            outbound.push(frame);
        }

        if focused
            && self.client_kind.is_desktop()
            && self.font_preview.is_none()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopFocus,
            }) {
                outbound.push(frame);
            }
        }

        outbound
    }

    /// Switches the window's active tab, updating the bounded LRU (evicting & emitting
    /// `DetachTab` if live replicas exceed 3), attaching the new tab with embedded
    /// `ResizeReason::DesktopTabSwitch` dimensions when focused on desktop, and updating focus.
    pub fn select_tab(&mut self, tab_id: TabId) -> Vec<WireFrame> {
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        let _ = self.overlays.take_context_menu();
        self.pending_new_tab = None;
        self.cursor_blink_epoch = Instant::now();
        let mut withdrawn = Vec::new();
        self.withdraw_tab_notification_slots(&tab_id, &mut withdrawn);
        self.pending_actions.extend(withdrawn);
        self.mark_dirty();

        if let Some(meta) = self.tabs.get_mut(&tab_id) {
            self.viewed_workspace_id = Some(meta.workspace_id.clone());
            meta.attention = false;
        }

        let mut outbound = Vec::new();
        let prev = self.viewed_tab_id.replace(tab_id.clone());
        let switched_tab = prev.as_deref() != Some(tab_id.as_str());
        if let Some(old_id) = prev
            && old_id != tab_id
        {
            if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                old_replica.clear_selection_mode(false);
                old_replica.local_echo.reset_to_probing();
                old_replica.clear_smooth_scroll();
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        if switched_tab {
            self.pointer.wheel_notch_accum = 0.0;
            self.reconcile_search_if_stale(false);
        }
        if let Some(new_replica) = self.replicas.get_mut(&tab_id) {
            new_replica.local_echo.reset_to_probing();
            new_replica.clear_smooth_scroll();
            let _ = new_replica.sync_viewport_scroll_from_vt();
        }
        self.remove_from_lru(&tab_id);
        self.enforce_replica_cap(&mut outbound);
        self.refresh_active_sync_hold(Instant::now());

        let attach_reason = if self.focused && self.client_kind.is_desktop() {
            Some(ResizeReason::DesktopTabSwitch)
        } else {
            None
        };
        self.emit_attach_for_tab(&tab_id, attach_reason, &mut outbound);
        self.attached_tab_id = Some(tab_id.clone());

        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: Some(tab_id),
                focused: true,
            })
        {
            outbound.push(frame);
        }

        outbound
    }

    /// Switches the window's viewed workspace (Decision 2A: strictly independent per client).
    pub fn select_workspace(&mut self, ws_id: WorkspaceId) -> Vec<WireFrame> {
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        self.pending_new_tab = None;
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.last_sent_resize = None;
        self.mark_dirty();

        let target_tab = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|ws| {
                ws.last_active_tab_id
                    .as_deref()
                    .filter(|tid| ws.tab_ids.iter().any(|id| id == tid))
                    .map(str::to_string)
                    .or_else(|| ws.tab_ids.first().cloned())
            });

        self.viewed_workspace_id = Some(ws_id);

        if let Some(tab_id) = target_tab {
            return self.select_tab(tab_id);
        }

        // Empty named workspace: keep old tab warm in LRU (subject to cap), detach focus from any tab.
        let mut outbound = Vec::new();
        self.pointer.wheel_notch_accum = 0.0;
        if let Some(old_id) = self.viewed_tab_id.take() {
            if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                old_replica.clear_selection_mode(false);
                old_replica.local_echo.reset_to_probing();
                old_replica.clear_smooth_scroll();
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        self.attached_tab_id = None;
        self.sync_hold = SyncOutputHold::None;
        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: None,
                focused: true,
            })
        {
            outbound.push(frame);
        }
        outbound
    }

    /// Decision 3: focused desktop window resize emits `ResizeTab(..., ResizeReason::DesktopResize)`,
    /// deduplicated by `(tab_id, cols, rows, cell_w_px, cell_h_px)`.
    pub fn on_window_resize(
        &mut self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        if self.font_preview.is_some() {
            self.mark_dirty();
            return Vec::new();
        }
        self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
        self.mark_dirty();

        let mut outbound = Vec::new();
        if self.focused
            && self.client_kind.is_desktop()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            let resize_key = (tab_id.clone(), cols, rows, cell_w_px, cell_h_px);
            if self.last_sent_resize.as_ref() == Some(&resize_key) {
                return outbound;
            }
            self.last_sent_resize = Some(resize_key);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopResize,
            }) {
                outbound.push(frame);
            }
        }
        outbound
    }

    /// Explicit `Fit` action (used in remote `⚙` popover) emits `ResizeTab(..., ManualFit)`.
    pub fn manual_fit(&mut self) -> Vec<WireFrame> {
        self.last_sent_resize = None;
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Some(tab_id) = self.viewed_tab_id.clone() {
            let (cols, rows, cell_w_px, cell_h_px) =
                self.compute_grid_for_banner(self.active_tab_has_exit_banner());
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::ManualFit,
            }) {
                outbound.push(frame);
            }
        }
        outbound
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

    /// Inverse-maps viewport-local mouse coordinates through `ViewportTransform` before
    /// handling right-click selection context menus, on-demand URL hover/clicks,
    /// terminal mouse reporting, or local drag selection.
    pub fn encode_mouse(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Option<WireFrame> {
        self.encode_mouse_with_effects(input, view_px, cell_px)
            .outbound
            .into_iter()
            .next()
    }

    /// Full mouse state machine returning both outbound PTY frames and UI side effects
    /// (`SetCursorHand`, `OpenExternalUrl`, `Redraw`, selection context menu).
    pub fn encode_mouse_with_effects(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> ViewEffects {
        self.encode_mouse_with_effects_at(input, view_px, cell_px, Instant::now())
    }

    fn encode_terminal_mouse_internal(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: Mods,
        pt: (f32, f32),
        any_button_pressed: bool,
        now: Instant,
    ) -> (bool, ViewEffects) {
        let (platform, win_w, win_h) = self.chrome_layout_size();
        let vp = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .terminal_viewport;
        if vp.w <= 0.0 || vp.h <= 0.0 {
            return (false, ViewEffects::default());
        }
        let (s, origin_pt, cell_px) = if let Some(grid) = self.last_snapped_grid
            && grid.scale > 0.0
            && grid.cell_w_px > 0.0
            && grid.cell_h_px > 0.0
        {
            (grid.scale, grid.origin_pt(), (grid.cell_w_px, grid.cell_h_px))
        } else {
            let geom = self.viewport_geometry.unwrap_or(ViewportGeometry {
                window_size_pt: (win_w, win_h),
                cell_size_pt: (8.0, 16.0),
                dpi_scale: 1.0,
            });
            let s = if geom.dpi_scale.is_finite() && geom.dpi_scale > 0.0 {
                geom.dpi_scale
            } else {
                1.0
            };
            (
                s,
                (vp.x, vp.y),
                (geom.cell_size_pt.0 * s, geom.cell_size_pt.1 * s),
            )
        };
        let input = MouseInput {
            action,
            button,
            mods,
            x_px: (pt.0 - origin_pt.0) * s,
            y_px: (pt.1 - origin_pt.1) * s,
            screen_w_px: (vp.w * s).round().max(1.0) as u32,
            screen_h_px: (vp.h * s).round().max(1.0) as u32,
            cell_w_px: cell_px.0.round().max(1.0) as u32,
            cell_h_px: cell_px.1.round().max(1.0) as u32,
            any_button_pressed,
        };
        let eff = self.encode_mouse_with_effects_inner(
            input,
            (vp.w * s, vp.h * s),
            cell_px,
            Some(pt),
            now,
        );
        let consumed = eff
            .outbound
            .iter()
            .any(|f| matches!(f, WireFrame::PtyInput { .. }));
        (consumed, eff)
    }

    fn mouse_button_bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 4,
            _ => 0,
        }
    }

    pub fn pointer_down(&mut self, ev: PointerButtonEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_down_at(ev, Instant::now())
    }

    pub fn pointer_down_at(
        &mut self,
        ev: PointerButtonEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.buttons_down |= Self::mouse_button_bit(ev.button);
        self.pointer.last_mouse_pt = Some((ev.x_pt, ev.y_pt));
        self.pointer.drag_tab = None;

        let (platform, win_w, win_h) = self.chrome_layout_size();
        let (hit, tab_at, has_terminal_vp, has_popover_or_rename) = {
            let chrome = self.ensure_chrome_layout(platform, win_w, win_h);
            (
                chrome.hit_test(ev.x_pt, ev.y_pt),
                chrome.tab_at(ev.x_pt, ev.y_pt).map(|t| t.tab_id.clone()),
                chrome.terminal_viewport.contains(ev.x_pt, ev.y_pt),
                chrome.popover.is_some() || chrome.inline_tab_rename.is_some(),
            )
        };

        let macos_ctrl_left = self.is_macos
            && ev.button == MouseButton::Left
            && (ev.mods.0 & (Mods::CTRL | Mods::ALT | Mods::SUPER | Mods::SHIFT)) == Mods::CTRL;
        if ev.button == MouseButton::Right || macos_ctrl_left {
            let tab_id = match &hit {
                HitTarget::Tab(t) => Some(t.clone()),
                _ => tab_at,
            };
            if let Some(tid) = tab_id {
                let _ = self.open_tab_context_menu(&tid, ev.x_pt, ev.y_pt);
                return (dir, eff);
            }
        }

        if ev.button == MouseButton::Left {
            match hit {
                HitTarget::TrafficLights => {}
                HitTarget::WindowDrag => {
                    self.pointer.buttons_down &= !Self::mouse_button_bit(ev.button);
                    eff.merge(self.handle_hit_target_at(HitTarget::WindowDrag, now));
                    if self.is_macos {
                        dir.window_op = Some(if ev.click_count == 2 {
                            PointerWindowOp::ZoomWindow
                        } else {
                            PointerWindowOp::BeginWindowDrag
                        });
                    }
                }
                HitTarget::Tab(tab_id) => {
                    if ev.click_count == 2 {
                        let _ = self.begin_inline_tab_rename(&tab_id);
                    } else {
                        if let Some(ws_id) = self.viewed_workspace_id.clone() {
                            self.pointer.drag_tab = Some(ActiveTabDrag {
                                workspace_id: ws_id,
                                tab_id: tab_id.clone(),
                                last_target_idx: None,
                            });
                            dir.capture = PointerCapture::Capture;
                        }
                        eff.merge(self.handle_hit_target_at(HitTarget::Tab(tab_id), now));
                    }
                }
                HitTarget::NewTabButton => {
                    if self.begin_new_tab_press_at(now) {
                        self.pointer.new_tab_captured = true;
                        dir.capture = PointerCapture::Capture;
                    }
                    dir.wake_animation = true;
                    eff.actions.push(ClientAction::Redraw);
                }
                HitTarget::Terminal => {
                    if has_popover_or_rename
                        || self.is_search_bar_focused()
                        || self.is_selection_mode_active()
                    {
                        eff.merge(self.handle_hit_target_at(HitTarget::Terminal, now));
                    }
                    self.pointer.terminal_captured = true;
                    dir.capture = PointerCapture::Capture;
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Press,
                        Some(ev.button),
                        ev.mods,
                        (ev.x_pt, ev.y_pt),
                        true,
                        now,
                    );
                    eff.merge(meff);
                }
                other => {
                    eff.merge(self.handle_hit_target_at(other, now));
                }
            }
            return (dir, eff);
        }

        match hit {
            HitTarget::ContextMenuBackdrop => {
                eff.merge(self.handle_hit_target_at(HitTarget::ContextMenuBackdrop, now));
                if ev.button == MouseButton::Right && has_terminal_vp {
                    self.pointer.terminal_captured = true;
                    dir.capture = PointerCapture::Capture;
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Press,
                        Some(ev.button),
                        ev.mods,
                        (ev.x_pt, ev.y_pt),
                        true,
                        now,
                    );
                    eff.merge(meff);
                }
            }
            HitTarget::Terminal => {
                if has_popover_or_rename
                    || self.is_search_bar_focused()
                    || self.is_selection_mode_active()
                {
                    eff.merge(self.handle_hit_target_at(HitTarget::Terminal, now));
                }
                self.pointer.terminal_captured = true;
                dir.capture = PointerCapture::Capture;
                let (_, meff) = self.encode_terminal_mouse_internal(
                    MouseAction::Press,
                    Some(ev.button),
                    ev.mods,
                    (ev.x_pt, ev.y_pt),
                    true,
                    now,
                );
                eff.merge(meff);
            }
            _ => {}
        }
        (dir, eff)
    }

    pub fn pointer_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        mods: Mods,
    ) -> (PointerDirective, ViewEffects) {
        self.pointer_move_at(x_pt, y_pt, mods, Instant::now())
    }

    pub fn pointer_move_at(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        mods: Mods,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.last_mouse_pt = Some((x_pt, y_pt));
        let (platform, win_w, win_h) = self.chrome_layout_size();

        if let Some(mut drag) = self.pointer.drag_tab.take() {
            let target = self
                .ensure_chrome_layout(platform, win_w, win_h)
                .tabs
                .iter()
                .enumerate()
                .find(|(_, t)| t.rect.contains(x_pt, y_pt))
                .map(|(i, t)| (i, t.tab_id.clone()));
            if let Some((new_idx, target_tab_id)) = target
                && target_tab_id != drag.tab_id
                && drag.last_target_idx != Some(new_idx)
            {
                if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == drag.workspace_id)
                    && let Some(cur_idx) = ws.tab_ids.iter().position(|id| id == &drag.tab_id)
                {
                    let moved = ws.tab_ids.remove(cur_idx);
                    let insert_at = new_idx.min(ws.tab_ids.len());
                    ws.tab_ids.insert(insert_at, moved);
                }
                drag.last_target_idx = Some(new_idx);
                self.mark_dirty();
                if let Ok(f) = WireFrame::client_control(&ClientControl::ReorderTab {
                    workspace_id: drag.workspace_id.clone(),
                    tab_id: drag.tab_id.clone(),
                    new_index: new_idx,
                }) {
                    eff.outbound.push(f);
                }
                eff.actions.push(ClientAction::Redraw);
            }
            self.pointer.drag_tab = Some(drag);
            return (dir, eff);
        }

        let hit = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(x_pt, y_pt);
        let hovered = match &hit {
            HitTarget::None
            | HitTarget::Terminal
            | HitTarget::WindowDrag
            | HitTarget::TrafficLights
            | HitTarget::PopoverBackground
            | HitTarget::ModalBackdrop
            | HitTarget::ModalSurface
            | HitTarget::ContextMenuBackdrop => None,
            _ => Some(hit.clone()),
        };
        let _ = self.set_hovered_target(hovered);

        if self.new_tab_press.is_some() {
            if self.update_new_tab_press_hover(Some(hit)) {
                dir.wake_animation = true;
                eff.actions.push(ClientAction::Redraw);
            }
            return (dir, eff);
        }

        if self.pointer.terminal_captured || hit == HitTarget::Terminal {
            let active_btn = if (self.pointer.buttons_down & 1) != 0 {
                Some(MouseButton::Left)
            } else if (self.pointer.buttons_down & 2) != 0 {
                Some(MouseButton::Right)
            } else if (self.pointer.buttons_down & 4) != 0 {
                Some(MouseButton::Middle)
            } else {
                None
            };
            let (_, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Motion,
                active_btn,
                mods,
                (x_pt, y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            eff.merge(meff);
        } else {
            eff.actions.extend(self.clear_url_hover());
        }
        (dir, eff)
    }

    pub fn pointer_up(&mut self, ev: PointerButtonEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_up_at(ev, Instant::now())
    }

    pub fn pointer_up_at(
        &mut self,
        ev: PointerButtonEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        self.pointer.buttons_down &= !Self::mouse_button_bit(ev.button);
        self.pointer.last_mouse_pt = Some((ev.x_pt, ev.y_pt));
        let (platform, win_w, win_h) = self.chrome_layout_size();
        let hit = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(ev.x_pt, ev.y_pt);

        if ev.button == MouseButton::Left {
            if self.pointer.new_tab_captured || self.new_tab_press.is_some() {
                let was_captured = self.pointer.new_tab_captured;
                self.pointer.new_tab_captured = false;
                let (_, peff) = self.end_new_tab_press_at(hit, now);
                eff.merge(peff);
                dir.wake_animation = true;
                if was_captured {
                    dir.capture = PointerCapture::Release;
                }
                return (dir, eff);
            }
            if self.pointer.drag_tab.take().is_some() {
                dir.capture = PointerCapture::Release;
                return (dir, eff);
            }
        }

        if self.pointer.terminal_captured {
            let (_, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Release,
                Some(ev.button),
                ev.mods,
                (ev.x_pt, ev.y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            eff.merge(meff);
            if self.pointer.buttons_down == 0 {
                self.pointer.terminal_captured = false;
                dir.capture = PointerCapture::Release;
            }
        }
        (dir, eff)
    }

    pub fn pointer_scroll(&mut self, ev: PointerScrollEvent) -> (PointerDirective, ViewEffects) {
        self.pointer_scroll_at(ev, Instant::now())
    }

    pub fn pointer_scroll_at(
        &mut self,
        ev: PointerScrollEvent,
        now: Instant,
    ) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();

        if self.handle_modal_scroll(ev.x_pt, ev.y_pt, ev.modal_delta_y_pt) {
            self.pointer.wheel_notch_accum = 0.0;
            return (dir, eff);
        }
        let (platform, win_w, win_h) = self.chrome_layout_size();
        if self
            .ensure_chrome_layout(platform, win_w, win_h)
            .hit_test(ev.x_pt, ev.y_pt)
            != HitTarget::Terminal
        {
            self.pointer.wheel_notch_accum = 0.0;
            return (dir, eff);
        }

        if self.local_config.smooth_scroll
            && !self.is_active_mouse_or_alt_screen()
            && let Some((delta_px, precise)) = ev.smooth_delta_px
        {
            self.pointer.wheel_notch_accum = 0.0;
            let cell_h_px = self
                .last_snapped_grid
                .filter(|g| g.cell_h_px > 0.0)
                .map(|g| g.cell_h_px)
                .unwrap_or_else(|| {
                    self.viewport_geometry
                        .map(|g| (g.cell_size_pt.1 * g.dpi_scale).max(1.0))
                        .unwrap_or(16.0)
                });
            let changed = if precise {
                delta_px.abs() > 0.0 && self.on_scroll_px(delta_px, cell_h_px)
            } else {
                delta_px.abs() > 0.001 && self.on_scroll_wheel_smooth(delta_px, cell_h_px, now)
            };
            if changed {
                dir.wake_animation = true;
                eff.actions.push(ClientAction::Redraw);
            }
            return (dir, eff);
        }

        self.pointer.wheel_notch_accum += ev.discrete_notches_delta;
        let notches = self.pointer.wheel_notch_accum.trunc() as isize;
        if notches == 0 {
            return (dir, eff);
        }
        self.pointer.wheel_notch_accum -= notches as f32;

        let btn = if notches > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let mut consumed = false;
        for _ in 0..notches.unsigned_abs().min(12) {
            let (c, meff) = self.encode_terminal_mouse_internal(
                MouseAction::Press,
                Some(btn),
                ev.mods,
                (ev.x_pt, ev.y_pt),
                self.pointer.buttons_down != 0,
                now,
            );
            if c {
                consumed = true;
            }
            eff.merge(meff);
        }
        if !consumed {
            let _ = self.on_scroll(-notches * (ev.lines_per_notch.max(1) as isize));
        }
        (dir, eff)
    }

    pub fn pointer_leave(&mut self) -> (PointerDirective, ViewEffects) {
        let mut eff = ViewEffects::default();
        let _ = self.set_hovered_target(None);
        eff.actions.extend(self.clear_url_hover());
        (PointerDirective::default(), eff)
    }

    pub fn pointer_cancel(&mut self) -> (PointerDirective, ViewEffects) {
        self.pointer_cancel_at(Instant::now())
    }

    pub fn pointer_cancel_at(&mut self, now: Instant) -> (PointerDirective, ViewEffects) {
        let mut dir = PointerDirective::default();
        let mut eff = ViewEffects::default();
        let was_terminal = self.pointer.terminal_captured;
        let buttons_down = self.pointer.buttons_down;
        let last_pt = self.pointer.last_mouse_pt.unwrap_or((-1.0, -1.0));
        let had_capture =
            was_terminal || self.pointer.new_tab_captured || self.pointer.drag_tab.is_some();
        let cancelling_active = had_capture || self.new_tab_press.is_some();
        self.pointer = PointerGestureState::default();
        if cancelling_active {
            self.url_mouse_down = None;
            self.left_click_tracker.reset();
        }
        if self.cancel_new_tab_press() {
            dir.wake_animation = true;
            eff.actions.push(ClientAction::Redraw);
        }
        if was_terminal {
            let mut remaining = buttons_down;
            for btn in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
                let bit = Self::mouse_button_bit(btn);
                if (buttons_down & bit) != 0 {
                    remaining &= !bit;
                    let (_, meff) = self.encode_terminal_mouse_internal(
                        MouseAction::Release,
                        Some(btn),
                        Mods(0),
                        last_pt,
                        remaining != 0,
                        now,
                    );
                    eff.merge(meff);
                }
            }
        }
        if had_capture {
            dir.capture = PointerCapture::Release;
        }
        (dir, eff)
    }

    /// Deterministic timestamp-parameterized entry point for [`Self::encode_mouse_with_effects`].
    pub fn encode_mouse_with_effects_at(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        now: Instant,
    ) -> ViewEffects {
        self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
        self.encode_mouse_with_effects_inner(input, view_px, cell_px, None, now)
    }

    fn encode_mouse_with_effects_inner(
        &mut self,
        input: MouseInput,
        view_px: (f32, f32),
        cell_px: (f32, f32),
        anchor_pt: Option<(f32, f32)>,
        now: Instant,
    ) -> ViewEffects {
        let mut effects = ViewEffects::default();

        // While a foreground modal or context menu is open, never forward mouse to terminal.
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            self.left_click_tracker.reset();
            return effects;
        }
        if input.action == MouseAction::Press {
            if self.is_selection_mode_active() {
                self.exit_selection_mode(false);
            }
            if self.is_search_bar_focused() {
                self.unfocus_search_bar();
            }
        }

        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return effects;
        };
        let is_desktop = self.client_kind.is_desktop();
        let Some((
            pty_cols,
            pty_rows,
            mouse_tracking,
            viewport_gen,
            is_alt_screen,
            has_selection,
            selecting_drag,
            scroll_offset_px,
            scroll_cell_h_px,
        )) = self.replicas.get(&tab_id).map(|r| {
            let (c, rr) = r.vt.terminal().size();
            (
                c,
                rr,
                r.vt.terminal().is_mouse_tracking_enabled(),
                r.viewport_gen,
                r.vt.terminal().is_alt_screen(),
                r.vt.terminal().has_selection(),
                r.selecting_drag,
                r.scroll_offset_px,
                r.smooth_scroll_cell_h_px,
            )
        }) else {
            return effects;
        };

        let tf = if is_desktop {
            ViewportTransform::unscaled(pty_cols.max(1), pty_rows.max(1), cell_px.0, cell_px.1)
        } else {
            compute_viewport_transform(
                pty_cols.max(1),
                pty_rows.max(1),
                view_px.0,
                view_px.1,
                cell_px.0,
                cell_px.1,
            )
        };
        let subrow_shift_y = if scroll_offset_px.is_finite()
            && scroll_offset_px != 0.0
            && scroll_cell_h_px > 0.0
        {
            (scroll_offset_px.round() / scroll_cell_h_px) * tf.cell_h * tf.scale
        } else {
            0.0
        };
        let map_point = |x_px: f32, y_px: f32| -> Option<(u16, u16)> {
            if subrow_shift_y == 0.0 {
                return inverse_map_point(x_px, y_px, &tf);
            }
            if x_px < tf.offset_x
                || y_px < tf.offset_y
                || x_px >= tf.offset_x + tf.scaled_w
                || y_px >= tf.offset_y + tf.scaled_h
            {
                return None;
            }
            let adjusted_y = y_px - subrow_shift_y;
            if adjusted_y < tf.offset_y || adjusted_y >= tf.offset_y + tf.scaled_h {
                // Audit P3-02: pointer is over a scrolled-in overscan strip (outside the main
                // viewport grid). Return `None` so normal hover/click never hits a link from the
                // clamped edge row, while drag selection still falls through to clamped extension.
                return None;
            }
            inverse_map_point(x_px, adjusted_y, &tf)
        };

        let key_mods = KeyMods::from_ghostty_bits(input.mods.0);
        self.last_mouse_mods = key_mods;

        // 1. Always finish paired TUI-URL release suppression EVEN if Cmd/Ctrl was released
        //    before mouse-up OR the pointer moved outside the grid!
        if self.suppressed_url_mouse_down {
            match (input.action, input.button) {
                (MouseAction::Release, Some(MouseButton::Left)) => {
                    self.suppressed_url_mouse_down = false;
                    if let Some((dx, dy, pending)) = self.url_mouse_down.take() {
                        let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                        if dist <= 3.0 {
                            match pending {
                                PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                                    effects.actions.push(ClientAction::OpenExternalUrl(url));
                                }
                                PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                                    effects.actions.push(ClientAction::OpenLocalPath(path));
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some((col, row)) = map_point(input.x_px, input.y_px) {
                        self.last_mouse_cell = Some((col, row));
                        self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
                    } else {
                        self.clear_url_hover_into(&mut effects.actions);
                    }
                    return effects;
                }
                (MouseAction::Motion, _) => {
                    if let Some((dx, dy, _)) = &self.url_mouse_down {
                        let dist = ((input.x_px - *dx).powi(2) + (input.y_px - *dy).powi(2)).sqrt();
                        if dist > 3.0 {
                            self.url_mouse_down = None;
                        }
                    }
                    return effects;
                }
                _ => {}
            }
        }

        // 1b. Always finish an active local drag or Shift+Click selection on Left Release EVEN if
        //     the pointer moved outside the viewport OR Shift was released before mouse-up!
        if selecting_drag
            && input.action == MouseAction::Release
            && input.button == Some(MouseButton::Left)
        {
            let mut visual_changed = false;
            let mut had_drag_selection = false;
            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                let gesture_changed = replica.selection_gesture_changed;
                let shift_extended = replica.selection_shift_extended;
                let granularity = replica.selection_granularity;
                replica.selecting_drag = false;
                replica.selection_granularity = SelectionGranularity::Cell;
                replica.selection_gesture_changed = false;
                replica.selection_shift_extended = false;
                if gesture_changed {
                    if !shift_extended
                        && granularity == SelectionGranularity::Cell
                        && replica.vt.terminal().active_selection_is_single_cell()
                    {
                        let _ = replica.vt.terminal_mut().clear_selection();
                        replica.render_dirty = true;
                        visual_changed = true;
                    } else if replica.vt.terminal().has_selection() {
                        had_drag_selection = true;
                        replica.render_dirty = true;
                        visual_changed = true;
                    }
                } else if granularity != SelectionGranularity::Cell
                    && !replica.vt.terminal().has_selection()
                {
                    replica.vt.terminal_mut().clear_selection_anchor();
                }
            }
            if had_drag_selection
                && let Some(selected_text) = self.copy_selection()
                && !selected_text.is_empty()
            {
                effects
                    .actions
                    .push(ClientAction::CopyClipboard(selected_text));
            }
            if let Some((dx, dy, pending)) = self.url_mouse_down.take()
                && !had_drag_selection
            {
                let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                if dist <= 3.0 {
                    match pending {
                        PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenExternalUrl(url));
                        }
                        PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenLocalPath(path));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((col, row)) = map_point(input.x_px, input.y_px) {
                self.last_mouse_cell = Some((col, row));
                self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
            } else {
                self.last_mouse_cell = None;
                self.clear_url_hover_into(&mut effects.actions);
            }
            if visual_changed {
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            return effects;
        }

        let mod_held = self.is_url_modifier_held(key_mods);
        let shift_bypass = (input.mods.0 & Mods::SHIFT) != 0;

        let in_bounds_cell = map_point(input.x_px, input.y_px);
        let cell = in_bounds_cell.or_else(|| {
            if (selecting_drag && input.action == MouseAction::Motion && input.any_button_pressed)
                || (mouse_tracking
                    && !shift_bypass
                    && !selecting_drag
                    && (input.action == MouseAction::Release
                        || (input.action == MouseAction::Motion && input.any_button_pressed)))
                || (is_desktop
                    && shift_bypass
                    && input.action == MouseAction::Press
                    && input.button == Some(MouseButton::Left)
                    && input.x_px >= 0.0
                    && input.y_px >= 0.0
                    && input.x_px < view_px.0
                    && input.y_px < view_px.1)
            {
                clamped_cell_from_point(input.x_px, input.y_px - subrow_shift_y, &tf)
            } else {
                None
            }
        });
        let Some((col, row)) = cell else {
            self.last_mouse_cell = None;
            self.clear_url_hover_into(&mut effects.actions);
            return effects;
        };
        self.last_mouse_cell = in_bounds_cell;

        // 2. Right-click on active selection opens self-drawn Copy / Search context menu
        //    when mouse reporting is inactive OR Shift override is held.
        if input.action == MouseAction::Press
            && input.button == Some(MouseButton::Right)
            && has_selection
            && (!mouse_tracking || shift_bypass)
            && let Some(selected_text) = self.copy_selection()
        {
            self.clear_url_hover_into(&mut effects.actions);
            self.left_click_tracker.reset();
            let (ax, ay) = anchor_pt.unwrap_or_else(|| {
                let (ox, oy) = self.last_terminal_viewport_origin;
                (ox + input.x_px, oy + input.y_px)
            });
            self.overlays
                .open_context_menu(ContextMenuState::selection(ax, ay, selected_text));
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
            return effects;
        }

        // 3. On-demand URL hover & click evaluation.
        if mouse_tracking {
            if mod_held && in_bounds_cell.is_some() {
                let hit = self.query_url_at(&tab_id, viewport_gen, col, row);
                if let Some(m) = hit {
                    self.set_url_hover_state(Some(m.clone()), true, &mut effects.actions);
                    if input.action == MouseAction::Press && input.button == Some(MouseButton::Left)
                    {
                        self.suppressed_url_mouse_down = true;
                        self.url_mouse_down = match m.action {
                            ContentAction::OpenUrl { url, .. } => {
                                Some((input.x_px, input.y_px, PendingLinkClick::OpenUrl(url)))
                            }
                            ContentAction::OpenLocalFile { path, .. } if !self.is_remote => Some((
                                input.x_px,
                                input.y_px,
                                PendingLinkClick::OpenLocalFile(path),
                            )),
                            ContentAction::OpenLocalFile { .. } => None,
                        };
                        return effects;
                    }
                    if input.action == MouseAction::Motion {
                        return effects;
                    }
                } else {
                    self.set_url_hover_state(None, false, &mut effects.actions);
                }
            } else {
                // Under TUI mouse tracking without Cmd/Ctrl, plain hover & click ALWAYS
                // pass straight through to the TUI!
                self.set_url_hover_state(None, false, &mut effects.actions);
            }
        } else if input.action == MouseAction::Motion && !selecting_drag {
            self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
        }

        // 4. Terminal mouse reporting protocol (when active and not Shift-bypassed).
        let grid_w = (f32::from(tf.cols) * tf.cell_w).max(1.0);
        let grid_h = (f32::from(tf.rows) * tf.cell_h).max(1.0);
        let unscaled_x =
            ((input.x_px - tf.offset_x) / tf.scale).clamp(0.0, (grid_w - 0.01).max(0.0));
        let unscaled_y =
            ((input.y_px - tf.offset_y) / tf.scale).clamp(0.0, (grid_h - 0.01).max(0.0));

        if !shift_bypass
            && !selecting_drag
            && let Some(replica) = self.replicas.get_mut(&tab_id)
        {
            replica.mouse_encoder.sync_from_terminal(replica.vt.terminal());
            let mapped = MouseInput {
                action: input.action,
                button: input.button,
                mods: input.mods,
                x_px: unscaled_x,
                y_px: unscaled_y,
                screen_w_px: grid_w.round().max(1.0) as u32,
                screen_h_px: grid_h.round().max(1.0) as u32,
                cell_w_px: tf.cell_w.round().max(1.0) as u32,
                cell_h_px: tf.cell_h.round().max(1.0) as u32,
                any_button_pressed: input.any_button_pressed,
            };
            let bytes = replica.mouse_encoder.encode(&mapped);
            if !bytes.is_empty() {
                if input.action == MouseAction::Press {
                    self.left_click_tracker.reset();
                }
                effects.outbound.push(WireFrame::PtyInput {
                    tab_id,
                    data: Bytes::from(bytes),
                });
                return effects;
            }
        }

        // 5. Local viewport/scrollback selection + normal-mode URL click handling.
        let mut visual_changed = false;
        let mut extended_existing = false;
        let mut suppress_url_open = false;
        let mut dragged = false;
        let mut left_press_click_count: u8 = 1;
        let mut double_click_url_span: Option<((u16, u16), (u16, u16))> = None;
        if input.action == MouseAction::Press {
            match input.button {
                Some(MouseButton::Left) => {
                    if shift_bypass && !mouse_tracking {
                        self.left_click_tracker.reset();
                        left_press_click_count = 1;
                    } else {
                        let max_click_dist = cell_px.0.min(cell_px.1).max(4.0);
                        left_press_click_count = self.left_click_tracker.register(
                            input.x_px,
                            input.y_px,
                            now,
                            max_click_dist,
                            &tab_id,
                            viewport_gen,
                            is_alt_screen,
                            shift_bypass,
                        );
                    }
                    if left_press_click_count == 2 {
                        double_click_url_span = self
                            .query_url_at(&tab_id, viewport_gen, col, row)
                            .and_then(|m| content_match_viewport_span(&m));
                    }
                }
                Some(MouseButton::Right | MouseButton::Middle) => {
                    self.left_click_tracker.reset();
                }
                _ => {}
            }
        }

        if let Some(replica) = self.replicas.get_mut(&tab_id) {
            match (input.action, input.button) {
                (MouseAction::Press, Some(MouseButton::Left)) => {
                    match left_press_click_count {
                        2 => {
                            let selected = if let Some((start, end)) = double_click_url_span {
                                replica
                                    .vt
                                    .terminal_mut()
                                    .select_viewport_range_with_anchor(
                                        start,
                                        end,
                                        (col, row),
                                        false,
                                    )
                                    .is_ok()
                            } else {
                                replica
                                    .vt
                                    .terminal_mut()
                                    .select_word_viewport((col, row))
                                    .unwrap_or(false)
                            };
                            replica.selecting_drag = true;
                            replica.selection_granularity = SelectionGranularity::Word;
                            replica.selection_gesture_changed = selected;
                            replica.selection_shift_extended = false;
                            suppress_url_open = true;
                        }
                        3 => {
                            let selected = replica
                                .vt
                                .terminal_mut()
                                .select_line_viewport((col, row))
                                .unwrap_or(false);
                            replica.selecting_drag = true;
                            replica.selection_granularity = SelectionGranularity::Line;
                            replica.selection_gesture_changed = selected;
                            replica.selection_shift_extended = false;
                            suppress_url_open = true;
                        }
                        _ => {
                            let can_extend = shift_bypass && (!mouse_tracking || has_selection);
                            if can_extend
                                && replica
                                    .vt
                                    .terminal_mut()
                                    .extend_selection_viewport((col, row), false)
                                    .unwrap_or(false)
                            {
                                extended_existing = true;
                                replica.selecting_drag = true;
                                replica.selection_granularity = SelectionGranularity::Cell;
                                replica.selection_gesture_changed = true;
                                replica.selection_shift_extended = true;
                            } else {
                                let _ = replica
                                    .vt
                                    .terminal_mut()
                                    .begin_selection_viewport((col, row));
                                replica.selecting_drag = true;
                                replica.selection_granularity = SelectionGranularity::Cell;
                                replica.selection_gesture_changed = false;
                                replica.selection_shift_extended = false;
                            }
                        }
                    }
                    replica.render_dirty = true;
                    visual_changed = true;
                }
                (MouseAction::Motion, _) if replica.selecting_drag && input.any_button_pressed => {
                    if replica
                        .vt
                        .terminal_mut()
                        .update_selection_drag_viewport_with_granularity(
                            (col, row),
                            false,
                            replica.selection_granularity,
                        )
                        .unwrap_or(false)
                    {
                        replica.selection_gesture_changed = true;
                        replica.render_dirty = true;
                        visual_changed = true;
                        dragged = true;
                    }
                }
                (MouseAction::Release, Some(MouseButton::Left)) => {
                    replica.selecting_drag = false;
                    replica.selection_granularity = SelectionGranularity::Cell;
                    replica.selection_gesture_changed = false;
                    replica.selection_shift_extended = false;
                }
                _ => {}
            }
        }
        if extended_existing || dragged {
            self.left_click_tracker.reset();
        }

        if input.action == MouseAction::Press && input.button == Some(MouseButton::Left) {
            if extended_existing || suppress_url_open {
                self.url_mouse_down = None;
            } else {
                let click_mode = self.local_config.content.url_click_mode;
                let allow_local = !self.is_remote;
                self.url_mouse_down = self
                    .query_url_at(&tab_id, viewport_gen, col, row)
                    .and_then(|m| {
                        let explicit = m.action.is_explicit_underline();
                        if !url_click_allowed(click_mode, explicit, mod_held) {
                            return None;
                        }
                        match m.action {
                            ContentAction::OpenUrl { url, .. } => {
                                Some((input.x_px, input.y_px, PendingLinkClick::OpenUrl(url)))
                            }
                            ContentAction::OpenLocalFile { path, .. } if allow_local => Some((
                                input.x_px,
                                input.y_px,
                                PendingLinkClick::OpenLocalFile(path),
                            )),
                            ContentAction::OpenLocalFile { .. } => None,
                        }
                    });
            }
        }

        if input.action == MouseAction::Release && input.button == Some(MouseButton::Left) {
            if let Some((dx, dy, pending)) = self.url_mouse_down.take() {
                let dist = ((input.x_px - dx).powi(2) + (input.y_px - dy).powi(2)).sqrt();
                if dist <= 3.0 {
                    match pending {
                        PendingLinkClick::OpenUrl(url) if is_safe_external_url(&url) => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenExternalUrl(url));
                        }
                        PendingLinkClick::OpenLocalFile(path) if !self.is_remote => {
                            if let Some(replica) = self.replicas.get_mut(&tab_id) {
                                replica.vt.terminal_mut().clear_selection_anchor();
                            }
                            self.left_click_tracker.reset();
                            effects.actions.push(ClientAction::OpenLocalPath(path));
                        }
                        _ => {}
                    }
                }
            }
            self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut effects.actions);
        }

        if visual_changed {
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
        }

        effects
    }

    fn is_url_modifier_held(&self, mods: KeyMods) -> bool {
        if self.is_macos {
            mods.super_key
        } else {
            mods.ctrl
        }
    }

    fn query_url_at(
        &mut self,
        tab_id: &str,
        viewport_gen: u64,
        col: u16,
        row: u16,
    ) -> Option<ContentMatch> {
        let allow_local_files = !self.is_remote;
        let meta_cwd = if allow_local_files {
            self.tabs
                .get(tab_id)
                .and_then(|t| t.cwd.as_deref())
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let replica = self.replicas.get(tab_id)?;
        let effective_cwd = if allow_local_files {
            meta_cwd.or_else(|| replica.vt.terminal().pwd())
        } else {
            None
        };
        match_at_with_context(
            replica.vt.terminal(),
            &mut self.url_line_cache,
            tab_id,
            viewport_gen,
            col,
            row,
            LocalFileContext {
                cwd: effective_cwd.as_deref(),
                allow_local_files,
            },
        )
    }

    fn refresh_url_hover_at(
        &mut self,
        tab_id: &str,
        viewport_gen: u64,
        col: u16,
        row: u16,
        actions: &mut Vec<ClientAction>,
    ) {
        let Some(replica) = self.replicas.get(tab_id) else {
            self.set_url_hover_state(None, false, actions);
            return;
        };
        let mouse_tracking = replica.vt.terminal().is_mouse_tracking_enabled();
        let mod_held = self.is_url_modifier_held(self.last_mouse_mods);
        if mouse_tracking && !mod_held {
            self.set_url_hover_state(None, false, actions);
            return;
        }
        let click_mode = self.local_config.content.url_click_mode;
        let matched = self.query_url_at(tab_id, viewport_gen, col, row);
        let clickable = matched.as_ref().is_some_and(|m| {
            let explicit = m.action.is_explicit_underline();
            if mouse_tracking {
                mod_held
            } else {
                url_click_allowed(click_mode, explicit, mod_held)
            }
        });
        self.set_url_hover_state(matched, clickable, actions);
    }

    fn set_url_hover_state(
        &mut self,
        next: Option<ContentMatch>,
        clickable: bool,
        actions: &mut Vec<ClientAction>,
    ) {
        let next_hand = next.is_some() && clickable;
        let visual_changed = self.hovered_url != next || self.hovered_url_clickable != next_hand;
        let hand_changed = self.cursor_hand_active != next_hand;
        if visual_changed {
            self.hovered_url = next;
            self.hovered_url_clickable = next_hand;
            self.mark_dirty();
            actions.push(ClientAction::Redraw);
        }
        if hand_changed {
            self.cursor_hand_active = next_hand;
            actions.push(ClientAction::SetCursorHand(next_hand));
        }
    }

    fn clear_url_hover_into(&mut self, actions: &mut Vec<ClientAction>) {
        self.last_mouse_cell = None;
        self.url_mouse_down = None;
        self.set_url_hover_state(None, false, actions);
    }

    /// Clears stale hovered URL underline and hand cursor when the active tab's viewport content
    /// changes (PTY output, resize, `FormatterSync`, `SnapshotChunk`) without scanning the grid.
    fn clear_active_url_hover_on_content_change(&mut self, actions: &mut Vec<ClientAction>) {
        if self.hovered_url.is_some() || self.hovered_url_clickable || self.cursor_hand_active {
            self.hovered_url = None;
            self.hovered_url_clickable = false;
            self.url_mouse_down = None;
            if self.cursor_hand_active {
                self.cursor_hand_active = false;
                actions.push(ClientAction::SetCursorHand(false));
            }
        }
    }

    /// Resets hovered URL underline and hand cursor (e.g., on `mouseExited:` / `WM_MOUSELEAVE`).
    pub fn clear_url_hover(&mut self) -> Vec<ClientAction> {
        let mut actions = Vec::new();
        self.clear_url_hover_into(&mut actions);
        actions
    }

    /// Re-evaluates stationary URL hover highlight & hand cursor when modifier keys change
    /// (`flagsChanged:` on macOS, modifier `WM_KEYDOWN`/`WM_KEYUP` on Windows).
    pub fn on_modifiers_changed(&mut self, mods: KeyMods) -> Vec<ClientAction> {
        let mut actions = Vec::new();
        self.last_mouse_mods = mods;
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            return actions;
        }
        let Some((col, row)) = self.last_mouse_cell else {
            return actions;
        };
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return actions;
        };
        let Some(viewport_gen) = self.replicas.get(&tab_id).map(|r| r.viewport_gen) else {
            return actions;
        };
        self.refresh_url_hover_at(&tab_id, viewport_gen, col, row, &mut actions);
        actions
    }

    pub fn hovered_url(&self) -> Option<&ContentMatch> {
        self.hovered_url.as_ref()
    }

    pub fn cursor_hand_active(&self) -> bool {
        self.cursor_hand_active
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

    pub(crate) fn active_selection_cursor(&self) -> Option<((u16, u32), TabId)> {
        let tid = self.viewed_tab_id.clone()?;
        let sm = self.replicas.get(&tid)?.overlay.selection_mode.as_ref()?;
        Some((sm.cursor, tid))
    }

    pub fn selection_mode_cursor_viewport(&self) -> Option<(u16, u16)> {
        let tid = self.viewed_tab_id.as_deref()?;
        let replica = self.replicas.get(tid)?;
        let sm = replica.overlay.selection_mode.as_ref()?;
        let sb = replica.vt.terminal().scrollbar();
        let top = sb.offset as u32;
        let end = top.saturating_add(sb.len as u32);
        if sm.cursor.1 >= top && sm.cursor.1 < end {
            Some((sm.cursor.0, (sm.cursor.1 - top) as u16))
        } else {
            None
        }
    }

    pub fn is_search_bar_visible(&self) -> bool {
        self.search_bar.visible
    }

    pub fn is_search_bar_focused(&self) -> bool {
        self.search_bar.visible && self.search_bar.focused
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
        (
            search.current_idx,
            search.matches.len(),
            search.error.is_some(),
        )
    }

    fn current_search_key(&self) -> (String, bool, bool) {
        (
            self.search_bar.field.text.clone(),
            self.search_bar.case_sensitive,
            self.search_bar.regex_mode,
        )
    }

    pub(crate) fn reconcile_search_if_stale(&mut self, preserve_match: bool) {
        if !self.search_bar.visible {
            return;
        }
        let key = self.current_search_key();
        let stale = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .is_some_and(|r| {
                r.overlay.search.compiled_key.as_ref() != Some(&key)
                    || r.overlay.search.dirty_after.is_some()
            });
        if stale {
            self.run_search_now(preserve_match);
        }
    }

    pub(crate) fn unfocus_search_bar(&mut self) {
        if self.search_bar.focused {
            self.search_bar.focused = false;
            self.search_bar.field.clear_preedit();
            self.mark_dirty();
        }
    }

    pub(crate) fn open_search_bar(&mut self, query_override: Option<String>, focus: bool) {
        if focus {
            self.overlays.set_popover(PopoverKind::None);
            let _ = self.overlays.take_context_menu();
            let _ = self.overlays.take_inline_rename();
            self.exit_selection_mode(false);
        }
        let was_hidden = !self.search_bar.visible;
        self.search_bar.visible = true;
        self.search_bar.focused = focus;
        if let Some(q) = query_override {
            self.search_bar.field.set_text(q);
            self.search_bar.last_query = self.search_bar.field.text.clone();
            self.search_bar.field.select_all();
        } else if was_hidden {
            let remembered = self.search_bar.last_query.clone();
            self.search_bar.field.set_text(remembered);
            self.search_bar.field.select_all();
        }
        self.run_search_now(false);
        self.mark_dirty();
    }

    pub(crate) fn close_search_bar(&mut self) {
        if !self.search_bar.visible {
            return;
        }
        for replica in self.replicas.values_mut() {
            replica.clear_search_cache();
        }
        self.search_bar.last_query = self.search_bar.field.text.clone();
        self.search_bar.visible = false;
        self.search_bar.focused = false;
        self.search_bar.field.clear_preedit();
        self.search_bar.field.set_error(None);
        self.mark_dirty();
    }

    pub(crate) fn run_search_now(&mut self, preserve_match: bool) {
        let query = self.search_bar.field.text.clone();
        let key = (
            query.clone(),
            self.search_bar.case_sensitive,
            self.search_bar.regex_mode,
        );
        self.search_bar.last_query = query.clone();
        self.search_bar.field.set_error(None);

        let Some(tab_id) = self.viewed_tab_id.clone() else {
            self.mark_dirty();
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            self.mark_dirty();
            return;
        };
        replica.overlay.search.dirty_after = None;
        replica.overlay.search.error = None;
        replica.overlay.search.matches.clear();

        if query.is_empty() {
            replica.clear_search_match_pin();
            replica.overlay.search.current_idx = None;
            replica.overlay.search.compiled_key = Some(key);
            self.mark_dirty();
            return;
        }

        let pattern = if self.search_bar.regex_mode {
            query
        } else {
            regex_lite::escape(&query)
        };
        let re = match regex_lite::RegexBuilder::new(&pattern)
            .case_insensitive(!self.search_bar.case_sensitive)
            .build()
        {
            Ok(re) => re,
            Err(e) => {
                let msg = e.to_string();
                replica.overlay.search.error = Some(msg.clone());
                replica.overlay.search.current_idx = None;
                replica.overlay.search.compiled_key = Some(key);
                replica.clear_search_match_pin();
                self.search_bar.field.set_error(Some(msg));
                self.mark_dirty();
                return;
            }
        };

        let prev_pos = if preserve_match {
            replica
                .overlay
                .search
                .active_match_pin
                .and_then(|id| replica.vt.terminal().resolve_screen_anchor(id))
        } else {
            None
        };
        let (matches, current_idx) = {
            let term = replica.vt.terminal();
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
            let mut pin = replica.overlay.search.active_match_pin;
            replica.pin_or_update(&mut pin, m.start);
            replica.overlay.search.active_match_pin = pin;
        } else {
            replica.clear_search_match_pin();
        }
        replica.overlay.search.matches = matches;
        replica.overlay.search.current_idx = current_idx;
        replica.overlay.search.compiled_key = Some(key);
        if !preserve_match {
            self.scroll_search_match_into_view();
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
        let len = replica.overlay.search.matches.len();
        if len == 0 {
            return;
        }
        let next = match replica.overlay.search.current_idx {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        replica.overlay.search.current_idx = Some(next);
        if let Some(start) = replica.overlay.search.matches.get(next).map(|m| m.start) {
            let mut pin = replica.overlay.search.active_match_pin;
            replica.pin_or_update(&mut pin, start);
            replica.overlay.search.active_match_pin = pin;
        }
        self.scroll_search_match_into_view();
        self.mark_dirty();
    }

    fn scroll_search_match_into_view(&mut self) {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        let Some(idx) = replica.overlay.search.current_idx else {
            return;
        };
        let Some(m) = replica.overlay.search.matches.get(idx) else {
            return;
        };
        let sb = replica.vt.terminal().scrollbar();
        let top = sb.offset as u32;
        let len = (sb.len as u32).max(1);
        if m.start.1 < top {
            let _ = replica.vt.terminal_mut().scroll_viewport_row(m.start.1 as usize);
            let _ = replica.sync_viewport_scroll_from_vt();
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
            replica.render_dirty = true;
        } else if m.end.1 >= top.saturating_add(len) {
            let target = m.end.1.saturating_sub(len - 1);
            let _ = replica.vt.terminal_mut().scroll_viewport_row(target as usize);
            let _ = replica.sync_viewport_scroll_from_vt();
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
            replica.render_dirty = true;
        }
    }

    fn visible_search_highlights(&self) -> Vec<(u16, u16, u16, bool)> {
        if !self.search_bar.visible {
            return Vec::new();
        }
        let Some(tid) = self.viewed_tab_id.as_deref() else {
            return Vec::new();
        };
        let Some(replica) = self.replicas.get(tid) else {
            return Vec::new();
        };
        let search = &replica.overlay.search;
        if search.matches.is_empty() {
            return Vec::new();
        }
        let term = replica.vt.terminal();
        let cols = term.size().0.max(1);
        let sb = term.scrollbar();
        let top = sb.offset as u32;
        let end_excl = top.saturating_add(sb.len as u32);
        let mut out = Vec::new();
        for (idx, m) in search.matches.iter().enumerate() {
            if m.end.1 < top || m.start.1 >= end_excl {
                continue;
            }
            let is_cur = search.current_idx == Some(idx);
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

    pub(crate) fn enter_selection_mode(&mut self) {
        self.unfocus_search_bar();
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return;
        };
        replica.clear_selection_mode(false);
        let _ = replica.vt.terminal_mut().clear_selection();
        let term = replica.vt.terminal();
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
        let is_alt_screen = replica.vt.terminal().is_alt_screen();
        let cursor_pin = replica.vt.terminal_mut().track_screen_anchor(cursor);
        let viewport_pin = replica.vt.terminal_mut().track_screen_anchor((0, top));
        replica.overlay.selection_mode = Some(ReplicaSelectionMode {
            cursor,
            anchor: None,
            granularity: SelectionModeGranularity::None,
            is_alt_screen,
            cursor_pin,
            anchor_pin: None,
            viewport_pin,
        });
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
        let max_row = replica.vt.terminal().total_rows().saturating_sub(1) as u32;
        let row = target.1.min(max_row);
        let col = replica.vt.terminal().clamp_screen_col(target.0, row);
        let next_cursor = (col, row);
        if extend {
            if sm.anchor.is_none() {
                sm.anchor = Some(sm.cursor);
                replica.pin_or_update(&mut sm.anchor_pin, sm.cursor);
            }
        } else if sm.granularity == SelectionModeGranularity::None {
            sm.anchor = None;
            if let Some(ap) = sm.anchor_pin.take() {
                replica.vt.terminal_mut().untrack_anchor(ap);
            }
            let _ = replica.vt.terminal_mut().clear_selection();
        }
        sm.cursor = next_cursor;
        replica.pin_or_update(&mut sm.cursor_pin, next_cursor);
        if let Some(anchor) = sm.anchor {
            match sm.granularity {
                SelectionModeGranularity::Line => {
                    let _ = replica
                        .vt
                        .terminal_mut()
                        .set_line_selection_screen(anchor.1, next_cursor.1);
                }
                SelectionModeGranularity::Char | SelectionModeGranularity::None => {
                    let _ = replica
                        .vt
                        .terminal_mut()
                        .set_selection_screen(anchor, next_cursor);
                }
            }
        }
        // Scroll minimally ONLY if virtual cursor moved offscreen, then re-pin viewport anchor.
        let sb = replica.vt.terminal().scrollbar();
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
            let _ = replica.vt.terminal_mut().scroll_viewport_row(t as usize);
            let _ = replica.sync_viewport_scroll_from_vt();
            replica.pin_or_update(&mut sm.viewport_pin, (0, t));
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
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
        if sm.granularity == gran {
            sm.granularity = SelectionModeGranularity::None;
            sm.anchor = None;
            if let Some(ap) = sm.anchor_pin.take() {
                replica.vt.terminal_mut().untrack_anchor(ap);
            }
            let _ = replica.vt.terminal_mut().clear_selection();
        } else {
            sm.granularity = gran;
            let anchor = sm.anchor.unwrap_or(sm.cursor);
            sm.anchor = Some(anchor);
            replica.pin_or_update(&mut sm.anchor_pin, anchor);
            match gran {
                SelectionModeGranularity::Line => {
                    let _ = replica
                        .vt
                        .terminal_mut()
                        .set_line_selection_screen(anchor.1, sm.cursor.1);
                }
                SelectionModeGranularity::Char => {
                    let _ = replica
                        .vt
                        .terminal_mut()
                        .set_selection_screen(anchor, sm.cursor);
                }
                SelectionModeGranularity::None => {}
            }
        }
        replica.overlay.selection_mode = Some(sm);
        replica.render_dirty = true;
        self.mark_dirty();
    }

    pub fn viewed_tab_scroll_offset(&self) -> usize {
        self.viewed_tab_id
            .as_deref()
            .and_then(|tid| self.replicas.get(tid))
            .map(|r| r.viewport_scroll_offset)
            .unwrap_or(0)
    }

    pub fn scroll_to_top(&mut self) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        let max_scroll = replica.vt.terminal().scrollback_rows();
        if max_scroll == 0 || replica.viewport_scroll_offset >= max_scroll {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_top();
        let _ = replica.sync_viewport_scroll_from_vt();
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        if replica.viewport_scroll_offset == 0 {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_bottom();
        let _ = replica.sync_viewport_scroll_from_vt();
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
    }

    /// Applies the result of an explicit local `ReloadConfig` action and displays the 2-second toast.
    pub fn apply_reload_config_result(
        &mut self,
        result: Result<Config, String>,
        now: Instant,
    ) -> ViewEffects {
        let resolved = result.and_then(|cfg| {
            let theme = dorat_core::theme::try_resolve_theme_spec(
                &cfg.theme,
                self.dark_appearance,
                &self.extra_theme_dirs,
            )?;
            let available = list_available_themes(&self.extra_theme_dirs);
            Ok((cfg, theme, available))
        });
        self.apply_reload_config_resolved(resolved, now)
    }

    /// Applies pre-resolved config/theme reload data (computed off the `view` mutex) and shows the 2-second toast.
    pub(crate) fn apply_reload_config_resolved(
        &mut self,
        result: Result<(Config, GhosttyTheme, Vec<String>), String>,
        now: Instant,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        match result {
            Ok((new_cfg, new_theme, new_available)) => {
                let old_lang = self.local_config.language;
                let old_kb = self.local_config.keybindings.clone();
                let did_change =
                    self.reload_local_config_with_resolved(new_cfg.clone(), new_theme, new_available);
                if did_change {
                    eff.actions.push(ClientAction::ConfigChanged(new_cfg.clone()));
                    if new_cfg.language != old_lang || new_cfg.keybindings != old_kb {
                        eff.actions.push(ClientAction::RebuildNativeMenus);
                    }
                }
                let updated_lang = self.resolved_language();
                self.reload_toast = Some(ReloadToast {
                    message: t(updated_lang, StrKey::ToastConfigReloaded).to_string(),
                    is_error: false,
                    deadline: now + Duration::from_secs(2),
                });
            }
            Err(detail) => {
                self.reload_toast = Some(ReloadToast {
                    message: tf(
                        lang,
                        StrKey::ToastConfigReloadFailed,
                        &[("detail", detail.as_str())],
                    ),
                    is_error: true,
                    deadline: now + Duration::from_secs(2),
                });
            }
        }
        self.mark_dirty();
        eff.actions.push(ClientAction::Redraw);
        eff
    }

    /// Scrolls the active viewport by `delta_lines` (negative = up into scrollback, positive = down).
    /// Returns `true` and bumps `dirty_gen` ONLY if the viewport scroll offset actually changed.
    pub fn on_scroll(&mut self, delta_lines: isize) -> bool {
        if delta_lines == 0 {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.as_deref() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(tab_id) else {
            return false;
        };
        let cleared_smooth = replica.clear_smooth_scroll();
        let _ = replica.sync_viewport_scroll_from_vt();
        let max_scroll = replica.vt.terminal().scrollback_rows();
        if max_scroll == 0 {
            replica.viewport_scroll_offset = 0;
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let old_offset = replica.viewport_scroll_offset.min(max_scroll);
        let new_offset = if delta_lines < 0 {
            old_offset
                .saturating_add(delta_lines.unsigned_abs())
                .min(max_scroll)
        } else {
            old_offset.saturating_sub(delta_lines as usize)
        };
        if new_offset == old_offset {
            if cleared_smooth {
                self.mark_dirty();
                return true;
            }
            return false;
        }
        let _ = replica.vt.terminal_mut().scroll_viewport_delta(delta_lines);
        let _ = replica.sync_viewport_scroll_from_vt();
        if replica.selecting_drag
            && let Some(cell) = self.last_mouse_cell
            && replica
                .vt
                .terminal_mut()
                .update_selection_drag_viewport_with_granularity(
                    cell,
                    false,
                    replica.selection_granularity,
                )
                .unwrap_or(false)
        {
            replica.selection_gesture_changed = true;
        }
        replica.viewport_gen = replica.viewport_gen.saturating_add(1);
        replica.render_dirty = true;
        replica.local_echo.reset_to_probing();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.left_click_tracker.reset();
        self.mark_dirty();
        true
    }

    /// Applies a sub-row physical-pixel scroll delta (`delta_px > 0` scrolls up into scrollback,
    /// shifting content downward to reveal `overscan_above`; `delta_px < 0` scrolls down toward
    /// the bottom, revealing `overscan_below`). Returns `true` and bumps `dirty_gen` only when
    /// integer rows stepped or sub-row offset crossed `SMOOTH_SCROLL_DIRTY_THRESHOLD_PX` (0.25px).
    pub fn on_scroll_px(&mut self, delta_px: f32, cell_h_px: f32) -> bool {
        if !delta_px.is_finite() || !cell_h_px.is_finite() || cell_h_px <= 0.0 || delta_px == 0.0 {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let Some(replica) = self.replicas.get_mut(&tab_id) else {
            return false;
        };
        if !self.local_config.smooth_scroll
            || replica.vt.terminal().is_alt_screen()
            || replica.vt.terminal().is_mouse_tracking_enabled()
        {
            replica.viewport_scroll_offset = 0;
            if replica.clear_smooth_scroll() {
                self.mark_dirty();
                return true;
            }
            return false;
        }

        let mut sb = replica.vt.terminal().scrollbar();
        let max_scroll = sb.total.saturating_sub(sb.len) as usize;
        if max_scroll == 0 {
            replica.viewport_scroll_offset = 0;
            if replica.clear_smooth_scroll() {
                self.mark_dirty();
                return true;
            }
            return false;
        }

        replica.viewport_scroll_offset = max_scroll.saturating_sub(sb.offset as usize);
        let mut offset = replica.scroll_offset_px + delta_px;
        let mut scrolled_rows = false;

        while offset >= cell_h_px {
            if sb.at_top() || replica.viewport_scroll_offset >= max_scroll {
                offset = 0.0;
                break;
            }
            let _ = replica.vt.terminal_mut().scroll_viewport_delta(-1);
            offset -= cell_h_px;
            scrolled_rows = true;
            sb = replica.vt.terminal().scrollbar();
            let cur_max = sb.total.saturating_sub(sb.len) as usize;
            replica.viewport_scroll_offset = cur_max.saturating_sub(sb.offset as usize);
        }
        while offset <= -cell_h_px {
            if sb.at_bottom() || replica.viewport_scroll_offset == 0 {
                offset = 0.0;
                break;
            }
            let _ = replica.vt.terminal_mut().scroll_viewport_delta(1);
            offset += cell_h_px;
            scrolled_rows = true;
            sb = replica.vt.terminal().scrollbar();
            let cur_max = sb.total.saturating_sub(sb.len) as usize;
            replica.viewport_scroll_offset = cur_max.saturating_sub(sb.offset as usize);
        }

        // Hard boundary clamp: never overscroll past top or bottom of scrollback.
        let cur_max = sb.total.saturating_sub(sb.len) as usize;
        if offset > 0.0 && (sb.at_top() || replica.viewport_scroll_offset >= cur_max) {
            offset = 0.0;
        }
        if offset < 0.0 && (sb.at_bottom() || replica.viewport_scroll_offset == 0) {
            offset = 0.0;
        }
        if offset == 0.0 {
            offset = 0.0;
        }
        replica.scroll_offset_px = offset;
        replica.smooth_scroll_cell_h_px = cell_h_px;

        let crossed_threshold =
            (offset - replica.scroll_offset_rendered_px).abs() >= SMOOTH_SCROLL_DIRTY_THRESHOLD_PX
                || (offset == 0.0 && replica.scroll_offset_rendered_px != 0.0);

        if scrolled_rows {
            if replica.selecting_drag
                && let Some(cell) = self.last_mouse_cell
                && replica
                    .vt
                    .terminal_mut()
                    .update_selection_drag_viewport_with_granularity(
                        cell,
                        false,
                        replica.selection_granularity,
                    )
                    .unwrap_or(false)
            {
                replica.selection_gesture_changed = true;
            }
            replica.viewport_gen = replica.viewport_gen.saturating_add(1);
            replica.render_dirty = true;
            replica.local_echo.reset_to_probing();
            self.hovered_url = None;
            self.hovered_url_clickable = false;
            self.url_mouse_down = None;
            self.left_click_tracker.reset();
        }

        if scrolled_rows || crossed_threshold {
            replica.scroll_offset_rendered_px = offset;
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    /// Snaps residual sub-half-pixel float drift onto an exact integer row boundary once a
    /// discrete mouse-wheel smooth-scroll impulse finishes easing, preventing the viewport from
    /// resting permanently near `±cell_h_px`.
    fn finalize_smooth_wheel_boundary_snap(&mut self, tab_id: &str, cell_h_px: f32) -> bool {
        enum WheelSnap {
            None,
            Zero,
            Step(f32),
        }
        let action = {
            let Some(replica) = self.replicas.get_mut(tab_id) else {
                return false;
            };
            if replica.smooth_scroll_target_rem_px.abs() >= 0.01 {
                return false;
            }
            let off = replica.scroll_offset_px;
            if off == 0.0 {
                WheelSnap::None
            } else if off > 0.0 && (cell_h_px - off) <= 0.5 {
                WheelSnap::Step(cell_h_px - off)
            } else if off < 0.0 && (cell_h_px + off) <= 0.5 {
                WheelSnap::Step(-(cell_h_px + off))
            } else if off.abs() <= 0.5 {
                replica.scroll_offset_px = 0.0;
                replica.scroll_offset_rendered_px = 0.0;
                WheelSnap::Zero
            } else {
                WheelSnap::None
            }
        };
        match action {
            WheelSnap::None => false,
            WheelSnap::Zero => {
                self.mark_dirty();
                true
            }
            WheelSnap::Step(delta) => {
                let stepped = self.on_scroll_px(delta, cell_h_px);
                let zeroed = if let Some(replica) = self.replicas.get_mut(tab_id)
                    && replica.scroll_offset_px != 0.0
                    && replica.scroll_offset_px.abs() <= 0.5
                {
                    replica.scroll_offset_px = 0.0;
                    replica.scroll_offset_rendered_px = 0.0;
                    true
                } else {
                    false
                };
                if zeroed {
                    self.mark_dirty();
                }
                stepped || zeroed
            }
        }
    }

    /// Queues a discrete mouse-wheel scroll impulse (`delta_px > 0` up, `< 0` down) to be
    /// smoothly eased out across frames via [`Self::tick_smooth_scroll_at`].
    pub fn on_scroll_wheel_smooth(
        &mut self,
        delta_px: f32,
        cell_h_px: f32,
        now: Instant,
    ) -> bool {
        if !self.local_config.smooth_scroll
            || !delta_px.is_finite()
            || !cell_h_px.is_finite()
            || cell_h_px <= 0.0
            || delta_px == 0.0
            || self.is_active_mouse_or_alt_screen()
        {
            return false;
        }
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let (initial_step, finished) = {
            let Some(replica) = self.replicas.get_mut(&tab_id) else {
                return false;
            };
            if replica.vt.terminal().scrollback_rows() == 0 {
                replica.clear_smooth_scroll();
                return false;
            }
            let max_backlog = cell_h_px * 30.0;
            let total = (replica.smooth_scroll_target_rem_px + delta_px)
                .clamp(-max_backlog, max_backlog);
            let raw_step = if total.abs() <= 0.5 {
                total
            } else {
                total * 0.25
            };
            let (step, rem) = if (total - raw_step).abs() < 0.5 {
                (total, 0.0)
            } else {
                (raw_step, total - raw_step)
            };
            replica.smooth_scroll_cell_h_px = cell_h_px;
            if rem == 0.0 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
            } else {
                replica.smooth_scroll_target_rem_px = rem;
                replica.smooth_scroll_last_tick = Some(now);
            }
            (step, rem == 0.0)
        };
        let mut changed = self.on_scroll_px(initial_step, cell_h_px);
        if finished && self.finalize_smooth_wheel_boundary_snap(&tab_id, cell_h_px) {
            changed = true;
        }
        if !changed
            && let Some(replica) = self.replicas.get_mut(&tab_id)
            && replica.scroll_offset_px == 0.0
        {
            // At a hard boundary: do not keep spinning the easing timer.
            replica.smooth_scroll_target_rem_px = 0.0;
            replica.smooth_scroll_last_tick = None;
        }
        changed
    }

    /// Idempotently advances any active discrete-wheel smooth-scroll easing against `now`.
    /// Safe to invoke at both `make_render_key_at` and `prepare_scene_at` with the same `now`.
    pub fn tick_smooth_scroll_at(&mut self, now: Instant) -> bool {
        let Some(tab_id) = self.viewed_tab_id.clone() else {
            return false;
        };
        let step_info = {
            let Some(replica) = self.replicas.get_mut(&tab_id) else {
                return false;
            };
            if !self.local_config.smooth_scroll
                || replica.vt.terminal().is_alt_screen()
                || replica.vt.terminal().is_mouse_tracking_enabled()
            {
                let cleared = replica.clear_smooth_scroll();
                if cleared {
                    self.mark_dirty();
                }
                return cleared;
            }
            let rem = replica.smooth_scroll_target_rem_px;
            if rem.abs() < 0.01 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
                return false;
            }
            let Some(last_tick) = replica.smooth_scroll_last_tick else {
                replica.smooth_scroll_last_tick = Some(now);
                return false;
            };
            let dt_ms = now.saturating_duration_since(last_tick).as_secs_f32() * 1000.0;
            if dt_ms <= 0.0 {
                return false;
            }
            replica.smooth_scroll_last_tick = Some(now);
            let frac = 1.0 - (-dt_ms / SMOOTH_SCROLL_EASE_HALF_LIFE_MS).exp();
            let raw_step = if rem.abs() <= 0.5 {
                rem
            } else {
                rem * frac.clamp(0.12, 1.0)
            };
            let (step, next_rem) = if (rem - raw_step).abs() < 0.5 {
                (rem, 0.0)
            } else {
                (raw_step, rem - raw_step)
            };
            if next_rem == 0.0 {
                replica.smooth_scroll_target_rem_px = 0.0;
                replica.smooth_scroll_last_tick = None;
            } else {
                replica.smooth_scroll_target_rem_px = next_rem;
            }
            Some((step, replica.smooth_scroll_cell_h_px.max(1.0), next_rem == 0.0))
        };

        let Some((step, cell_h_px, finished)) = step_info else {
            return false;
        };
        let mut changed = self.on_scroll_px(step, cell_h_px);
        if finished && self.finalize_smooth_wheel_boundary_snap(&tab_id, cell_h_px) {
            changed = true;
        }
        if !changed
            && let Some(replica) = self.replicas.get_mut(&tab_id)
            && replica.scroll_offset_px == 0.0
        {
            replica.smooth_scroll_target_rem_px = 0.0;
            replica.smooth_scroll_last_tick = None;
        }
        changed
    }

    /// Updates local dark/light appearance, re-applies local theme defaults to all live replicas,
    /// and notifies local server via `SetAppearance` (remote appearance stays strictly local per 4A).
    pub fn set_appearance(&mut self, dark: bool) -> Vec<WireFrame> {
        self.dark_appearance = dark;
        self.reapply_local_theme();

        let mut outbound = Vec::new();
        if !self.is_remote
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetAppearance { dark })
        {
            outbound.push(frame);
        }
        outbound
    }

    fn sync_ui_font_metrics_from_config(&mut self, old_ui_font_size: f32) {
        self.metrics =
            TopBarMetrics::for_ui_font_size(self.local_config.ui_font_size, self.is_macos);
        let size_changed = (self.local_config.ui_font_size - old_ui_font_size).abs() > 0.005;
        if size_changed
            || self.ui_metrics_measured_for_size != Some(self.local_config.ui_font_size)
        {
            let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
            if size_changed && old_ui_font_size > 0.0 {
                let ratio = self.local_config.ui_font_size / old_ui_font_size;
                self.ui_font_metrics = Arc::new(self.ui_font_metrics.scaled(ratio));
                self.ui_cell_w = self.ui_font_metrics.cell_w;
                self.ui_cell_h = self.ui_font_metrics.cell_h;
            } else {
                self.ui_cell_w = ui.char_w;
                self.ui_cell_h = ui.cell_h;
                self.ui_font_metrics = Arc::new(UiFontMetrics::fallback(ui.char_w, ui.cell_h));
            }
            if size_changed {
                self.ui_metrics_measured_for_size = None;
            }
        }
    }

    /// Returns the effective configuration for Settings UI and runtime inspection:
    /// in local mode this is `local_config`; in remote mode A-class host-authoritative
    /// fields come from `remote_host_config` (and local `ssh_hosts` are never leaked).
    pub fn effective_config(&self) -> Config {
        let mut cfg = self.local_config.clone();
        if self.is_remote {
            if let Some(ref remote) = self.remote_host_config {
                remote.apply_to_config(&mut cfg);
            } else {
                cfg.ssh_hosts.clear();
            }
        }
        cfg
    }

    /// Returns the SSH quick-connect list for the active server (never exposing local SSH
    /// entries while connected to a remote server).
    pub fn effective_ssh_hosts(&self) -> &[SshHostConfig] {
        if self.is_remote {
            self.remote_host_config
                .as_ref()
                .map(|r| r.ssh_hosts.as_slice())
                .unwrap_or(&[])
        } else {
            &self.local_config.ssh_hosts
        }
    }

    /// Returns the history directory path label for the active server.
    pub fn effective_history_dir_display(&self) -> &str {
        if self.is_remote {
            self.remote_host_config
                .as_ref()
                .and_then(|r| r.history_dir_display.as_deref())
                .unwrap_or("")
        } else {
            &self.history_dir_display
        }
    }

    /// Applies an authoritative host config snapshot received from a remote server.
    pub fn apply_remote_host_config(&mut self, cfg: RemoteHostConfig) {
        let prev_agent = self
            .remote_host_config
            .as_ref()
            .map(|r| r.notifications.agent_policy);
        let prev_task = self
            .remote_host_config
            .as_ref()
            .map(|r| r.notifications.task_policy);
        let next_agent = cfg.notifications.agent_policy;
        let next_task = cfg.notifications.task_policy;

        self.remote_host_config = Some(cfg);
        let effective = self.effective_config();
        let new_eff_sb = effective_scrollback_max_bytes(&effective);
        self.scrollback_max_bytes = new_eff_sb;
        for replica in self.replicas.values_mut() {
            let _ = replica
                .vt
                .terminal_mut()
                .set_scrollback_max_bytes(new_eff_sb);
        }

        let mut withdrawn = Vec::new();
        if next_agent == NotificationPolicy::Off && prev_agent != Some(NotificationPolicy::Off) {
            self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
        }
        if next_task == NotificationPolicy::Off && prev_task != Some(NotificationPolicy::Off) {
            self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
        }
        self.pending_actions.extend(withdrawn);

        let lang = self.resolved_language();
        let ssh_len = effective.ssh_hosts.len();
        if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut() {
            if fields.focused.is_none() {
                let prev_edit = fields.editing_ssh_index;
                let prev_title = fields.ssh_host_title.clone();
                let prev_cmd = fields.ssh_host_command.clone();
                **fields = SettingsFields::from_config_localized(&effective, lang);
                if prev_edit.is_some_and(|idx| idx < ssh_len) {
                    fields.editing_ssh_index = prev_edit;
                    fields.ssh_host_title = prev_title;
                    fields.ssh_host_command = prev_cmd;
                }
            } else if fields.editing_ssh_index.is_some_and(|idx| idx >= ssh_len) {
                fields.reset_ssh_form(lang);
            }
        }

        self.clamp_ssh_popover_state();
        self.mark_dirty();
    }

    /// Optimistically applies validated A-class remote patches in memory before the server
    /// echoes `ServerControl::HostConfigChanged`.
    pub fn apply_remote_host_config_patches(&mut self, patches: &[ValidatedHostConfigPatch]) {
        if patches.is_empty() {
            return;
        }
        let mut next = self.remote_host_config.clone().unwrap_or_else(|| {
            RemoteHostConfig {
                shell: None,
                scrollback_max_bytes: self.scrollback_max_bytes,
                high_output_threshold_bytes_per_sec: self
                    .local_config
                    .high_output_threshold_bytes_per_sec,
                history: dorat_core::config::HistoryConfig::default(),
                notifications: dorat_core::config::NotificationsConfig::default(),
                tasks: dorat_core::config::TaskDetectionConfig::default(),
                ssh_hosts: Vec::new(),
                history_dir_display: None,
            }
        });
        for patch in patches {
            next.apply_patch(patch);
        }
        self.apply_remote_host_config(next);
    }

    /// Updates local configuration, synchronizes effective replica scrollback bytes,
    /// and re-applies resolved local theme to all live replicas.
    pub fn update_local_config(&mut self, config: Config) {
        let old_ui_font_size = self.local_config.ui_font_size;
        let old_blink = self.local_config.cursor_blink;
        self.local_config = config;
        self.sync_ui_font_metrics_from_config(old_ui_font_size);
        if !self.is_remote {
            self.scrollback_max_bytes = effective_scrollback_max_bytes(&self.local_config);
        }
        if self.local_config.cursor_blink != old_blink {
            self.cursor_blink_epoch = Instant::now();
        }
        if !self.is_remote {
            let mut withdrawn = Vec::new();
            if self.local_config.notifications.agent_policy == NotificationPolicy::Off {
                self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
            }
            if self.local_config.notifications.task_policy == NotificationPolicy::Off {
                self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
            }
            self.pending_actions.extend(withdrawn);
        }
        let cfg_snapshot = self.local_config.clone();
        let sb_bytes = self.scrollback_max_bytes;
        let local_echo_enabled = cfg_snapshot.remote.local_echo;
        for replica in self.replicas.values_mut() {
            let _ = replica
                .vt
                .terminal_mut()
                .set_scrollback_max_bytes(sb_bytes);
            sync_replica_cursor_and_overscan(replica, &cfg_snapshot);
            if !local_echo_enabled {
                replica.local_echo.reset_to_probing();
            }
        }
        self.clamp_ssh_popover_state();
        self.reapply_local_theme();
    }

    /// Hot-reloads local configuration and external themes, updating replica
    /// `scrollback_max_bytes` via `effective_scrollback_max_bytes`, and returning `true`
    /// iff configuration, resolved theme, or available themes actually changed.
    pub fn reload_local_config(&mut self, config: Config) -> bool {
        let new_theme = resolve_theme_spec(
            &config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        let new_available = list_available_themes(&self.extra_theme_dirs);
        self.reload_local_config_with_resolved(config, new_theme, new_available)
    }

    fn reload_local_config_with_resolved(
        &mut self,
        config: Config,
        new_theme: GhosttyTheme,
        new_available: Vec<String>,
    ) -> bool {
        let old_cfg = self.local_config.clone();
        let old_ui_font_size = old_cfg.ui_font_size;
        let old_theme = self.resolved_theme.clone();
        let old_available = self.available_themes.clone();
        let old_lang = old_cfg.resolved_language();
        self.local_config = config;
        let new_eff_sb = effective_scrollback_max_bytes(&self.local_config);
        let changed = self.local_config != old_cfg
            || new_theme != old_theme
            || new_available != old_available;
        if changed {
            self.sync_ui_font_metrics_from_config(old_ui_font_size);
            if !self.is_remote {
                self.scrollback_max_bytes = new_eff_sb;
            }
            if self.local_config.cursor_blink != old_cfg.cursor_blink {
                self.cursor_blink_epoch = Instant::now();
            }
            if !self.is_remote {
                let mut withdrawn = Vec::new();
                if self.local_config.notifications.agent_policy == NotificationPolicy::Off {
                    self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
                }
                if self.local_config.notifications.task_policy == NotificationPolicy::Off {
                    self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
                }
                self.pending_actions.extend(withdrawn);
            }
            self.resolved_theme = new_theme;
            self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
            self.available_themes = new_available;
            let vt_colors = self.vt_theme_colors();
            let cfg_snapshot = self.local_config.clone();
            let sb_bytes = self.scrollback_max_bytes;
            let local_echo_enabled = cfg_snapshot.remote.local_echo;
            for replica in self.replicas.values_mut() {
                {
                    let term = replica.vt.terminal_mut();
                    let _ = term.set_scrollback_max_bytes(sb_bytes);
                    let _ = term.apply_default_theme(&vt_colors);
                }
                sync_replica_cursor_and_overscan(replica, &cfg_snapshot);
                if !local_echo_enabled {
                    replica.local_echo.reset_to_probing();
                }
            }
            let new_lang = self.local_config.resolved_language();
            let effective_cfg = self.effective_config();
            let ssh_len = effective_cfg.ssh_hosts.len();
            if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut() {
                if fields.focused.is_none() {
                    let prev_edit = fields.editing_ssh_index;
                    let prev_title = fields.ssh_host_title.clone();
                    let prev_cmd = fields.ssh_host_command.clone();
                    **fields = SettingsFields::from_config_localized(&effective_cfg, new_lang);
                    if prev_edit.is_some_and(|idx| idx < ssh_len) {
                        fields.editing_ssh_index = prev_edit;
                        fields.ssh_host_title = prev_title;
                        fields.ssh_host_command = prev_cmd;
                    }
                } else {
                    if new_lang != old_lang {
                        fields.refresh_placeholders(new_lang);
                    }
                    if fields.editing_ssh_index.is_some_and(|idx| idx >= ssh_len) {
                        fields.reset_ssh_form(new_lang);
                    }
                }
            }
            self.clamp_ssh_popover_state();
            self.mark_config_dirty();
        }
        changed
    }

    /// Temporarily previews a theme specification (used by `ThemeBrowser`) without mutating
    /// `local_config` or writing to disk.
    pub fn preview_theme_spec(&mut self, spec: &str) {
        self.resolved_theme =
            resolve_theme_spec(spec, self.dark_appearance, &self.extra_theme_dirs);
        self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
        let vt_colors = self.vt_theme_colors();
        for replica in self.replicas.values_mut() {
            let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
            replica.render_dirty = true;
        }
        self.mark_dirty();
    }

    /// Restores `resolved_theme` & live replicas back to `self.local_config.theme`.
    pub fn restore_local_theme(&mut self) {
        self.reapply_local_theme();
    }

    pub(crate) fn is_capturing_text_input(&self) -> bool {
        self.overlays.inline_tab_rename().is_some()
            || self.overlays.modal().focused_text_field().is_some()
            || self.is_search_bar_focused()
    }

    pub(crate) fn is_capturing_input_modal(&self) -> bool {
        self.overlays.inline_tab_rename().is_some()
            || self.overlays.modal().is_open()
            || self.overlays.context_menu().is_some()
    }

    /// True whenever foreground UI modes (modals, context menu, inline rename, focused
    /// Search Bar, or Selection Mode) block raw PTY key/text/attachment input.
    pub(crate) fn is_blocking_terminal_input(&self) -> bool {
        self.is_capturing_input_modal()
            || self.is_search_bar_focused()
            || self.is_selection_mode_active()
    }

    pub(crate) fn is_recording_shortcut(&self) -> bool {
        self.overlays.modal().is_recording_shortcut()
    }

    pub fn is_command_palette_open(&self) -> bool {
        matches!(*self.overlays.modal(), ActiveModal::CommandPalette { .. })
    }

    fn is_remote_status_visible(&self) -> bool {
        matches!(
            *self.overlays.modal(),
            ActiveModal::Settings {
                category: SettingsCategory::Remote,
                ..
            }
        ) || self.overlays.popover() == PopoverKind::Settings
    }

    /// Returns `true` ONLY when a local client currently has `Settings -> Remote` open
    /// and the Cloudflare Quick Tunnel is `Connected`, enabling demand-only 3s RTT polling.
    pub fn needs_remote_rtt_poll(&self) -> bool {
        !self.is_remote
            && matches!(
                *self.overlays.modal(),
                ActiveModal::Settings {
                    category: SettingsCategory::Remote,
                    ..
                }
            )
            && matches!(self.remote_tunnel, RemoteTunnelState::Connected { .. })
    }

    /// Unifies modal transitions so overriding or dismissing an open `ThemeBrowser` or
    /// `FontBrowser` always rolls back live preview state before activating `next`.
    pub(crate) fn replace_active_modal(&mut self, next: ActiveModal, eff: &mut ViewEffects) {
        if next.is_open() {
            self.unfocus_search_bar();
        }
        let prev = self.overlays.replace_modal(next);
        match prev {
            ActiveModal::ThemeBrowser { original_theme, .. } => {
                if self.local_config.theme == original_theme {
                    self.restore_local_theme();
                } else {
                    self.preview_theme_spec(&original_theme);
                }
            }
            ActiveModal::FontBrowser { target, .. } => match target {
                FontBrowserTarget::Terminal => {
                    self.font_preview = None;
                    eff.actions.push(ClientAction::SetFontPreview(None));
                }
                FontBrowserTarget::Ui => {
                    self.ui_font_preview = None;
                    eff.actions.push(ClientAction::SetUiFontPreview(None));
                }
            },
            _ => {}
        }
        self.mark_dirty();
    }

    pub(crate) fn open_settings(&mut self) -> ViewEffects {
        if matches!(
            *self.overlays.modal(),
            ActiveModal::RemoteConnecting { .. }
                | ActiveModal::RemoteConnectFailed { .. }
                | ActiveModal::RemoteServerStopped { .. }
                | ActiveModal::RemoteLogin { .. }
        ) {
            return ViewEffects::default();
        }
        self.open_settings_category(SettingsCategory::Appearance)
    }

    pub(crate) fn open_settings_category(&mut self, category: SettingsCategory) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.pending_stop_server_confirm = false;
        let effective_cfg = self.effective_config();
        self.replace_active_modal(
            ActiveModal::Settings {
                category,
                scroll_y: 0.0,
                recording_action: None,
                pending_conflict: None,
                fields: Box::new(SettingsFields::from_config_localized(
                    &effective_cfg,
                    lang,
                )),
                confirm_clear_history: false,
                confirm_stop_server: false,
                save_feedback: None,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_theme_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        let swatches = build_theme_swatches(&self.available_themes, &self.extra_theme_dirs);
        let original = self.local_config.theme.clone();
        self.replace_active_modal(
            ActiveModal::ThemeBrowser {
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalThemesSearchPlaceholder)),
                search_focused: false,
                filter: ThemeFilter::All,
                show_more: false,
                scroll_y: 0.0,
                original_theme: original.clone(),
                preview_theme: original,
                swatches,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_font_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.available_fonts =
            order_available_fonts(std::mem::take(&mut self.available_fonts), &self.local_config.font_family);
        let original = self.local_config.font_family.clone();
        self.replace_active_modal(
            ActiveModal::FontBrowser {
                target: FontBrowserTarget::Terminal,
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalFontsSearchPlaceholder)),
                search_focused: false,
                scroll_y: 0.0,
                available_fonts: self.available_fonts.clone(),
                original_font: original.clone(),
                preview_font: original,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_ui_font_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        let modal_fonts = if self.available_all_fonts.is_empty() {
            default_font_list(&self.local_config.ui_font_family)
        } else {
            self.available_all_fonts = order_available_fonts(
                std::mem::take(&mut self.available_all_fonts),
                &self.local_config.ui_font_family,
            );
            self.available_all_fonts.clone()
        };
        let original = self.local_config.ui_font_family.clone();
        self.replace_active_modal(
            ActiveModal::FontBrowser {
                target: FontBrowserTarget::Ui,
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalUiFontsSearchPlaceholder)),
                search_focused: false,
                scroll_y: 0.0,
                available_fonts: modal_fonts,
                original_font: original.clone(),
                preview_font: original,
            },
            &mut eff,
        );
        eff
    }

    pub fn set_available_fonts(&mut self, fonts: Vec<String>) {
        let ordered = order_available_fonts(fonts, &self.local_config.font_family);
        self.available_fonts = ordered.clone();
        if let ActiveModal::FontBrowser {
            target: FontBrowserTarget::Terminal,
            available_fonts,
            ..
        } = self.overlays.modal_mut()
        {
            *available_fonts = ordered;
            self.mark_dirty();
        }
    }

    pub fn set_available_all_fonts(&mut self, fonts: Vec<String>) {
        let ordered = order_available_fonts(fonts, &self.local_config.ui_font_family);
        self.available_all_fonts = ordered.clone();
        if let ActiveModal::FontBrowser {
            target: FontBrowserTarget::Ui,
            available_fonts,
            ..
        } = self.overlays.modal_mut()
        {
            *available_fonts = ordered;
            self.mark_dirty();
        }
    }

    /// Records measured logical UI font metrics (`ui_cell_w`, `ui_cell_h` in pt) from the GPU
    /// UI font atlas, bumping `dirty_gen` and returning `true` when they meaningfully changed.
    pub fn set_ui_font_metrics(&mut self, ui_cell_w: f32, ui_cell_h: f32) -> bool {
        if !ui_cell_w.is_finite()
            || !ui_cell_h.is_finite()
            || ui_cell_w <= 0.0
            || ui_cell_h <= 0.0
        {
            return false;
        }
        self.set_ui_font_metrics_table(UiFontMetrics::fallback(ui_cell_w, ui_cell_h))
    }

    /// Records the full measured per-character logical advance table for the active UI font,
    /// bumping `dirty_gen` and returning `true` whenever metrics or advance table hash changed.
    pub fn set_ui_font_metrics_table(&mut self, metrics: UiFontMetrics) -> bool {
        if !metrics.cell_w.is_finite()
            || !metrics.cell_h.is_finite()
            || metrics.cell_w <= 0.0
            || metrics.cell_h <= 0.0
        {
            return false;
        }
        let changed = (self.ui_cell_w - metrics.cell_w).abs() > 0.005
            || (self.ui_cell_h - metrics.cell_h).abs() > 0.005
            || self.ui_font_metrics.metrics_hash() != metrics.metrics_hash();
        self.ui_cell_w = metrics.cell_w;
        self.ui_cell_h = metrics.cell_h;
        self.ui_font_metrics = Arc::new(metrics);
        self.ui_metrics_measured_for_size = Some(self.local_config.ui_font_size);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    pub(crate) fn open_workspace_rename(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let current_name = self
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .and_then(|w| w.name.as_deref())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let mut field = TextFieldState::new(current_name)
            .with_placeholder(t(lang, StrKey::ModalRenameWorkspacePlaceholder));
        field.select_all();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.icon_picker_workspace = None;
        self.pending_delete_workspace = None;
        self.replace_active_modal(
            ActiveModal::WorkspaceRename {
                workspace_id,
                field,
            },
            &mut eff,
        );
        eff
    }

    /// Checks `ws.tab_ids.is_empty()`: non-empty opens `Notice`; empty opens `ConfirmDeleteWorkspace`.
    pub(crate) fn open_delete_workspace_prompt(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id).cloned() else {
            return eff;
        };
        let ws_name = ws
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| t(lang, StrKey::CommonUnnamed))
            .to_string();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.icon_picker_workspace = None;
        self.pending_delete_workspace = None;

        let next = if !ws.tab_ids.is_empty() {
            let count_str = ws.tab_ids.len().to_string();
            ActiveModal::Notice {
                title: t(lang, StrKey::ModalCannotDeleteWorkspaceTitle).to_string(),
                message: tf(
                    lang,
                    StrKey::ModalCannotDeleteWorkspaceBody,
                    &[("name", ws_name.as_str()), ("count", count_str.as_str())],
                ),
            }
        } else {
            ActiveModal::ConfirmDeleteWorkspace {
                workspace_id,
                workspace_name: ws_name,
            }
        };
        self.replace_active_modal(next, &mut eff);
        eff
    }

    /// Opens the 5-second quit confirmation dialog for local sessions (defaulting to keeping
    /// the background server running). Remote sessions quit immediately without prompting
    /// and never stop the remote server.
    pub(crate) fn open_quit_confirm_at(&mut self, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if self.is_remote {
            if matches!(
                *self.overlays.modal(),
                ActiveModal::RemoteConnecting { .. }
                    | ActiveModal::RemoteConnectFailed { .. }
                    | ActiveModal::RemoteServerStopped { .. }
                    | ActiveModal::RemoteLogin { .. }
            ) {
                self.replace_active_modal(ActiveModal::None, &mut eff);
            }
            self.clear_pending_remember_choice();
            self.clear_remote_login_draft();
            eff.actions.push(ClientAction::QuitGuiOnly);
            return eff;
        }
        if matches!(*self.overlays.modal(), ActiveModal::ConfirmQuit { .. }) {
            return eff;
        }
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.replace_active_modal(
            ActiveModal::ConfirmQuit {
                deadline: now + Duration::from_secs(5),
                remaining_secs: 5,
            },
            &mut eff,
        );
        eff
    }

    /// Advances active modal timers (5-second quit countdown) and `+` long-press threshold
    /// against `now`. Idempotent when called multiple times at the same `now`.
    pub fn tick_modal_timers_at(&mut self, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if let ActiveModal::ConfirmQuit {
            deadline,
            remaining_secs,
        } = self.overlays.modal_mut()
        {
            let rem = confirm_quit_remaining_secs(*deadline, now);
            if rem == 0 {
                self.replace_active_modal(ActiveModal::None, &mut eff);
                eff.actions.push(ClientAction::QuitGuiOnly);
            } else if rem != *remaining_secs {
                *remaining_secs = rem;
                self.mark_dirty();
            }
        }
        if let Some(press) = &mut self.new_tab_press
            && !press.triggered_long_press
            && now >= press.deadline
        {
            press.triggered_long_press = true;
            self.open_ssh_popover();
            eff.actions.push(ClientAction::Redraw);
        }
        if let Some(toast) = &self.reload_toast
            && now >= toast.deadline
        {
            self.reload_toast = None;
            self.mark_dirty();
            eff.actions.push(ClientAction::Redraw);
        }
        if let Some(deadline) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .and_then(|r| r.overlay.search.dirty_after)
            && now >= deadline
        {
            self.run_search_now(true);
            eff.actions.push(ClientAction::Redraw);
        }
        eff
    }

    pub(crate) fn open_quit_stop_server_confirm(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.replace_active_modal(ActiveModal::ConfirmQuitStopServer, &mut eff);
        eff
    }

    pub fn record_pending_new_tab(&mut self, ws_id: &str) {
        if let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) {
            let existing: HashSet<TabId> = ws.tab_ids.iter().cloned().collect();
            self.pending_new_tab = Some((ws_id.to_string(), existing));
        } else {
            self.pending_new_tab = None;
        }
    }

    pub fn open_tab_context_menu(&mut self, tab_id: &str, x: f32, y: f32) -> bool {
        if self.overlays.modal().is_open() {
            return false;
        }
        let Some(tab) = self.tabs.get(tab_id) else {
            return false;
        };
        let source_ws_id = tab.workspace_id.clone();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_inline_rename();
        self.unfocus_search_bar();
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.pending_stop_server_confirm = false;
        self.new_tab_press = None;
        self.hovered_target = None;
        self.overlays.open_context_menu(ContextMenuState::tab(
            x,
            y,
            tab_id.to_string(),
            source_ws_id,
        ));
        self.mark_dirty();
        true
    }

    pub fn begin_inline_tab_rename(&mut self, tab_id: &str) -> bool {
        let Some(tab) = self.tabs.get(tab_id) else {
            return false;
        };
        let lang = self.resolved_language();
        let initial = tab.display_title().to_string();
        let mut field = TextFieldState::new(initial)
            .with_placeholder(t(lang, StrKey::ModalTabTitlePlaceholder));
        field.select_all();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        self.unfocus_search_bar();
        self.exit_selection_mode(false);
        self.overlays.open_inline_rename(InlineTabRename {
            tab_id: tab_id.to_string(),
            field,
        });
        self.mark_dirty();
        true
    }

    /// Wipes all remote workspaces, tabs, VT replicas, and local-echo state, parks the remote
    /// transport, and opens [`ActiveModal::RemoteServerStopped`].
    pub fn handle_remote_stopped(
        &mut self,
        reason: RemoteStopReason,
        effects: &mut ViewEffects,
    ) {
        if self.switching_to_local {
            return;
        }
        self.connected = false;
        self.client_id = None;
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.workspaces.clear();
        self.tabs.clear();
        self.tab_sizes.clear();
        self.viewed_workspace_id = None;
        self.viewed_tab_id = None;
        self.replicas.clear();
        self.background_lru.clear();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.pending_new_tab = None;
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.pending_stop_server_confirm = false;
        self.new_tab_press = None;
        self.closed_tab_count = 0;
        self.clear_pending_attachments();
        self.withdraw_all_notification_slots(&mut effects.actions);
        self.clear_url_hover_into(&mut effects.actions);
        self.clear_pending_remember_choice();
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;

        let lang = self.resolved_language();
        let host_display = self
            .remote_host_label
            .clone()
            .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
        self.last_remote_stop = Some((host_display.clone(), reason));
        self.replace_active_modal(
            ActiveModal::RemoteServerStopped {
                host_display,
                reason,
            },
            effects,
        );
        effects.actions.push(ClientAction::ParkRemoteTransport);
        effects.actions.push(ClientAction::Redraw);
    }

    /// Updates the in-flight remote connection stage (`Dialing`, `Authenticating`, `Syncing`,
    /// `StartingLocal`). Stale remote updates are ignored once `[Switch to Local]` starts.
    pub fn set_remote_connect_stage(&mut self, stage: RemoteConnectStage) {
        if self.switching_to_local && stage != RemoteConnectStage::StartingLocal {
            return;
        }
        let pct = stage.default_progress_pct();
        let is_remote = self.is_remote;
        let init_done = self.initial_remote_login_completed;
        match self.overlays.modal_mut() {
            ActiveModal::RemoteConnecting {
                stage: cur_stage,
                progress_pct,
                ..
            } => {
                if *cur_stage != stage || *progress_pct != pct {
                    *cur_stage = stage;
                    *progress_pct = pct;
                    self.mark_dirty();
                }
            }
            ActiveModal::None
                if (is_remote && !init_done)
                    || stage == RemoteConnectStage::StartingLocal =>
            {
                let lang = self.resolved_language();
                let host_display = if stage == RemoteConnectStage::StartingLocal {
                    t(lang, StrKey::CommonLocalServer).to_string()
                } else {
                    self.remote_host_label
                        .clone()
                        .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string())
                };
                let _ = self.overlays.replace_modal(ActiveModal::RemoteConnecting {
                    host_display,
                    stage,
                    progress_pct: pct,
                });
                self.mark_dirty();
            }
            _ => {}
        }
    }

    /// Transitions an initial remote connect failure into [`ActiveModal::RemoteConnectFailed`],
    /// leaving `remote_login.enc` untouched. Ignored if `[Switch to Local]` is already underway.
    pub fn set_remote_connect_failed(
        &mut self,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        if self.switching_to_local {
            return;
        }
        self.apply_remote_connect_failed(None, summary, detail, retryable);
    }

    /// Displays an explicit connection/startup failure (e.g., when local server startup fails
    /// after clicking `[Switch to Local]`), clearing `switching_to_local`.
    pub fn set_explicit_connect_failed(
        &mut self,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        let was_switching_to_local = std::mem::replace(&mut self.switching_to_local, false);
        let host_override = was_switching_to_local
            .then(|| t(self.resolved_language(), StrKey::CommonLocalServer).to_string());
        self.apply_remote_connect_failed(host_override, summary, detail, retryable);
    }

    fn apply_remote_connect_failed(
        &mut self,
        host_override: Option<String>,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        self.clear_pending_remember_choice();
        let lang = self.resolved_language();
        let host_display = host_override.unwrap_or_else(|| {
            self.remote_host_label
                .clone()
                .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string())
        });
        let can_edit_url = self.allow_edit_url_on_fail;
        let return_to = self.remote_login_return_on_fail;
        self.last_remote_connect_failed = Some((
            host_display.clone(),
            summary.clone(),
            detail.clone(),
            retryable,
            can_edit_url,
            return_to,
        ));
        let mut eff = ViewEffects::default();
        self.replace_active_modal(
            ActiveModal::RemoteConnectFailed {
                host_display,
                summary,
                detail,
                retryable,
                can_edit_url,
                return_to,
            },
            &mut eff,
        );
    }

    /// Restores [`ActiveModal::RemoteConnectFailed`] when cancelling `RemoteLogin` entered via `[Edit URL]`.
    pub fn restore_remote_connect_failed(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let (host_display, summary, detail, retryable, can_edit_url, return_to) =
            self.last_remote_connect_failed.clone().unwrap_or_else(|| {
                (
                    self.remote_host_label
                        .clone()
                        .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string()),
                    t(lang, StrKey::RemoteConnectFailedTitle).to_string(),
                    String::new(),
                    true,
                    self.allow_edit_url_on_fail,
                    self.remote_login_return_on_fail,
                )
            });
        self.replace_active_modal(
            ActiveModal::RemoteConnectFailed {
                host_display,
                summary,
                detail,
                retryable,
                can_edit_url,
                return_to,
            },
            &mut eff,
        );
        eff
    }

    /// Begins switching from remote mode (or a failed remote login) to the local server.
    /// Guards against racing stale remote errors while the GUI boots the local server.
    pub fn begin_switch_to_local(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.switching_to_local = true;
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;
        self.last_remote_stop = None;
        self.last_remote_connect_failed = None;
        self.clear_pending_remember_choice();
        self.clear_remote_login_draft();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        let lang = self.resolved_language();
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display: t(lang, StrKey::CommonLocalServer).to_string(),
                stage: RemoteConnectStage::StartingLocal,
                progress_pct: RemoteConnectStage::StartingLocal.default_progress_pct(),
            },
            &mut eff,
        );
        eff.actions.push(ClientAction::Redraw);
        eff
    }

    /// Resets session state for connecting to the local server after `[Switch to Local]` or
    /// `[Logout from Remote Host]`.
    pub fn reset_for_local_fallback(&mut self) {
        self.client_kind = ClientKind::LocalDesktop;
        self.is_remote = false;
        self.remote_host_label = None;
        self.initial_remote_login_completed = true;
        self.switching_to_local = false;
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;
        self.last_remote_stop = None;
        self.last_remote_connect_failed = None;
        self.clear_pending_remember_choice();
        self.clear_remote_login_draft();
        self.clear_session_transport_state();
        let lang = self.resolved_language();
        if !matches!(
            *self.overlays.modal(),
            ActiveModal::RemoteConnecting {
                stage: RemoteConnectStage::StartingLocal,
                ..
            }
        ) {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(
                ActiveModal::RemoteConnecting {
                    host_display: t(lang, StrKey::CommonLocalServer).to_string(),
                    stage: RemoteConnectStage::StartingLocal,
                    progress_pct: RemoteConnectStage::StartingLocal.default_progress_pct(),
                },
                &mut eff,
            );
        }
        self.mark_dirty();
    }

    /// Resets session state for connecting to a remote host from local mode or after a stop.
    pub fn reset_for_remote_switch(&mut self, host_display: String) {
        self.client_kind = ClientKind::RemoteDesktop;
        self.is_remote = true;
        self.remote_host_label = Some(host_display.clone());
        self.initial_remote_login_completed = false;
        self.switching_to_local = false;
        self.clear_session_transport_state();
        let mut eff = ViewEffects::default();
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        self.mark_dirty();
    }

    fn clear_session_transport_state(&mut self) {
        self.connected = false;
        self.connection_gen = self.connection_gen.wrapping_add(1).max(1);
        self.client_id = None;
        self.server_version = None;
        self.server_pid = None;
        self.server_os = None;
        self.max_attachment_bytes = None;
        self.closed_tab_count = 0;
        self.last_server_pid = None;
        self.last_server_instance_id = None;
        self.first_snapshot_applied = false;
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.workspaces.clear();
        self.tabs.clear();
        self.tab_sizes.clear();
        self.viewed_workspace_id = None;
        self.viewed_tab_id = None;
        self.replicas.clear();
        self.background_lru.clear();
        self.remote_listening = None;
        self.remote_host_config = None;
        self.remote_tunnel = RemoteTunnelState::Disabled;
        self.remote_tunnel_logs.clear();
        self.connected_clients = 0;
        self.version_skew_notice = false;
        self.vt_build_mismatch = false;
        self.conpty_fallback = false;
        self.status_message = None;
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;
        self.pending_stop_server_confirm = false;
        self.new_tab_press = None;
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        self.clear_pending_attachments();
        let mut withdrawn = Vec::new();
        self.withdraw_all_notification_slots(&mut withdrawn);
        self.pending_actions.extend(withdrawn);
    }

    /// Opens [`ActiveModal::RemoteLogin`], pre-filling either the active failed-login draft
    /// (when `prefill_draft == true`) or the encrypted remembered URL from `remote_login.enc`.
    pub(crate) fn open_remote_login(
        &mut self,
        return_to: RemoteLoginReturn,
        prefill_draft: bool,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.pending_delete_workspace = None;
        self.icon_picker_workspace = None;

        let (initial_text, remember) = if prefill_draft
            && let Some((draft, rem)) = self.last_remote_login_draft.clone()
        {
            (draft, rem)
        } else {
            eff.runtime_ops
                .push(crate::view_input::RuntimeOp::LoadRememberedRemoteUrl);
            (String::new(), true)
        };

        let url_field = TextFieldState::new(initial_text)
            .with_mask_after_marker("#token=")
            .with_placeholder(t(lang, StrKey::RemoteLoginUrlPlaceholder));
        self.replace_active_modal(
            ActiveModal::RemoteLogin {
                url_field,
                remember,
                error_message: None,
                return_to,
            },
            &mut eff,
        );
        eff
    }

    /// Records the user's in-app remote login submission and opens [`ActiveModal::RemoteConnecting`].
    /// `remote_login.enc` is NOT mutated until the first remote `StateSnapshot` succeeds.
    pub fn set_pending_remote_login(
        &mut self,
        raw_url: String,
        remember: bool,
        return_to: RemoteLoginReturn,
        host_display: String,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.clear_remote_login_draft();
        self.clear_pending_remember_choice();
        self.last_remote_login_draft = Some((raw_url.clone(), remember));
        self.pending_remember_choice = Some((remember.then_some(raw_url), remember));
        self.allow_edit_url_on_fail = true;
        self.remote_login_return_on_fail = Some(return_to);
        self.switching_to_local = false;
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        eff
    }

    /// Restores [`ActiveModal::RemoteServerStopped`] when cancelling `RemoteLogin` entered from it.
    pub fn restore_remote_server_stopped(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let (host_display, reason) = self.last_remote_stop.clone().unwrap_or_else(|| {
            (
                self.remote_host_label
                    .clone()
                    .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string()),
                RemoteStopReason::HostStopped,
            )
        });
        self.replace_active_modal(
            ActiveModal::RemoteServerStopped {
                host_display,
                reason,
            },
            &mut eff,
        );
        eff
    }

    /// Resets the modal back to `RemoteConnecting` when clicking `[Retry]` on a retryable failure.
    pub fn begin_remote_retry(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.switching_to_local = false;
        if self.pending_remember_choice.is_none()
            && let Some((draft, remember)) = self.last_remote_login_draft.clone()
        {
            self.pending_remember_choice = Some((remember.then_some(draft), remember));
        }
        let lang = self.resolved_language();
        let host_display = self
            .remote_host_label
            .clone()
            .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        eff
    }

    fn commit_pending_remember_choice(&mut self, eff: &mut ViewEffects) {
        let Some((raw_url_opt, remember)) = self.pending_remember_choice.take() else {
            return;
        };
        if remember {
            if let Some(raw_url) = raw_url_opt {
                eff.runtime_ops
                    .push(crate::view_input::RuntimeOp::SaveRememberedRemoteUrl { raw_url });
            }
        } else {
            if let Some(raw_url) = raw_url_opt {
                zeroize_string(raw_url);
            }
            eff.runtime_ops
                .push(crate::view_input::RuntimeOp::ClearRememberedRemoteUrl);
        }
    }

    fn clear_pending_remember_choice(&mut self) {
        if let Some((Some(raw_url), _)) = self.pending_remember_choice.take() {
            zeroize_string(raw_url);
        }
    }

    fn clear_remote_login_draft(&mut self) {
        if let Some((draft, _)) = self.last_remote_login_draft.take() {
            zeroize_string(draft);
        }
    }

    /// Scrolls the active modal's `ScrollPanel` when a modal is open (`delta_y_pt > 0` scrolls down),
    /// or dismisses an open context menu before scroll events can reach the background terminal.
    /// Returns `true` whenever a modal or context menu intercepts the scroll event.
    pub fn handle_modal_scroll(&mut self, x_pt: f32, y_pt: f32, delta_y_pt: f32) -> bool {
        if self.overlays.context_menu().is_some() {
            let (platform, win_w, win_h) = self.chrome_layout_size();
            let sub_scroll = self
                .ensure_chrome_layout(platform, win_w, win_h)
                .context_menu
                .as_ref()
                .and_then(|layout| {
                    let max_s = layout.max_submenu_scroll();
                    if max_s > 0.5 && layout.submenu_rect.is_some_and(|r| r.contains(x_pt, y_pt)) {
                        Some(max_s)
                    } else {
                        None
                    }
                });
            if let Some(max_s) = sub_scroll {
                if delta_y_pt.is_finite()
                    && delta_y_pt != 0.0
                    && let Some(menu) = self.overlays.context_menu_mut()
                {
                    let next = (menu.submenu_scroll_y + delta_y_pt).clamp(0.0, max_s);
                    if (next - menu.submenu_scroll_y).abs() > 0.01 {
                        menu.submenu_scroll_y = next;
                        self.mark_dirty();
                    }
                }
                return true;
            }
            let _ = self.overlays.take_context_menu();
            self.mark_dirty();
            return true;
        }
        if !self.overlays.modal().is_open() {
            if self.overlays.popover() == PopoverKind::SshHosts {
                let (platform, win_w, win_h) = self.chrome_layout_size();
                if let Some(pop) = self
                    .ensure_chrome_layout(platform, win_w, win_h)
                    .popover
                    .as_ref()
                    && pop.rect.contains(x_pt, y_pt)
                {
                    if delta_y_pt.is_finite() && delta_y_pt != 0.0 {
                        let step = if delta_y_pt > 0.0 { 1 } else { -1 };
                        let _ = self.scroll_ssh_popover(step);
                    }
                    return true;
                }
            }
            return false;
        }
        if !delta_y_pt.is_finite() || delta_y_pt == 0.0 {
            return true;
        }

        let (platform, win_w, win_h) = self.chrome_layout_size();
        let Some((max_scroll, in_rect)) = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .modal
            .as_ref()
            .map(|l| (l.max_scroll(), l.modal_rect.contains(x_pt, y_pt)))
        else {
            return true;
        };
        if max_scroll <= 0.0 || !in_rect {
            return true;
        }

        let changed = match self.overlays.modal_mut() {
            ActiveModal::Settings { scroll_y, .. }
            | ActiveModal::CommandPalette { scroll_y, .. }
            | ActiveModal::ThemeBrowser { scroll_y, .. }
            | ActiveModal::FontBrowser { scroll_y, .. }
            | ActiveModal::WorkspaceIconPicker { scroll_y, .. } => {
                let next = (*scroll_y + delta_y_pt).clamp(0.0, max_scroll);
                if (next - *scroll_y).abs() > 0.01 {
                    *scroll_y = next;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if changed {
            self.mark_dirty();
        }
        true
    }

    fn reapply_local_theme(&mut self) {
        self.resolved_theme = resolve_theme_spec(
            &self.local_config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
        self.available_themes = list_available_themes(&self.extra_theme_dirs);
        let vt_colors = self.vt_theme_colors();
        for replica in self.replicas.values_mut() {
            let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
            replica.render_dirty = true;
        }
        self.mark_config_dirty();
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
            ssh_popover_selected_index: self.ssh_popover_selected_index,
            ssh_popover_scroll_offset: self.ssh_popover_scroll_offset,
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
            pending_delete_workspace: self.pending_delete_workspace.clone(),
            icon_picker_workspace: self.icon_picker_workspace.clone(),
            pending_stop_server_confirm: self.pending_stop_server_confirm,
            status_message: self.status_message.clone(),
            search_bar: if self.search_bar.visible {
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
                    field: self.search_bar.field.clone(),
                    focused: self.search_bar.focused,
                    case_sensitive: self.search_bar.case_sensitive,
                    regex_mode: self.search_bar.regex_mode,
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

fn clamped_cell_from_point(x: f32, y: f32, tf: &ViewportTransform) -> Option<(u16, u16)> {
    if !x.is_finite()
        || !y.is_finite()
        || tf.cols == 0
        || tf.rows == 0
        || !tf.scale.is_finite()
        || tf.scale <= 0.0
        || !tf.cell_w.is_finite()
        || !tf.cell_h.is_finite()
        || tf.cell_w <= 0.0
        || tf.cell_h <= 0.0
        || !tf.scaled_w.is_finite()
        || !tf.scaled_h.is_finite()
        || tf.scaled_w <= 0.0
        || tf.scaled_h <= 0.0
    {
        return None;
    }
    let lx = (x as f64 - tf.offset_x as f64).clamp(0.0, (tf.scaled_w as f64 - 0.01).max(0.0));
    let ly = (y as f64 - tf.offset_y as f64).clamp(0.0, (tf.scaled_h as f64 - 0.01).max(0.0));
    let scaled_cell_w = tf.cell_w as f64 * tf.scale as f64;
    let scaled_cell_h = tf.cell_h as f64 * tf.scale as f64;
    let col = ((lx / scaled_cell_w).floor() as u64).min((tf.cols - 1) as u64) as u16;
    let row = ((ly / scaled_cell_h).floor() as u64).min((tf.rows - 1) as u64) as u16;
    Some((col, row))
}

fn zeroize_string(mut s: String) {
    // SAFETY: `s` is owned exclusively and immediately dropped after overwriting its buffer.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    drop(s);
}

fn url_click_allowed(mode: UrlClickMode, is_explicit_underline: bool, mod_held: bool) -> bool {
    match mode {
        UrlClickMode::Direct => true,
        UrlClickMode::Smart => is_explicit_underline || mod_held,
        UrlClickMode::Modifier => mod_held,
    }
}

fn default_font_list(current_font: &str) -> Vec<String> {
    order_available_fonts(
        [
            "Cascadia Mono".to_string(),
            "Consolas".to_string(),
            "Menlo".to_string(),
            "SF Mono".to_string(),
        ],
        current_font,
    )
}
