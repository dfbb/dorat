//! Shared input, command, and deferred-operation vocabulary for `WindowSessionView`.
//!
//! Behavior functions live in `crate::session_view::*`; this module retains the public and
//! crate-internal types plus re-exports of helpers referenced via `crate::view_input::*`.

use std::path::PathBuf;

use dorat_core::config::{Config, ConfigPatch};
use dorat_core::i18n::StrKey;
use dorat_core::keybindings::{KeyCode, KeyMods};
use dorat_core::protocol::ValidatedHostConfigPatch;
use dorat_core::workspace::{TabId, WorkspaceId};
use dorat_vt::{KeyInput, Mods, MouseButton};

use crate::modals::SettingsCategory;

#[allow(unused_imports)]
pub(crate) use crate::session_view::{
    apply_config_patch_in_memory, enqueue_create_tab_from_source, enqueue_reopen_closed_tab,
    set_settings_notice,
};

/// Unified clipboard and OS drag-drop payload extracted off-lock by the OS adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    Files(Vec<PathBuf>),
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// Async attachment payload queued for off-lock disk/upload handling by `ClientRuntime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentPayload {
    DroppedFiles { paths: Vec<PathBuf> },
    PastedImage {
        raw_image_bytes: Vec<u8>,
        filename_hint: String,
    },
    PastedDib { dib_bytes: Vec<u8> },
}

/// Deferred macOS Option-as-Alt candidate resolved inside
/// [`WindowSessionView::handle_key_down_at`].
#[derive(Debug, Clone)]
pub struct MacosOptionMeta {
    pub left: bool,
    pub right: bool,
    pub key_input: KeyInput,
}

/// Input packet for a single-lock [`WindowSessionView::handle_key_down`] dispatch.
#[derive(Debug, Clone)]
pub struct KeyDownInput {
    pub mods: KeyMods,
    pub key: Option<KeyCode>,
    pub is_macos: bool,
    /// Marks events originating from macOS `performKeyEquivalent:` preflight.
    pub is_key_equivalent: bool,
    pub has_marked_text: bool,
    /// Physical Ghostty key code filled by the OS adapter even when `key_input` is `None`.
    pub physical_key: u32,
    /// Optional raw VT key event used to encode unmatched keys (or bare `Ctrl+C` when Copy has
    /// no selection) in the same lock as keybinding/modal evaluation.
    pub key_input: Option<KeyInput>,
    /// Optional macOS Option key candidate gated against `macos_option_as_alt`, text capture,
    /// and open modals before `eff_key` is computed.
    pub option_meta: Option<MacosOptionMeta>,
}

/// Outcome returned to native shells from [`WindowSessionView::handle_key_down`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    Consumed,
    RequestPaste { escaped: bool },
    /// Focused text field or terminal with active IME composition should run OS text input.
    TextInput,
    PassThrough,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerCapture {
    #[default]
    None,
    Capture,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerWindowOp {
    BeginWindowDrag,
    ZoomWindow,
}

/// Deferred native pointer directives executed off-lock by the OS adapter (ADR 0001).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PointerDirective {
    pub capture: PointerCapture,
    pub window_op: Option<PointerWindowOp>,
    pub wake_animation: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct PointerButtonEvent {
    pub x_pt: f32,
    pub y_pt: f32,
    pub button: MouseButton,
    pub mods: Mods,
    pub click_count: u8,
    /// Clipboard readiness sampled by the OS adapter for right-button presses (`None` means not
    /// sampled / cannot paste).
    pub clipboard_has_content: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
pub struct PointerScrollEvent {
    pub x_pt: f32,
    pub y_pt: f32,
    pub mods: Mods,
    pub modal_delta_y_pt: f32,
    pub smooth_delta_px: Option<(f32, bool)>,
    pub discrete_notches_delta: f32,
    pub lines_per_notch: usize,
}

/// Unified command surface shared by OS menus, keybindings, popovers, and context menus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowCommand {
    QuitGui,
    QuitStopServer,
    NewWindow,
    CloseWindow,
    NextWindow,
    MinimizeWindow,
    ToggleFullscreen,
    NewTab {
        source_tab_id: Option<TabId>,
        custom_title: Option<String>,
        initial_command: Option<String>,
    },
    CloseTab(Option<TabId>),
    CloseOtherTabs,
    ReopenClosedTab,
    PrevTab,
    NextTab,
    MoveTabLeft,
    MoveTabRight,
    ToggleSshPopover,
    OpenSettings(Option<SettingsCategory>),
    ToggleWorkspacePopover,
    SelectTab(TabId),
    SelectTabIndex(usize),
    SelectWorkspace(WorkspaceId),
    CreateWorkspace,
    CreateNamedWorkspace(String),
    RenameTab {
        tab_id: TabId,
        custom_title: Option<String>,
    },
    MoveTabToWorkspace {
        tab_id: TabId,
        target_workspace_id: WorkspaceId,
    },
    RenameWorkspace {
        workspace_id: WorkspaceId,
        name: Option<String>,
    },
    FontSizeDecrease,
    FontSizeIncrease,
    FontSizeReset,
    UiFontSizeDecrease,
    UiFontSizeIncrease,
    UiFontSizeReset,
    OpacityDecrease,
    OpacityIncrease,
    ScrollLineUp,
    ScrollLineDown,
    ScrollPageUp,
    ScrollPageDown,
    ScrollToTop,
    ScrollToBottom,
    ClearScrollback,
    SoftResetTerminal,
    ResetTerminal,
    ReloadConfig,
    FitRemotePty,
    ToggleRemoteServer,
    OpenConfigFile,
    StopServer,
    SelectTheme(String),
    PrevTheme,
    NextTheme,
    CopySelection,
    Paste,
    PasteEscaped,
    SelectAll,
    ToggleSelectionMode,
    Find,
    FindNext,
    FindPrevious,
    FindSelection,
    CommandPalette,
}

/// Deferred off-lock runtime operation emitted by `WindowSessionView`.
#[derive(Debug, Clone)]
pub enum RuntimeOp {
    CommitConfig(Box<ConfigCommit>),
    CopyFixedUrl { state_dir: PathBuf },
    LoadRememberedRemoteUrl,
    SaveRememberedRemoteUrl { raw_url: String },
    ClearRememberedRemoteUrl,
    CancelRemote,
    RetryRemote,
    ShutdownServer,
    ReloadConfig,
}

/// Deferred write-then-apply config transaction executed off-lock by `ClientRuntime`.
#[derive(Debug, Clone)]
pub struct ConfigCommit {
    pub(crate) base_config: Config,
    pub(crate) local_patches: Vec<ConfigPatch>,
    pub(crate) remote_patches: Vec<ValidatedHostConfigPatch>,
    pub(crate) post_action: ConfigCommitPostAction,
}

impl ConfigCommit {
    pub(crate) fn base_config(&self) -> &Config {
        &self.base_config
    }

    pub(crate) fn local_patches(&self) -> &[ConfigPatch] {
        &self.local_patches
    }
}

/// Post-commit UI updates applied only when a [`ConfigCommit`] succeeds.
#[derive(Debug, Clone, Default)]
pub enum ConfigCommitPostAction {
    #[default]
    None,
    LanguageChanged,
    SetPasswordFieldAndNotice {
        password: String,
        notice: StrKey,
    },
    Notice(String),
    ResetSshForm {
        notice: Option<String>,
    },
    AdjustSshEditIndexAfterDelete {
        deleted_idx: usize,
        notice: StrKey,
    },
}

/// Outcome of off-lock Fixed Access URL identity load/build for [`WindowSessionView::apply_fixed_url_result`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixedUrlResult {
    Ok(String),
    Err(String),
}

