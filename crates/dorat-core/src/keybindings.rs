use std::collections::BTreeMap;
use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Functional category grouping for Settings cards and Command Palette metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyActionCategory {
    WindowManagement,
    TabManagement,
    ClipboardAndSelection,
    SearchAndFind,
    ScrollbackNavigation,
    DisplayResetAndPanels,
}

impl KeyActionCategory {
    /// All 6 shortcut categories in canonical UI order.
    pub const ALL: [KeyActionCategory; 6] = [
        Self::WindowManagement,
        Self::TabManagement,
        Self::ClipboardAndSelection,
        Self::SearchAndFind,
        Self::ScrollbackNavigation,
        Self::DisplayResetAndPanels,
    ];

    /// Localization key for this category card's title.
    pub const fn str_key(self) -> crate::i18n::StrKey {
        use crate::i18n::StrKey;
        match self {
            Self::WindowManagement => StrKey::SettingsKeybindingsCatWindow,
            Self::TabManagement => StrKey::SettingsKeybindingsCatTabs,
            Self::ClipboardAndSelection => StrKey::SettingsKeybindingsCatClipboard,
            Self::SearchAndFind => StrKey::SettingsKeybindingsCatSearch,
            Self::ScrollbackNavigation => StrKey::SettingsKeybindingsCatScrollback,
            Self::DisplayResetAndPanels => StrKey::SettingsKeybindingsCatDisplay,
        }
    }

    /// Actions belonging to this category in canonical `KeyActionId::ALL` order.
    pub fn actions(self) -> &'static [KeyActionId] {
        match self {
            Self::WindowManagement => &KeyActionId::ALL[0..7],
            Self::TabManagement => &KeyActionId::ALL[7..24],
            Self::ClipboardAndSelection => &KeyActionId::ALL[24..29],
            Self::SearchAndFind => &KeyActionId::ALL[29..33],
            Self::ScrollbackNavigation => &KeyActionId::ALL[33..39],
            Self::DisplayResetAndPanels => &KeyActionId::ALL[39..50],
        }
    }
}

/// All 50 configurable shortcut actions across macOS and Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyActionId {
    // Window Management (7)
    NewWindow,
    CloseWindow,
    NextWindow,
    MinimizeWindow,
    ToggleFullscreen,
    QuitGui,
    QuitStopServer,
    // Tab Management (17)
    NewTab,
    CloseTab,
    ReopenClosedTab,
    PrevTab,
    NextTab,
    MoveTabLeft,
    MoveTabRight,
    CloseOtherTabs,
    #[serde(rename = "select_tab_1")]
    SelectTab1,
    #[serde(rename = "select_tab_2")]
    SelectTab2,
    #[serde(rename = "select_tab_3")]
    SelectTab3,
    #[serde(rename = "select_tab_4")]
    SelectTab4,
    #[serde(rename = "select_tab_5")]
    SelectTab5,
    #[serde(rename = "select_tab_6")]
    SelectTab6,
    #[serde(rename = "select_tab_7")]
    SelectTab7,
    #[serde(rename = "select_tab_8")]
    SelectTab8,
    #[serde(rename = "select_tab_9")]
    SelectTab9,
    // Clipboard & Selection (5)
    Copy,
    Paste,
    PasteEscaped,
    SelectAll,
    ToggleSelectionMode,
    // Search & Find (4)
    Find,
    FindNext,
    FindPrevious,
    FindSelection,
    // Scrollback Navigation (6)
    ScrollLineUp,
    ScrollLineDown,
    ScrollPageUp,
    ScrollPageDown,
    ScrollToTop,
    ScrollToBottom,
    // Display, Reset & Panels (11)
    FontSizeIncrease,
    FontSizeDecrease,
    FontSizeReset,
    ClearScrollback,
    SoftResetTerminal,
    HardResetTerminal,
    ReloadConfig,
    CommandPalette,
    OpenSettings,
    ToggleWorkspace,
    OpenSshMenu,
}

impl KeyActionId {
    /// All 50 keybinding actions in canonical category / UI / `config.toml` order.
    pub const ALL: [KeyActionId; 50] = [
        // Window Management (7)
        Self::NewWindow,
        Self::CloseWindow,
        Self::NextWindow,
        Self::MinimizeWindow,
        Self::ToggleFullscreen,
        Self::QuitGui,
        Self::QuitStopServer,
        // Tab Management (17)
        Self::NewTab,
        Self::CloseTab,
        Self::ReopenClosedTab,
        Self::PrevTab,
        Self::NextTab,
        Self::MoveTabLeft,
        Self::MoveTabRight,
        Self::CloseOtherTabs,
        Self::SelectTab1,
        Self::SelectTab2,
        Self::SelectTab3,
        Self::SelectTab4,
        Self::SelectTab5,
        Self::SelectTab6,
        Self::SelectTab7,
        Self::SelectTab8,
        Self::SelectTab9,
        // Clipboard & Selection (5)
        Self::Copy,
        Self::Paste,
        Self::PasteEscaped,
        Self::SelectAll,
        Self::ToggleSelectionMode,
        // Search & Find (4)
        Self::Find,
        Self::FindNext,
        Self::FindPrevious,
        Self::FindSelection,
        // Scrollback Navigation (6)
        Self::ScrollLineUp,
        Self::ScrollLineDown,
        Self::ScrollPageUp,
        Self::ScrollPageDown,
        Self::ScrollToTop,
        Self::ScrollToBottom,
        // Display, Reset & Panels (11)
        Self::FontSizeIncrease,
        Self::FontSizeDecrease,
        Self::FontSizeReset,
        Self::ClearScrollback,
        Self::SoftResetTerminal,
        Self::HardResetTerminal,
        Self::ReloadConfig,
        Self::CommandPalette,
        Self::OpenSettings,
        Self::ToggleWorkspace,
        Self::OpenSshMenu,
    ];

    /// Functional category for this action.
    pub const fn category(self) -> KeyActionCategory {
        match self {
            Self::NewWindow
            | Self::CloseWindow
            | Self::NextWindow
            | Self::MinimizeWindow
            | Self::ToggleFullscreen
            | Self::QuitGui
            | Self::QuitStopServer => KeyActionCategory::WindowManagement,
            Self::NewTab
            | Self::CloseTab
            | Self::ReopenClosedTab
            | Self::PrevTab
            | Self::NextTab
            | Self::MoveTabLeft
            | Self::MoveTabRight
            | Self::CloseOtherTabs
            | Self::SelectTab1
            | Self::SelectTab2
            | Self::SelectTab3
            | Self::SelectTab4
            | Self::SelectTab5
            | Self::SelectTab6
            | Self::SelectTab7
            | Self::SelectTab8
            | Self::SelectTab9 => KeyActionCategory::TabManagement,
            Self::Copy
            | Self::Paste
            | Self::PasteEscaped
            | Self::SelectAll
            | Self::ToggleSelectionMode => KeyActionCategory::ClipboardAndSelection,
            Self::Find | Self::FindNext | Self::FindPrevious | Self::FindSelection => {
                KeyActionCategory::SearchAndFind
            }
            Self::ScrollLineUp
            | Self::ScrollLineDown
            | Self::ScrollPageUp
            | Self::ScrollPageDown
            | Self::ScrollToTop
            | Self::ScrollToBottom => KeyActionCategory::ScrollbackNavigation,
            Self::FontSizeIncrease
            | Self::FontSizeDecrease
            | Self::FontSizeReset
            | Self::ClearScrollback
            | Self::SoftResetTerminal
            | Self::HardResetTerminal
            | Self::ReloadConfig
            | Self::CommandPalette
            | Self::OpenSettings
            | Self::ToggleWorkspace
            | Self::OpenSshMenu => KeyActionCategory::DisplayResetAndPanels,
        }
    }

    /// Exact key name under `[keybindings]` in `config.toml`.
    pub const fn toml_key(self) -> &'static str {
        match self {
            Self::NewWindow => "new_window",
            Self::CloseWindow => "close_window",
            Self::NextWindow => "next_window",
            Self::MinimizeWindow => "minimize_window",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::QuitGui => "quit_gui",
            Self::QuitStopServer => "quit_stop_server",
            Self::NewTab => "new_tab",
            Self::CloseTab => "close_tab",
            Self::ReopenClosedTab => "reopen_closed_tab",
            Self::PrevTab => "prev_tab",
            Self::NextTab => "next_tab",
            Self::MoveTabLeft => "move_tab_left",
            Self::MoveTabRight => "move_tab_right",
            Self::CloseOtherTabs => "close_other_tabs",
            Self::SelectTab1 => "select_tab_1",
            Self::SelectTab2 => "select_tab_2",
            Self::SelectTab3 => "select_tab_3",
            Self::SelectTab4 => "select_tab_4",
            Self::SelectTab5 => "select_tab_5",
            Self::SelectTab6 => "select_tab_6",
            Self::SelectTab7 => "select_tab_7",
            Self::SelectTab8 => "select_tab_8",
            Self::SelectTab9 => "select_tab_9",
            Self::Copy => "copy",
            Self::Paste => "paste",
            Self::PasteEscaped => "paste_escaped",
            Self::SelectAll => "select_all",
            Self::ToggleSelectionMode => "toggle_selection_mode",
            Self::Find => "find",
            Self::FindNext => "find_next",
            Self::FindPrevious => "find_previous",
            Self::FindSelection => "find_selection",
            Self::ScrollLineUp => "scroll_line_up",
            Self::ScrollLineDown => "scroll_line_down",
            Self::ScrollPageUp => "scroll_page_up",
            Self::ScrollPageDown => "scroll_page_down",
            Self::ScrollToTop => "scroll_to_top",
            Self::ScrollToBottom => "scroll_to_bottom",
            Self::FontSizeIncrease => "font_size_increase",
            Self::FontSizeDecrease => "font_size_decrease",
            Self::FontSizeReset => "font_size_reset",
            Self::ClearScrollback => "clear_scrollback",
            Self::SoftResetTerminal => "soft_reset_terminal",
            Self::HardResetTerminal => "hard_reset_terminal",
            Self::ReloadConfig => "reload_config",
            Self::CommandPalette => "command_palette",
            Self::OpenSettings => "open_settings",
            Self::ToggleWorkspace => "toggle_workspace",
            Self::OpenSshMenu => "open_ssh_menu",
        }
    }

    /// Parses a `[keybindings]` TOML key into a `KeyActionId`.
    pub fn from_toml_key(key: &str) -> Option<Self> {
        match key {
            "new_window" => Some(Self::NewWindow),
            "close_window" => Some(Self::CloseWindow),
            "next_window" => Some(Self::NextWindow),
            "minimize_window" => Some(Self::MinimizeWindow),
            "toggle_fullscreen" => Some(Self::ToggleFullscreen),
            "quit_gui" => Some(Self::QuitGui),
            "quit_stop_server" => Some(Self::QuitStopServer),
            "new_tab" => Some(Self::NewTab),
            "close_tab" => Some(Self::CloseTab),
            "reopen_closed_tab" => Some(Self::ReopenClosedTab),
            "prev_tab" => Some(Self::PrevTab),
            "next_tab" => Some(Self::NextTab),
            "move_tab_left" => Some(Self::MoveTabLeft),
            "move_tab_right" => Some(Self::MoveTabRight),
            "close_other_tabs" => Some(Self::CloseOtherTabs),
            "select_tab_1" => Some(Self::SelectTab1),
            "select_tab_2" => Some(Self::SelectTab2),
            "select_tab_3" => Some(Self::SelectTab3),
            "select_tab_4" => Some(Self::SelectTab4),
            "select_tab_5" => Some(Self::SelectTab5),
            "select_tab_6" => Some(Self::SelectTab6),
            "select_tab_7" => Some(Self::SelectTab7),
            "select_tab_8" => Some(Self::SelectTab8),
            "select_tab_9" => Some(Self::SelectTab9),
            "copy" => Some(Self::Copy),
            "paste" => Some(Self::Paste),
            "paste_escaped" => Some(Self::PasteEscaped),
            "select_all" => Some(Self::SelectAll),
            "toggle_selection_mode" => Some(Self::ToggleSelectionMode),
            "find" => Some(Self::Find),
            "find_next" => Some(Self::FindNext),
            "find_previous" => Some(Self::FindPrevious),
            "find_selection" => Some(Self::FindSelection),
            "scroll_line_up" => Some(Self::ScrollLineUp),
            "scroll_line_down" => Some(Self::ScrollLineDown),
            "scroll_page_up" => Some(Self::ScrollPageUp),
            "scroll_page_down" => Some(Self::ScrollPageDown),
            "scroll_to_top" => Some(Self::ScrollToTop),
            "scroll_to_bottom" => Some(Self::ScrollToBottom),
            "font_size_increase" => Some(Self::FontSizeIncrease),
            "font_size_decrease" => Some(Self::FontSizeDecrease),
            "font_size_reset" => Some(Self::FontSizeReset),
            "clear_scrollback" => Some(Self::ClearScrollback),
            "soft_reset_terminal" => Some(Self::SoftResetTerminal),
            "hard_reset_terminal" => Some(Self::HardResetTerminal),
            "reload_config" => Some(Self::ReloadConfig),
            "command_palette" => Some(Self::CommandPalette),
            "open_settings" => Some(Self::OpenSettings),
            "toggle_workspace" => Some(Self::ToggleWorkspace),
            "open_ssh_menu" => Some(Self::OpenSshMenu),
            _ => None,
        }
    }

    /// Human-readable English label shown in the Settings UI and reused as Command Palette alias.
    pub const fn label(self) -> &'static str {
        match self {
            Self::NewWindow => "New Window",
            Self::CloseWindow => "Close Window",
            Self::NextWindow => "Next Window",
            Self::MinimizeWindow => "Minimize Window",
            Self::ToggleFullscreen => "Toggle Fullscreen",
            Self::QuitGui => "Quit dorat",
            Self::QuitStopServer => "Quit & Stop Server",
            Self::NewTab => "New Tab",
            Self::CloseTab => "Close Tab",
            Self::ReopenClosedTab => "Reopen Closed Tab",
            Self::PrevTab => "Previous Tab",
            Self::NextTab => "Next Tab",
            Self::MoveTabLeft => "Move Tab Left",
            Self::MoveTabRight => "Move Tab Right",
            Self::CloseOtherTabs => "Close Other Tabs",
            Self::SelectTab1 => "Select Tab 1",
            Self::SelectTab2 => "Select Tab 2",
            Self::SelectTab3 => "Select Tab 3",
            Self::SelectTab4 => "Select Tab 4",
            Self::SelectTab5 => "Select Tab 5",
            Self::SelectTab6 => "Select Tab 6",
            Self::SelectTab7 => "Select Tab 7",
            Self::SelectTab8 => "Select Tab 8",
            Self::SelectTab9 => "Select Tab 9",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::PasteEscaped => "Paste Escaped",
            Self::SelectAll => "Select All",
            Self::ToggleSelectionMode => "Toggle Selection Mode",
            Self::Find => "Find",
            Self::FindNext => "Find Next",
            Self::FindPrevious => "Find Previous",
            Self::FindSelection => "Find Selection",
            Self::ScrollLineUp => "Scroll Line Up",
            Self::ScrollLineDown => "Scroll Line Down",
            Self::ScrollPageUp => "Scroll Page Up",
            Self::ScrollPageDown => "Scroll Page Down",
            Self::ScrollToTop => "Scroll to Top",
            Self::ScrollToBottom => "Scroll to Bottom",
            Self::FontSizeIncrease => "Increase Font Size",
            Self::FontSizeDecrease => "Decrease Font Size",
            Self::FontSizeReset => "Reset Font Size",
            Self::ClearScrollback => "Clear Scrollback",
            Self::SoftResetTerminal => "Soft Reset Terminal",
            Self::HardResetTerminal => "Hard Reset Terminal",
            Self::ReloadConfig => "Reload Config",
            Self::CommandPalette => "Command Palette",
            Self::OpenSettings => "Open Settings",
            Self::ToggleWorkspace => "Toggle Workspaces",
            Self::OpenSshMenu => "SSH Quick Connect",
        }
    }

    /// Localization key for this shortcut action's human-readable label.
    pub const fn str_key(self) -> crate::i18n::StrKey {
        use crate::i18n::StrKey;
        match self {
            Self::NewWindow => StrKey::KeyActionNewWindow,
            Self::CloseWindow => StrKey::KeyActionCloseWindow,
            Self::NextWindow => StrKey::KeyActionNextWindow,
            Self::MinimizeWindow => StrKey::KeyActionMinimizeWindow,
            Self::ToggleFullscreen => StrKey::KeyActionToggleFullscreen,
            Self::QuitGui => StrKey::KeyActionQuitGui,
            Self::QuitStopServer => StrKey::KeyActionQuitStopServer,
            Self::NewTab => StrKey::KeyActionNewTab,
            Self::CloseTab => StrKey::KeyActionCloseTab,
            Self::ReopenClosedTab => StrKey::KeyActionReopenClosedTab,
            Self::PrevTab => StrKey::KeyActionPrevTab,
            Self::NextTab => StrKey::KeyActionNextTab,
            Self::MoveTabLeft => StrKey::KeyActionMoveTabLeft,
            Self::MoveTabRight => StrKey::KeyActionMoveTabRight,
            Self::CloseOtherTabs => StrKey::KeyActionCloseOtherTabs,
            Self::SelectTab1 => StrKey::KeyActionSelectTab1,
            Self::SelectTab2 => StrKey::KeyActionSelectTab2,
            Self::SelectTab3 => StrKey::KeyActionSelectTab3,
            Self::SelectTab4 => StrKey::KeyActionSelectTab4,
            Self::SelectTab5 => StrKey::KeyActionSelectTab5,
            Self::SelectTab6 => StrKey::KeyActionSelectTab6,
            Self::SelectTab7 => StrKey::KeyActionSelectTab7,
            Self::SelectTab8 => StrKey::KeyActionSelectTab8,
            Self::SelectTab9 => StrKey::KeyActionSelectTab9,
            Self::Copy => StrKey::KeyActionCopy,
            Self::Paste => StrKey::KeyActionPaste,
            Self::PasteEscaped => StrKey::KeyActionPasteEscaped,
            Self::SelectAll => StrKey::KeyActionSelectAll,
            Self::ToggleSelectionMode => StrKey::KeyActionToggleSelectionMode,
            Self::Find => StrKey::KeyActionFind,
            Self::FindNext => StrKey::KeyActionFindNext,
            Self::FindPrevious => StrKey::KeyActionFindPrevious,
            Self::FindSelection => StrKey::KeyActionFindSelection,
            Self::ScrollLineUp => StrKey::KeyActionScrollLineUp,
            Self::ScrollLineDown => StrKey::KeyActionScrollLineDown,
            Self::ScrollPageUp => StrKey::KeyActionScrollPageUp,
            Self::ScrollPageDown => StrKey::KeyActionScrollPageDown,
            Self::ScrollToTop => StrKey::KeyActionScrollToTop,
            Self::ScrollToBottom => StrKey::KeyActionScrollToBottom,
            Self::FontSizeIncrease => StrKey::KeyActionFontSizeIncrease,
            Self::FontSizeDecrease => StrKey::KeyActionFontSizeDecrease,
            Self::FontSizeReset => StrKey::KeyActionFontSizeReset,
            Self::ClearScrollback => StrKey::KeyActionClearScrollback,
            Self::SoftResetTerminal => StrKey::KeyActionSoftResetTerminal,
            Self::HardResetTerminal => StrKey::KeyActionHardResetTerminal,
            Self::ReloadConfig => StrKey::KeyActionReloadConfig,
            Self::CommandPalette => StrKey::KeyActionCommandPalette,
            Self::OpenSettings => StrKey::KeyActionOpenSettings,
            Self::ToggleWorkspace => StrKey::KeyActionToggleWorkspace,
            Self::OpenSshMenu => StrKey::KeyActionOpenSshMenu,
        }
    }

    /// Returns 0-based tab index (`0..=8`) if this is `SelectTab1..=SelectTab9`.
    pub const fn tab_index(self) -> Option<usize> {
        match self {
            Self::SelectTab1 => Some(0),
            Self::SelectTab2 => Some(1),
            Self::SelectTab3 => Some(2),
            Self::SelectTab4 => Some(3),
            Self::SelectTab5 => Some(4),
            Self::SelectTab6 => Some(5),
            Self::SelectTab7 => Some(6),
            Self::SelectTab8 => Some(7),
            Self::SelectTab9 => Some(8),
            _ => None,
        }
    }
}

/// Platform-agnostic keyboard modifier flags for shortcut bindings.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct KeyMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl KeyMods {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
    };

    pub const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
        super_key: false,
    };

    pub const ALT: Self = Self {
        ctrl: false,
        alt: true,
        shift: false,
        super_key: false,
    };

    pub const SHIFT: Self = Self {
        ctrl: false,
        alt: false,
        shift: true,
        super_key: false,
    };

    pub const SUPER: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: true,
    };

    pub const fn new(ctrl: bool, alt: bool, shift: bool, super_key: bool) -> Self {
        Self {
            ctrl,
            alt,
            shift,
            super_key,
        }
    }

    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.super_key
    }

    pub const fn any(self) -> bool {
        !self.is_empty()
    }

    /// Converts `GhosttyMods` bitmask (`SHIFT=1<<0`, `CTRL=1<<1`, `ALT=1<<2`, `SUPER=1<<3`).
    pub const fn from_ghostty_bits(bits: u16) -> Self {
        Self {
            shift: (bits & (1 << 0)) != 0,
            ctrl: (bits & (1 << 1)) != 0,
            alt: (bits & (1 << 2)) != 0,
            super_key: (bits & (1 << 3)) != 0,
        }
    }

    /// Converts back to `GhosttyMods` bitmask.
    pub const fn to_ghostty_bits(self) -> u16 {
        let mut bits = 0u16;
        if self.shift {
            bits |= 1 << 0;
        }
        if self.ctrl {
            bits |= 1 << 1;
        }
        if self.alt {
            bits |= 1 << 2;
        }
        if self.super_key {
            bits |= 1 << 3;
        }
        bits
    }
}

/// Platform-agnostic key identifier for shortcut matching and serialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    /// Normalized lowercase ASCII letter (`'a'..='z'`), digit (`'0'..='9'`),
    /// or ASCII punctuation (`','`, `'.'`, `'/'`, `';'`, `'\''`, `'['`, `']'`, `'\\'`, `'-'`, `'='`, ``'`'``, `'+'`).
    Char(char),
    Enter,
    Tab,
    Space,
    Backspace,
    Delete,
    Escape,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Insert,
    F(u8),
    NumpadAdd,
    NumpadSubtract,
    Numpad0,
}

impl KeyCode {
    /// Maps an upstream `GhosttyKey` W3C code (`include/ghostty/vt/key/event.h`) to `KeyCode`.
    pub const fn from_ghostty_key(ghostty_key: i32) -> Option<Self> {
        match ghostty_key {
            1 => Some(Self::Char('`')),
            2 => Some(Self::Char('\\')),
            3 => Some(Self::Char('[')),
            4 => Some(Self::Char(']')),
            5 => Some(Self::Char(',')),
            6..=15 => Some(Self::Char((b'0' + (ghostty_key - 6) as u8) as char)),
            16 => Some(Self::Char('=')),
            20..=45 => Some(Self::Char((b'a' + (ghostty_key - 20) as u8) as char)),
            46 => Some(Self::Char('-')),
            47 => Some(Self::Char('.')),
            48 => Some(Self::Char('\'')),
            49 => Some(Self::Char(';')),
            50 => Some(Self::Char('/')),
            53 => Some(Self::Backspace),
            58 | 97 => Some(Self::Enter),
            63 => Some(Self::Space),
            64 => Some(Self::Tab),
            68 => Some(Self::Delete),
            69 => Some(Self::End),
            71 => Some(Self::Home),
            72 => Some(Self::Insert),
            73 => Some(Self::PageDown),
            74 => Some(Self::PageUp),
            75 => Some(Self::ArrowDown),
            76 => Some(Self::ArrowLeft),
            77 => Some(Self::ArrowRight),
            78 => Some(Self::ArrowUp),
            80 => Some(Self::Numpad0),
            90 => Some(Self::NumpadAdd),
            98 => Some(Self::Char('=')),
            107 => Some(Self::NumpadSubtract),
            120 => Some(Self::Escape),
            121..=144 => Some(Self::F((ghostty_key - 120) as u8)),
            _ => None,
        }
    }

    /// Returns the canonical TOML key token string (e.g. `"Q"`, `"="`, `","`, `"PageUp"`).
    pub fn to_config_token(self) -> String {
        match self {
            Self::Char(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase().to_string(),
            Self::Char(c) => c.to_string(),
            Self::Enter => "Enter".to_string(),
            Self::Tab => "Tab".to_string(),
            Self::Space => "Space".to_string(),
            Self::Backspace => "Backspace".to_string(),
            Self::Delete => "Delete".to_string(),
            Self::Escape => "Escape".to_string(),
            Self::Home => "Home".to_string(),
            Self::End => "End".to_string(),
            Self::PageUp => "PageUp".to_string(),
            Self::PageDown => "PageDown".to_string(),
            Self::ArrowUp => "Up".to_string(),
            Self::ArrowDown => "Down".to_string(),
            Self::ArrowLeft => "Left".to_string(),
            Self::ArrowRight => "Right".to_string(),
            Self::Insert => "Insert".to_string(),
            Self::F(n) => format!("F{n}"),
            Self::NumpadAdd => "NumpadAdd".to_string(),
            Self::NumpadSubtract => "NumpadSubtract".to_string(),
            Self::Numpad0 => "Numpad0".to_string(),
        }
    }

    /// Returns a macOS `NSMenuItem` keyEquivalent string when representable.
    pub fn macos_key_equivalent(self) -> Option<String> {
        match self {
            Self::Char(c) => Some(c.to_ascii_lowercase().to_string()),
            Self::Enter => Some("\r".to_string()),
            Self::Tab => Some("\t".to_string()),
            Self::Space => Some(" ".to_string()),
            Self::Backspace => Some("\u{0008}".to_string()),
            Self::Delete => Some("\u{F728}".to_string()),
            Self::Escape => Some("\u{001B}".to_string()),
            Self::Home => Some("\u{F729}".to_string()),
            Self::End => Some("\u{F72B}".to_string()),
            Self::PageUp => Some("\u{F72C}".to_string()),
            Self::PageDown => Some("\u{F72D}".to_string()),
            Self::ArrowUp => Some("\u{F700}".to_string()),
            Self::ArrowDown => Some("\u{F701}".to_string()),
            Self::ArrowLeft => Some("\u{F702}".to_string()),
            Self::ArrowRight => Some("\u{F703}".to_string()),
            Self::NumpadAdd => Some("+".to_string()),
            Self::NumpadSubtract => Some("-".to_string()),
            Self::Numpad0 => Some("0".to_string()),
            Self::F(n) if (1..=24).contains(&n) => {
                char::from_u32(0xF704 + u32::from(n - 1)).map(|c| c.to_string())
            }
            _ => None,
        }
    }

    fn parse_token(token: &str) -> Result<Self, String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Err("empty key token".to_string());
        }

        let mut chars = trimmed.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            if c.is_ascii_alphabetic() {
                return Ok(Self::Char(c.to_ascii_lowercase()));
            }
            if c.is_ascii_digit() || matches!(c, ',' | '.' | '/' | ';' | '\'' | '[' | ']' | '\\' | '-' | '=' | '`' | '+') {
                return Ok(Self::Char(c));
            }
            return Err(format!("unsupported key '{trimmed}'"));
        }

        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "comma" => Ok(Self::Char(',')),
            "period" | "dot" => Ok(Self::Char('.')),
            "slash" => Ok(Self::Char('/')),
            "semicolon" => Ok(Self::Char(';')),
            "quote" | "apostrophe" => Ok(Self::Char('\'')),
            "bracketleft" | "bracket_left" | "leftbracket" => Ok(Self::Char('[')),
            "bracketright" | "bracket_right" | "rightbracket" => Ok(Self::Char(']')),
            "backslash" => Ok(Self::Char('\\')),
            "minus" => Ok(Self::Char('-')),
            "equal" | "equals" => Ok(Self::Char('=')),
            "plus" => Ok(Self::Char('+')),
            "backquote" | "grave" => Ok(Self::Char('`')),
            "enter" | "return" => Ok(Self::Enter),
            "tab" => Ok(Self::Tab),
            "space" => Ok(Self::Space),
            "backspace" => Ok(Self::Backspace),
            "delete" | "del" => Ok(Self::Delete),
            "escape" | "esc" => Ok(Self::Escape),
            "home" => Ok(Self::Home),
            "end" => Ok(Self::End),
            "pageup" | "page_up" | "pgup" => Ok(Self::PageUp),
            "pagedown" | "page_down" | "pgdn" => Ok(Self::PageDown),
            "up" | "arrowup" | "arrow_up" => Ok(Self::ArrowUp),
            "down" | "arrowdown" | "arrow_down" => Ok(Self::ArrowDown),
            "left" | "arrowleft" | "arrow_left" => Ok(Self::ArrowLeft),
            "right" | "arrowright" | "arrow_right" => Ok(Self::ArrowRight),
            "insert" | "ins" => Ok(Self::Insert),
            "numpadadd" | "numpad_add" | "numpad+" => Ok(Self::NumpadAdd),
            "numpadsubtract" | "numpad_subtract" | "numpad-" => Ok(Self::NumpadSubtract),
            "numpad0" | "numpad_0" => Ok(Self::Numpad0),
            _ => {
                if let Some(rest) = lower.strip_prefix('f')
                    && let Ok(n) = rest.parse::<u8>()
                    && (1..=24).contains(&n)
                {
                    return Ok(Self::F(n));
                }
                Err(format!("unknown key '{trimmed}'"))
            }
        }
    }

    const fn canonical_equiv(self) -> Self {
        match self {
            Self::NumpadAdd | Self::Char('+') => Self::Char('='),
            Self::NumpadSubtract => Self::Char('-'),
            Self::Numpad0 => Self::Char('0'),
            other => other,
        }
    }
}

/// A parsed keyboard shortcut chord (`mods + key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct KeyBinding {
    pub mods: KeyMods,
    pub key: KeyCode,
}

impl KeyBinding {
    pub const fn new(mods: KeyMods, key: KeyCode) -> Self {
        Self { mods, key }
    }

    /// Parses a shortcut string such as `"Cmd+Shift+O"`, `"Ctrl+,"`, `"Cmd++"`, `"Shift+PageUp"`.
    ///
    /// - Empty or whitespace-only strings return `Ok(None)` (explicitly unbound).
    /// - Unknown modifiers, unknown keys, or modifier-only strings return `Err(message)`.
    pub fn parse(s: &str) -> Result<Option<KeyBinding>, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let tokens = split_binding_tokens(trimmed)?;
        let (key_token, mod_tokens) = tokens
            .split_last()
            .ok_or_else(|| "empty keybinding".to_string())?;

        let mut mods = KeyMods::NONE;
        for mod_tok in mod_tokens {
            apply_modifier_token(&mut mods, mod_tok)?;
        }

        // Guard against modifier-only bindings like `"Cmd"` or `"Ctrl+Shift"`.
        if is_modifier_token(key_token) {
            return Err(format!("missing key after modifier '{key_token}'"));
        }

        let key = KeyCode::parse_token(key_token)?;
        Ok(Some(KeyBinding { mods, key }))
    }

    /// Formats the binding into canonical `config.toml` representation (e.g. `"Cmd+Shift+O"`).
    pub fn to_config_string(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.mods.super_key {
            parts.push("Cmd".to_string());
        }
        if self.mods.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.mods.alt {
            parts.push("Alt".to_string());
        }
        if self.mods.shift {
            parts.push("Shift".to_string());
        }
        parts.push(self.key.to_config_token());
        parts.join("+")
    }

    /// Formats the binding for UI display (macOS symbols `⌃⌥⇧⌘` vs Windows/Linux `Ctrl+Alt+Shift+`).
    pub fn format_display(&self, is_macos: bool) -> String {
        let key_str = self.key.to_config_token();
        if is_macos {
            let mut out = String::new();
            if self.mods.ctrl {
                out.push('⌃');
            }
            if self.mods.alt {
                out.push('⌥');
            }
            if self.mods.shift {
                out.push('⇧');
            }
            if self.mods.super_key {
                out.push('⌘');
            }
            out.push_str(&key_str);
            out
        } else {
            let mut parts: Vec<String> = Vec::with_capacity(5);
            if self.mods.ctrl {
                parts.push("Ctrl".to_string());
            }
            if self.mods.alt {
                parts.push("Alt".to_string());
            }
            if self.mods.shift {
                parts.push("Shift".to_string());
            }
            if self.mods.super_key {
                parts.push("Win".to_string());
            }
            parts.push(key_str);
            parts.join("+")
        }
    }

    /// Formats an optional binding for TOML (`None` -> `""`, `Some(b)` -> canonical string).
    pub fn format_toml_opt(binding: Option<KeyBinding>) -> String {
        binding.map(|b| b.to_config_string()).unwrap_or_default()
    }
}

impl fmt::Display for KeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_config_string())
    }
}

fn split_binding_tokens(input: &str) -> Result<Vec<&str>, String> {
    let mut tokens = Vec::new();
    let mut rest = input.trim();
    loop {
        rest = rest.trim();
        if rest == "+" {
            tokens.push("+");
            break;
        }
        if rest.eq_ignore_ascii_case("numpad+") {
            tokens.push(rest);
            break;
        }
        match rest.find('+') {
            None => {
                if rest.is_empty() {
                    return Err("empty keybinding token".to_string());
                }
                tokens.push(rest);
                break;
            }
            Some(0) => {
                return Err("empty keybinding token before '+'".to_string());
            }
            Some(idx) => {
                let tok = rest[..idx].trim();
                let after = rest[idx + 1..].trim();
                if tok.is_empty() {
                    return Err("empty keybinding token".to_string());
                }
                if after.is_empty() {
                    return Err("trailing '+' in keybinding".to_string());
                }
                tokens.push(tok);
                rest = after;
            }
        }
    }
    Ok(tokens)
}

fn is_modifier_token(token: &str) -> bool {
    matches!(
        token.trim().to_ascii_lowercase().as_str(),
        "cmd" | "command" | "super" | "meta" | "win" | "⌘"
            | "ctrl" | "control" | "⌃"
            | "alt" | "option" | "opt" | "⌥"
            | "shift" | "⇧"
    )
}

fn apply_modifier_token(mods: &mut KeyMods, token: &str) -> Result<(), String> {
    match token.trim().to_ascii_lowercase().as_str() {
        "cmd" | "command" | "super" | "meta" | "win" | "⌘" => {
            mods.super_key = true;
            Ok(())
        }
        "ctrl" | "control" | "⌃" => {
            mods.ctrl = true;
            Ok(())
        }
        "alt" | "option" | "opt" | "⌥" => {
            mods.alt = true;
            Ok(())
        }
        "shift" | "⇧" => {
            mods.shift = true;
            Ok(())
        }
        other => Err(format!("unknown modifier '{other}'")),
    }
}

/// Complete map of all 50 configurable keybinding actions.
///
/// - Omitted TOML keys fall back to platform defaults (`platform_defaults(cfg!(target_os = "macos"))`),
///   yielding to unbound if the default collides with an explicit binding.
/// - Explicit `""` in TOML represents `None` (permanently unbound) and stays `None` across reloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingsConfig {
    pub bindings: BTreeMap<KeyActionId, Option<KeyBinding>>,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self::platform_defaults(cfg!(target_os = "macos"))
    }
}

impl KeybindingsConfig {
    /// Returns the full 50-action default keybinding table for macOS (`is_macos == true`)
    /// or Windows/Linux (`is_macos == false`).
    pub fn platform_defaults(is_macos: bool) -> Self {
        let mut bindings = BTreeMap::new();
        for action in KeyActionId::ALL {
            bindings.insert(action, Self::default_binding_for(action, is_macos));
        }
        Self { bindings }
    }

    /// Previous factory default for legacy `reset_terminal` before the Soft/Hard split.
    pub const fn legacy_default_reset_terminal(is_macos: bool) -> KeyBinding {
        if is_macos {
            KeyBinding::new(KeyMods::new(false, true, false, true), KeyCode::Char('r'))
        } else {
            KeyBinding::new(KeyMods::new(true, false, true, false), KeyCode::Char('r'))
        }
    }

    /// Resolves explicit `[keybindings]` entries together with optional legacy `reset_terminal`
    /// across all configuration entrypoints using identical migration and precedence rules.
    pub fn resolve_with_legacy(
        explicit: &BTreeMap<KeyActionId, Option<KeyBinding>>,
        legacy_reset: Option<Option<KeyBinding>>,
        defaults: &KeybindingsConfig,
        is_macos: bool,
    ) -> BTreeMap<KeyActionId, Option<KeyBinding>> {
        fn collides(occupied: &[KeyBinding], candidate: KeyBinding) -> bool {
            let target_canon = candidate.key.canonical_equiv();
            occupied.iter().any(|existing| {
                *existing == candidate
                    || (existing.mods == candidate.mods
                        && existing.key.canonical_equiv() == target_canon)
            })
        }

        let mut out = BTreeMap::new();
        let mut occupied = Vec::new();
        for (&action, &binding) in explicit {
            out.insert(action, binding);
            if let Some(b) = binding {
                occupied.push(b);
            }
        }

        let legacy_default = Self::legacy_default_reset_terminal(is_macos);
        if let Some(legacy_opt) = legacy_reset
            && legacy_opt != Some(legacy_default)
            && !explicit.contains_key(&KeyActionId::HardResetTerminal)
        {
            match legacy_opt {
                None => {
                    out.insert(KeyActionId::HardResetTerminal, None);
                }
                Some(b) if collides(&occupied, b) => {
                    out.insert(KeyActionId::HardResetTerminal, None);
                }
                Some(b) => {
                    out.insert(KeyActionId::HardResetTerminal, Some(b));
                    occupied.push(b);
                }
            }
        }

        for action in KeyActionId::ALL {
            if out.contains_key(&action) {
                continue;
            }
            match defaults.get(action) {
                Some(b) if !collides(&occupied, b) => {
                    out.insert(action, Some(b));
                    occupied.push(b);
                }
                _ => {
                    out.insert(action, None);
                }
            }
        }

        out
    }

    /// Returns the platform default binding for a single action.
    pub const fn default_binding_for(action: KeyActionId, is_macos: bool) -> Option<KeyBinding> {
        let cmd = KeyMods::SUPER;
        let cmd_ctrl = KeyMods::new(true, false, false, true);
        let cmd_alt = KeyMods::new(false, true, false, true);
        let cmd_shift = KeyMods::new(false, false, true, true);
        let cmd_ctrl_alt = KeyMods::new(true, true, false, true);
        let ctrl = KeyMods::CTRL;
        let alt = KeyMods::ALT;
        let ctrl_alt = KeyMods::new(true, true, false, false);
        let ctrl_shift = KeyMods::new(true, false, true, false);
        let ctrl_alt_shift = KeyMods::new(true, true, true, false);

        if is_macos {
            match action {
                KeyActionId::NewWindow => Some(KeyBinding::new(cmd, KeyCode::Char('n'))),
                KeyActionId::CloseWindow => Some(KeyBinding::new(cmd_shift, KeyCode::Char('w'))),
                KeyActionId::NextWindow => Some(KeyBinding::new(cmd, KeyCode::Char('`'))),
                KeyActionId::MinimizeWindow => Some(KeyBinding::new(cmd, KeyCode::Char('m'))),
                KeyActionId::ToggleFullscreen => {
                    Some(KeyBinding::new(cmd_ctrl, KeyCode::Char('f')))
                }
                KeyActionId::QuitGui => Some(KeyBinding::new(cmd, KeyCode::Char('q'))),
                KeyActionId::QuitStopServer => Some(KeyBinding::new(cmd_shift, KeyCode::Char('q'))),
                KeyActionId::NewTab => Some(KeyBinding::new(cmd, KeyCode::Char('t'))),
                KeyActionId::CloseTab => Some(KeyBinding::new(cmd, KeyCode::Char('w'))),
                KeyActionId::ReopenClosedTab => {
                    Some(KeyBinding::new(cmd_shift, KeyCode::Char('t')))
                }
                KeyActionId::PrevTab => Some(KeyBinding::new(ctrl_shift, KeyCode::Tab)),
                KeyActionId::NextTab => Some(KeyBinding::new(ctrl, KeyCode::Tab)),
                KeyActionId::MoveTabLeft => Some(KeyBinding::new(ctrl_shift, KeyCode::PageUp)),
                KeyActionId::MoveTabRight => Some(KeyBinding::new(ctrl_shift, KeyCode::PageDown)),
                KeyActionId::CloseOtherTabs => Some(KeyBinding::new(cmd_alt, KeyCode::Char('w'))),
                KeyActionId::SelectTab1 => Some(KeyBinding::new(cmd, KeyCode::Char('1'))),
                KeyActionId::SelectTab2 => Some(KeyBinding::new(cmd, KeyCode::Char('2'))),
                KeyActionId::SelectTab3 => Some(KeyBinding::new(cmd, KeyCode::Char('3'))),
                KeyActionId::SelectTab4 => Some(KeyBinding::new(cmd, KeyCode::Char('4'))),
                KeyActionId::SelectTab5 => Some(KeyBinding::new(cmd, KeyCode::Char('5'))),
                KeyActionId::SelectTab6 => Some(KeyBinding::new(cmd, KeyCode::Char('6'))),
                KeyActionId::SelectTab7 => Some(KeyBinding::new(cmd, KeyCode::Char('7'))),
                KeyActionId::SelectTab8 => Some(KeyBinding::new(cmd, KeyCode::Char('8'))),
                KeyActionId::SelectTab9 => Some(KeyBinding::new(cmd, KeyCode::Char('9'))),
                KeyActionId::Copy => Some(KeyBinding::new(cmd, KeyCode::Char('c'))),
                KeyActionId::Paste => Some(KeyBinding::new(cmd, KeyCode::Char('v'))),
                KeyActionId::PasteEscaped => Some(KeyBinding::new(cmd_ctrl, KeyCode::Char('v'))),
                KeyActionId::SelectAll => Some(KeyBinding::new(cmd, KeyCode::Char('a'))),
                KeyActionId::ToggleSelectionMode => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('x')))
                }
                KeyActionId::Find => Some(KeyBinding::new(cmd, KeyCode::Char('f'))),
                KeyActionId::FindNext => Some(KeyBinding::new(cmd, KeyCode::Char('g'))),
                KeyActionId::FindPrevious => Some(KeyBinding::new(cmd_shift, KeyCode::Char('g'))),
                KeyActionId::FindSelection => Some(KeyBinding::new(cmd, KeyCode::Char('e'))),
                KeyActionId::ScrollLineUp => Some(KeyBinding::new(cmd_alt, KeyCode::PageUp)),
                KeyActionId::ScrollLineDown => Some(KeyBinding::new(cmd_alt, KeyCode::PageDown)),
                KeyActionId::ScrollPageUp => Some(KeyBinding::new(cmd, KeyCode::PageUp)),
                KeyActionId::ScrollPageDown => Some(KeyBinding::new(cmd, KeyCode::PageDown)),
                KeyActionId::ScrollToTop => Some(KeyBinding::new(cmd, KeyCode::Home)),
                KeyActionId::ScrollToBottom => Some(KeyBinding::new(cmd, KeyCode::End)),
                KeyActionId::FontSizeIncrease => Some(KeyBinding::new(cmd, KeyCode::Char('='))),
                KeyActionId::FontSizeDecrease => Some(KeyBinding::new(cmd, KeyCode::Char('-'))),
                KeyActionId::FontSizeReset => Some(KeyBinding::new(cmd, KeyCode::Char('0'))),
                KeyActionId::ClearScrollback => Some(KeyBinding::new(cmd, KeyCode::Char('k'))),
                KeyActionId::SoftResetTerminal => {
                    Some(KeyBinding::new(cmd_alt, KeyCode::Char('r')))
                }
                KeyActionId::HardResetTerminal => {
                    Some(KeyBinding::new(cmd_ctrl_alt, KeyCode::Char('r')))
                }
                KeyActionId::ReloadConfig => Some(KeyBinding::new(cmd_shift, KeyCode::Char(','))),
                KeyActionId::CommandPalette => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('p')))
                }
                KeyActionId::OpenSettings => Some(KeyBinding::new(cmd, KeyCode::Char(','))),
                KeyActionId::ToggleWorkspace => Some(KeyBinding::new(cmd_shift, KeyCode::Char('o'))),
                KeyActionId::OpenSshMenu => Some(KeyBinding::new(cmd_shift, KeyCode::Char('s'))),
            }
        } else {
            match action {
                KeyActionId::NewWindow => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('n'))),
                KeyActionId::CloseWindow => Some(KeyBinding::new(alt, KeyCode::F(4))),
                KeyActionId::NextWindow => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('`'))),
                KeyActionId::MinimizeWindow => None,
                KeyActionId::ToggleFullscreen => Some(KeyBinding::new(alt, KeyCode::Enter)),
                KeyActionId::QuitGui => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('q'))),
                KeyActionId::QuitStopServer => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::Char('q')))
                }
                KeyActionId::NewTab => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('t'))),
                KeyActionId::CloseTab => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('w'))),
                KeyActionId::ReopenClosedTab => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::Char('t')))
                }
                KeyActionId::PrevTab => Some(KeyBinding::new(ctrl_shift, KeyCode::Tab)),
                KeyActionId::NextTab => Some(KeyBinding::new(ctrl, KeyCode::Tab)),
                KeyActionId::MoveTabLeft => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::PageUp))
                }
                KeyActionId::MoveTabRight => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::PageDown))
                }
                KeyActionId::CloseOtherTabs => {
                    Some(KeyBinding::new(ctrl_alt, KeyCode::Char('w')))
                }
                KeyActionId::SelectTab1 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('1'))),
                KeyActionId::SelectTab2 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('2'))),
                KeyActionId::SelectTab3 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('3'))),
                KeyActionId::SelectTab4 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('4'))),
                KeyActionId::SelectTab5 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('5'))),
                KeyActionId::SelectTab6 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('6'))),
                KeyActionId::SelectTab7 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('7'))),
                KeyActionId::SelectTab8 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('8'))),
                KeyActionId::SelectTab9 => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('9'))),
                KeyActionId::Copy => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('c'))),
                KeyActionId::Paste => Some(KeyBinding::new(ctrl, KeyCode::Char('v'))),
                KeyActionId::PasteEscaped => Some(KeyBinding::new(ctrl_alt, KeyCode::Char('v'))),
                KeyActionId::SelectAll => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('a'))),
                KeyActionId::ToggleSelectionMode => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('m')))
                }
                KeyActionId::Find => Some(KeyBinding::new(ctrl_shift, KeyCode::Char('f'))),
                KeyActionId::FindNext => None,
                KeyActionId::FindPrevious => None,
                KeyActionId::FindSelection => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('e')))
                }
                KeyActionId::ScrollLineUp => Some(KeyBinding::new(ctrl_shift, KeyCode::ArrowUp)),
                KeyActionId::ScrollLineDown => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::ArrowDown))
                }
                KeyActionId::ScrollPageUp => Some(KeyBinding::new(ctrl_shift, KeyCode::PageUp)),
                KeyActionId::ScrollPageDown => Some(KeyBinding::new(ctrl_shift, KeyCode::PageDown)),
                KeyActionId::ScrollToTop => Some(KeyBinding::new(ctrl_shift, KeyCode::Home)),
                KeyActionId::ScrollToBottom => Some(KeyBinding::new(ctrl_shift, KeyCode::End)),
                KeyActionId::FontSizeIncrease => Some(KeyBinding::new(ctrl, KeyCode::Char('='))),
                KeyActionId::FontSizeDecrease => Some(KeyBinding::new(ctrl, KeyCode::Char('-'))),
                KeyActionId::FontSizeReset => Some(KeyBinding::new(ctrl, KeyCode::Char('0'))),
                KeyActionId::ClearScrollback => {
                    Some(KeyBinding::new(ctrl_alt, KeyCode::Char('k')))
                }
                KeyActionId::SoftResetTerminal => {
                    Some(KeyBinding::new(ctrl_alt, KeyCode::Char('r')))
                }
                KeyActionId::HardResetTerminal => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::Char('r')))
                }
                KeyActionId::ReloadConfig => {
                    Some(KeyBinding::new(ctrl_alt_shift, KeyCode::Char(',')))
                }
                KeyActionId::CommandPalette => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('p')))
                }
                KeyActionId::OpenSettings => Some(KeyBinding::new(ctrl, KeyCode::Char(','))),
                KeyActionId::ToggleWorkspace => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('o')))
                }
                KeyActionId::OpenSshMenu => {
                    Some(KeyBinding::new(ctrl_shift, KeyCode::Char('s')))
                }
            }
        }
    }

    /// Returns the binding for `action`, or `None` if explicitly unbound.
    pub fn get(&self, action: KeyActionId) -> Option<KeyBinding> {
        self.bindings.get(&action).copied().flatten()
    }

    /// Sets (or unbinds via `None`) the shortcut for `action`.
    pub fn set(&mut self, action: KeyActionId, binding: Option<KeyBinding>) {
        self.bindings.insert(action, binding);
    }

    /// Resets a single action to its platform default.
    pub fn reset_action(&mut self, action: KeyActionId, is_macos: bool) {
        self.bindings
            .insert(action, Self::default_binding_for(action, is_macos));
    }

    /// Resets all 50 actions to platform defaults.
    pub fn reset_all(&mut self, is_macos: bool) {
        *self = Self::platform_defaults(is_macos);
    }

    /// Iterates over all 50 actions in canonical `KeyActionId::ALL` order.
    pub fn iter(&self) -> impl Iterator<Item = (KeyActionId, Option<KeyBinding>)> + '_ {
        KeyActionId::ALL
            .into_iter()
            .map(|action| (action, self.get(action)))
    }

    /// Matches a pressed `(mods, key)` against configured bindings.
    ///
    /// Exact matches win first. If no exact binding matches, falls back to platform key
    /// equivalents: `Cmd++`/`Cmd+Shift+=` <-> `Cmd+=`, and numpad `+`/`-`/`0` <-> `=`/`-`/`0`.
    pub fn match_binding(&self, mods: KeyMods, key: KeyCode) -> Option<KeyActionId> {
        let exact = KeyBinding { mods, key };
        for (&action, &binding) in &self.bindings {
            if binding == Some(exact) {
                return Some(action);
            }
        }

        let mut candidates = [None; 4];
        let mut len = 0usize;
        let without_shift = KeyMods {
            shift: false,
            ..mods
        };

        match key {
            KeyCode::NumpadAdd => {
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('=')));
                len += 1;
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('+')));
                len += 1;
            }
            KeyCode::NumpadSubtract => {
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('-')));
                len += 1;
            }
            KeyCode::Numpad0 => {
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('0')));
                len += 1;
            }
            KeyCode::Char('+') => {
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('=')));
                len += 1;
                if mods.shift {
                    candidates[len] = Some(KeyBinding::new(without_shift, KeyCode::Char('=')));
                    len += 1;
                    candidates[len] = Some(KeyBinding::new(without_shift, KeyCode::Char('+')));
                    len += 1;
                }
            }
            KeyCode::Char('=') => {
                candidates[len] = Some(KeyBinding::new(mods, KeyCode::Char('+')));
                len += 1;
                if mods.shift {
                    candidates[len] = Some(KeyBinding::new(without_shift, KeyCode::Char('=')));
                    len += 1;
                    candidates[len] = Some(KeyBinding::new(without_shift, KeyCode::Char('+')));
                    len += 1;
                }
            }
            _ => {}
        }

        for candidate in candidates.into_iter().take(len).flatten() {
            for (&action, &binding) in &self.bindings {
                if binding == Some(candidate) {
                    return Some(action);
                }
            }
        }

        None
    }

    /// Returns another action already using `binding` (exact or canonical equivalent), if any.
    pub fn find_conflict(
        &self,
        action: KeyActionId,
        binding: KeyBinding,
    ) -> Option<KeyActionId> {
        let target_canon = binding.key.canonical_equiv();
        for (&other_action, &existing_opt) in &self.bindings {
            if other_action == action {
                continue;
            }
            if let Some(existing) = existing_opt
                && (existing == binding
                    || (existing.mods == binding.mods
                        && existing.key.canonical_equiv() == target_canon))
            {
                return Some(other_action);
            }
        }
        None
    }
}

impl Serialize for KeybindingsConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(KeyActionId::ALL.len()))?;
        for action in KeyActionId::ALL {
            let val = KeyBinding::format_toml_opt(self.get(action));
            map.serialize_entry(action.toml_key(), &val)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for KeybindingsConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeybindingsVisitor;

        impl<'de> Visitor<'de> for KeybindingsVisitor {
            type Value = KeybindingsConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a [keybindings] table mapping action names to shortcut strings")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut explicit = BTreeMap::new();
                let mut legacy_reset: Option<Option<KeyBinding>> = None;
                while let Some((k, v)) = access.next_entry::<String, String>()? {
                    if k == "reset_terminal" {
                        let parsed =
                            KeyBinding::parse(&v).map_err(serde::de::Error::custom)?;
                        legacy_reset = Some(parsed);
                    } else if let Some(action) = KeyActionId::from_toml_key(&k) {
                        let parsed =
                            KeyBinding::parse(&v).map_err(serde::de::Error::custom)?;
                        explicit.insert(action, parsed);
                    }
                }
                let is_macos = cfg!(target_os = "macos");
                let defaults = KeybindingsConfig::platform_defaults(is_macos);
                Ok(KeybindingsConfig {
                    bindings: KeybindingsConfig::resolve_with_legacy(
                        &explicit,
                        legacy_reset,
                        &defaults,
                        is_macos,
                    ),
                })
            }
        }

        deserializer.deserialize_map(KeybindingsVisitor)
    }
}
