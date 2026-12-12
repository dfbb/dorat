//! `dorat-client`: Local IPC / native-TLS remote WebSocket transport, background
//! `ClientRuntime`, visible-tab + LRU `WindowSessionView`, shared UI Chrome layout
//! & hit-testing, procedural Box Drawing/Block Elements, and GPU scene builder.

pub mod box_drawing;
pub mod chrome;
pub mod render_scene;
pub mod runtime;
pub mod session_view;
pub mod transport;

pub use box_drawing::{
    BoxRect, MAX_BOX_RECTS, box_drawing_rects, is_box_drawing_or_block, is_powerline,
    is_procedural_glyph,
};
pub use chrome::{
    ChromeButton, ChromeLayout, ChromeViewState, EXIT_BANNER_HEIGHT, EmptyStateLayout,
    ExitBannerLayout, HitTarget, PlatformChrome, PopoverAction, PopoverKind, PopoverLayout, RectF,
    TERMINAL_BOTTOM_PADDING_PT, TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TabChromeItem,
    TopBarMetrics, min_desktop_window_size,
};
pub use render_scene::{GlyphRequest, IconInstance, QuadInstance, SceneFrame, build_scene};
pub use runtime::{ClientAction, ClientError, ClientRuntime, PreparedScene, RenderKey};
pub use session_view::{
    ClientViewError, MAX_BACKGROUND_LRU_REPLICAS, MAX_LIVE_REPLICAS, SYNC_OUTPUT_MAX_HOLD,
    ViewEffects, WindowSessionView,
};
pub use transport::{
    ClientTransport, Endpoint, ReconnectPolicy, TransportError, TransportReceiver, TransportSender,
};
