//! `dorat-client`: Local IPC / native-TLS remote WebSocket transport, background
//! `ClientRuntime`, visible-tab + LRU `WindowSessionView`, shared UI Chrome layout
//! & hit-testing, self-drawn modals & text inputs, on-demand cached URL processor,
//! procedural Box Drawing/Block Elements, and GPU scene builder with hardware-scissored
//! `OverlayLayer`s.

pub mod box_drawing;
pub mod chrome;
pub mod content_processor;
pub mod local_echo;
pub mod modals;
pub mod render_scene;
pub mod runtime;
pub mod session_view;
mod settings_panes;
pub mod text_field;
pub mod transport;
pub mod view_input;

pub use box_drawing::{
    BoxRect, MAX_BOX_RECTS, box_drawing_rects, is_box_drawing_or_block, is_powerline,
    is_procedural_glyph, is_procedural_mask_glyph, rasterize_procedural_mask,
};
pub use chrome::{
    ChromeButton, ChromeLayout, EXIT_BANNER_HEIGHT, EmptyStateLayout,
    ExitBannerLayout, HitTarget, PlatformChrome, PopoverAction, PopoverKind, PopoverLayout, RectF,
    TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TabChromeItem,
    TopBarMetrics, UiMetrics, ViewportGeometry, max_visible_ssh_hosts, min_desktop_window_size,
};
pub use content_processor::{
    CellSpan, ContentAction, ContentMatch, LocalFileContext, LogicalLineCache,
    MAX_LOCAL_FILE_PATH_BYTES, MAX_SEARCH_QUERY_BYTES, MAX_SOFT_WRAP_ROWS, build_search_url,
    is_safe_external_url, is_unc_or_device_path, is_unc_or_device_path_str, match_at,
    match_at_with_context, match_at_with_context_and_exists, parse_file_url_to_local_path,
    percent_encode_rfc3986, resolve_local_file_path, strip_file_location_suffix,
};
pub use local_echo::{
    ACTIVE_IDLE_TTL, EchoMode, LocalEchoState, STALE_PREDICTION_TIMEOUT, SUPPRESS_COOLDOWN,
    classify_printable_grapheme,
};
pub use modals::{
    ActiveModal, ContextMenuAction, ContextMenuItemLayout, ContextMenuKind, ContextMenuLayout,
    ContextMenuState, FontBrowserTarget, InlineTabRename, MinimumContrastPreset, ModalAction,
    ModalButtonVisual, ModalFontRowVisual, ModalIconTileVisual, ModalLabelVisual, ModalLayout,
    ModalProgressBarVisual, ModalSectionCard, ModalSwatchCardVisual,
    ModalTextFieldVisual, RemoteLoginReturn, RemoteStopReason, SettingsCategory, SettingsFieldId,
    SettingsFields, ThemeFilter, ThemeSwatchPreview, build_theme_swatches, clamp_modal_rect,
    filter_command_palette_actions,
};
pub use render_scene::{
    CURSOR_BLINK_HALF_PERIOD_MS, CURSOR_BREATHING_MIN_ALPHA, CURSOR_BREATHING_PERIOD_MS, GlyphKind,
    GlyphRequest, IconAtlasKind, IconInstance, OverlayLayer, QuadInstance,
    STATUS_ANIM_FAST_STEP_MS, STATUS_ANIM_IDLE_STEP_MS, SceneFrame, SceneRenderOpts, SnappedGrid,
    UiFontMetrics, UiTextRun, build_scene, build_scene_with_opts, build_scene_with_status_anim,
    cursor_alpha_at, effective_cursor_step_ms, snap_terminal_grid, status_anim_frame_at_elapsed,
    status_anim_step_ms, tab_status_anim_frame_at_elapsed_scaled, tab_status_anim_step_ms_scaled,
};
pub use runtime::{
    ClientAction, ClientError, ClientRuntime, PreparedScene, REMOTE_INITIAL_CONNECT_TIMEOUT,
    RenderKey, WorkspaceMenuEntry, coalesce_outbound_frames, partition_outbound_for_send,
};
pub use session_view::{
    ClientViewError, MAX_BACKGROUND_LRU_REPLICAS, MAX_LIVE_REPLICAS, NEW_TAB_LONG_PRESS_DELAY,
    NewTabPressState, SMOOTH_SCROLL_DIRTY_THRESHOLD_PX, SYNC_OUTPUT_MAX_HOLD, ViewEffects,
    WindowSessionView,
};
pub use text_field::{TextFieldKeyResult, TextFieldState};
pub use transport::{
    ClientTransport, Endpoint, ReconnectPolicy, RemoteConnectStage, TransportError,
    TransportReceiver, TransportSender,
};
pub use view_input::{
    ClipboardPayload, ConfigCommit, ConfigCommitPostAction, FixedUrlResult, KeyDownInput,
    KeyOutcome, MacosOptionMeta, PointerButtonEvent, PointerCapture, PointerDirective,
    PointerScrollEvent, PointerWindowOp, RuntimeOp, WindowCommand,
};
