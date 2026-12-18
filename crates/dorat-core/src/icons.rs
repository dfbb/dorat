use crate::workspace::{TabAgentStatus, TabStatusIcon};

/// Total number of built-in Macintosh-inspired workspace preset icons.
pub const WORKSPACE_ICON_COUNT: usize = 64;

/// Default preset icon slug used for unnamed workspaces and invalid/missing icon fallbacks.
pub const DEFAULT_WORKSPACE_ICON_ID: &str = "terminal";

/// Metadata for a built-in workspace preset icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceIconMeta {
    /// Zero-based index `0..63` matching the atlas slot and `NN-id.svg` prefix.
    pub index: u8,
    /// Exact slug matching `assets/icons/workspaces/NN-id.svg`.
    pub id: &'static str,
    /// Human-readable display label.
    pub label: &'static str,
    /// Grouping category shown in the icon picker.
    pub category: &'static str,
}

/// Canonical ordered registry of all 64 workspace preset icons (`0..63`).
pub const WORKSPACE_ICONS: [WorkspaceIconMeta; WORKSPACE_ICON_COUNT] = [
    // Coding (0..7)
    WorkspaceIconMeta { index: 0, id: "terminal", label: "Terminal", category: "Coding" },
    WorkspaceIconMeta { index: 1, id: "code", label: "Code", category: "Coding" },
    WorkspaceIconMeta { index: 2, id: "git-branch", label: "Git Branch", category: "Coding" },
    WorkspaceIconMeta { index: 3, id: "bug", label: "Debugger", category: "Coding" },
    WorkspaceIconMeta { index: 4, id: "wrench", label: "Tools", category: "Coding" },
    WorkspaceIconMeta { index: 5, id: "cpu", label: "CPU / Systems", category: "Coding" },
    WorkspaceIconMeta { index: 6, id: "package", label: "Packages", category: "Coding" },
    WorkspaceIconMeta { index: 7, id: "rocket", label: "Deploy", category: "Coding" },
    // Infra (8..15)
    WorkspaceIconMeta { index: 8, id: "server", label: "Server", category: "Infra" },
    WorkspaceIconMeta { index: 9, id: "cloud", label: "Cloud", category: "Infra" },
    WorkspaceIconMeta { index: 10, id: "database", label: "Database", category: "Infra" },
    WorkspaceIconMeta { index: 11, id: "globe", label: "Web / Net", category: "Infra" },
    WorkspaceIconMeta { index: 12, id: "shield", label: "Security", category: "Infra" },
    WorkspaceIconMeta { index: 13, id: "key", label: "Auth / Keys", category: "Infra" },
    WorkspaceIconMeta { index: 14, id: "docker", label: "Containers", category: "Infra" },
    WorkspaceIconMeta { index: 15, id: "radar", label: "Monitoring", category: "Infra" },
    // AI & Data (16..23)
    WorkspaceIconMeta { index: 16, id: "robot", label: "AI Agent", category: "AI & Data" },
    WorkspaceIconMeta { index: 17, id: "sparkles", label: "LLM / Magic", category: "AI & Data" },
    WorkspaceIconMeta { index: 18, id: "brain", label: "Neural / Lab", category: "AI & Data" },
    WorkspaceIconMeta { index: 19, id: "chart-bar", label: "Analytics", category: "AI & Data" },
    WorkspaceIconMeta { index: 20, id: "flask", label: "Experiments", category: "AI & Data" },
    WorkspaceIconMeta { index: 21, id: "microscope", label: "Deep Dive", category: "AI & Data" },
    WorkspaceIconMeta { index: 22, id: "magnet", label: "Index / Crawl", category: "AI & Data" },
    WorkspaceIconMeta { index: 23, id: "satellite", label: "Telemetry", category: "AI & Data" },
    // Docs (24..31)
    WorkspaceIconMeta { index: 24, id: "folder", label: "Projects", category: "Docs" },
    WorkspaceIconMeta { index: 25, id: "document", label: "Docs / Spec", category: "Docs" },
    WorkspaceIconMeta { index: 26, id: "book", label: "Wiki / Manual", category: "Docs" },
    WorkspaceIconMeta { index: 27, id: "notebook", label: "Notes", category: "Docs" },
    WorkspaceIconMeta { index: 28, id: "clipboard", label: "Tasks", category: "Docs" },
    WorkspaceIconMeta { index: 29, id: "archive", label: "Archive", category: "Docs" },
    WorkspaceIconMeta { index: 30, id: "floppy", label: "Save / Disk", category: "Docs" },
    WorkspaceIconMeta { index: 31, id: "search", label: "Search", category: "Docs" },
    // Creative (32..39)
    WorkspaceIconMeta { index: 32, id: "palette", label: "Design / UI", category: "Creative" },
    WorkspaceIconMeta { index: 33, id: "brush", label: "Art / Style", category: "Creative" },
    WorkspaceIconMeta { index: 34, id: "camera", label: "Media", category: "Creative" },
    WorkspaceIconMeta { index: 35, id: "video", label: "Video", category: "Creative" },
    WorkspaceIconMeta { index: 36, id: "music", label: "Audio", category: "Creative" },
    WorkspaceIconMeta { index: 37, id: "layers", label: "Architecture", category: "Creative" },
    WorkspaceIconMeta { index: 38, id: "ruler", label: "Layout", category: "Creative" },
    WorkspaceIconMeta { index: 39, id: "wand", label: "Automation", category: "Creative" },
    // Comms (40..47)
    WorkspaceIconMeta { index: 40, id: "chat", label: "Chat", category: "Comms" },
    WorkspaceIconMeta { index: 41, id: "mail", label: "Mail", category: "Comms" },
    WorkspaceIconMeta { index: 42, id: "bell", label: "Alerts", category: "Comms" },
    WorkspaceIconMeta { index: 43, id: "users", label: "Team", category: "Comms" },
    WorkspaceIconMeta { index: 44, id: "megaphone", label: "Announce", category: "Comms" },
    WorkspaceIconMeta { index: 45, id: "calendar", label: "Schedule", category: "Comms" },
    WorkspaceIconMeta { index: 46, id: "clock", label: "Cron / Time", category: "Comms" },
    WorkspaceIconMeta { index: 47, id: "inbox", label: "Queue", category: "Comms" },
    // Business (48..55)
    WorkspaceIconMeta { index: 48, id: "briefcase", label: "Work / Corp", category: "Business" },
    WorkspaceIconMeta { index: 49, id: "building", label: "Office", category: "Business" },
    WorkspaceIconMeta { index: 50, id: "cart", label: "Commerce", category: "Business" },
    WorkspaceIconMeta { index: 51, id: "coin", label: "Finance", category: "Business" },
    WorkspaceIconMeta { index: 52, id: "mobile", label: "Mobile", category: "Business" },
    WorkspaceIconMeta { index: 53, id: "laptop", label: "Laptop", category: "Business" },
    WorkspaceIconMeta { index: 54, id: "gamepad", label: "Game Dev", category: "Business" },
    WorkspaceIconMeta { index: 55, id: "map", label: "Roadmap", category: "Business" },
    // Focus (56..63)
    WorkspaceIconMeta { index: 56, id: "home", label: "Home", category: "Focus" },
    WorkspaceIconMeta { index: 57, id: "star", label: "Favorites", category: "Focus" },
    WorkspaceIconMeta { index: 58, id: "heart", label: "Health", category: "Focus" },
    WorkspaceIconMeta { index: 59, id: "bolt", label: "Fast / Perf", category: "Focus" },
    WorkspaceIconMeta { index: 60, id: "flame", label: "Hotfix", category: "Focus" },
    WorkspaceIconMeta { index: 61, id: "leaf", label: "Clean", category: "Focus" },
    WorkspaceIconMeta { index: 62, id: "coffee", label: "Break", category: "Focus" },
    WorkspaceIconMeta { index: 63, id: "compass", label: "Explore", category: "Focus" },
];

/// Resolves an icon slug to its `WorkspaceIconMeta`, falling back to `&WORKSPACE_ICONS[0]`
/// (`"terminal"`) for empty or unknown values.
pub fn resolve_workspace_icon(id: &str) -> &'static WorkspaceIconMeta {
    let trimmed = id.trim();
    if !trimmed.is_empty()
        && let Some(meta) = WORKSPACE_ICONS.iter().find(|icon| icon.id == trimmed)
    {
        return meta;
    }
    &WORKSPACE_ICONS[0]
}

/// Normalizes an icon slug to a valid preset ID, falling back to `"terminal"`.
pub fn normalize_workspace_icon_id(id: &str) -> &'static str {
    resolve_workspace_icon(id).id
}

/// Returns the `0..63` preset icon index for `id`, falling back to `0` (`"terminal"`).
pub fn workspace_icon_index(id: &str) -> u8 {
    resolve_workspace_icon(id).index
}

/// Returns `true` if `id` exactly matches one of the 64 preset workspace icon slugs.
pub fn is_valid_workspace_icon(id: &str) -> bool {
    WORKSPACE_ICONS.iter().any(|icon| icon.id == id)
}

fn next_random_u32() -> u32 {
    let mut buf = [0u8; 4];
    if getrandom::fill(&mut buf).is_ok() {
        return u32::from_ne_bytes(buf);
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    x as u32
}

fn random_index(len: usize) -> usize {
    debug_assert!(len > 0);
    let n = len as u32;
    let limit = u32::MAX - (u32::MAX % n);
    for _ in 0..16 {
        let r = next_random_u32();
        if r < limit {
            return (r % n) as usize;
        }
    }
    (next_random_u32() % n) as usize
}

/// Picks a uniformly random built-in workspace preset icon slug from all 64 presets.
pub fn random_workspace_icon_id() -> &'static str {
    WORKSPACE_ICONS[random_index(WORKSPACE_ICON_COUNT)].id
}

/// Picks a uniformly random built-in workspace preset icon slug, preferring icons not
/// already present in `exclude`. Falls back to all 64 presets once every icon is used.
pub fn pick_random_workspace_icon_id(exclude: &[&str]) -> &'static str {
    let mut candidates = [&WORKSPACE_ICONS[0]; WORKSPACE_ICON_COUNT];
    let mut count = 0usize;
    for meta in &WORKSPACE_ICONS {
        if !exclude.iter().any(|used| used.trim() == meta.id) {
            candidates[count] = meta;
            count += 1;
        }
    }
    if count == 0 {
        return random_workspace_icon_id();
    }
    candidates[random_index(count)].id
}

/// Total number of built-in modern Macintosh SVG UI control icons.
pub const UI_ICON_COUNT: usize = 16;

/// Stable index enum for all 16 built-in UI control icons in `assets/icons/ui/`
/// matching the exact 4x4 atlas order in `scripts/build-icons.sh`.
#[repr(u8)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum UiIconId {
    Settings = 0,
    Plus = 1,
    Close = 2,
    Rename = 3,
    Palette = 4,
    IconGrid = 5,
    Trash = 6,
    Copy = 7,
    Search = 8,
    ExternalLink = 9,
    Theme = 10,
    Font = 11,
    History = 12,
    Keyboard = 13,
    Globe = 14,
    Spark = 15,
}

impl UiIconId {
    /// All 16 UI icons in canonical atlas order (`0..16`).
    pub const ALL: [UiIconId; UI_ICON_COUNT] = [
        Self::Settings,
        Self::Plus,
        Self::Close,
        Self::Rename,
        Self::Palette,
        Self::IconGrid,
        Self::Trash,
        Self::Copy,
        Self::Search,
        Self::ExternalLink,
        Self::Theme,
        Self::Font,
        Self::History,
        Self::Keyboard,
        Self::Globe,
        Self::Spark,
    ];

    /// Zero-based atlas index (`0..15`).
    pub const fn index(self) -> u8 {
        self as u8
    }

    /// Exact icon slug matching `assets/icons/ui/NN-id.svg` and `ui-icon-<id>`.
    pub const fn id(self) -> &'static str {
        UI_ICONS[self as usize].id
    }

    /// Static metadata entry for this UI icon.
    pub const fn meta(self) -> &'static UiIconMeta {
        &UI_ICONS[self as usize]
    }

    /// Looks up a `UiIconId` from its `0..15` atlas index.
    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Settings),
            1 => Some(Self::Plus),
            2 => Some(Self::Close),
            3 => Some(Self::Rename),
            4 => Some(Self::Palette),
            5 => Some(Self::IconGrid),
            6 => Some(Self::Trash),
            7 => Some(Self::Copy),
            8 => Some(Self::Search),
            9 => Some(Self::ExternalLink),
            10 => Some(Self::Theme),
            11 => Some(Self::Font),
            12 => Some(Self::History),
            13 => Some(Self::Keyboard),
            14 => Some(Self::Globe),
            15 => Some(Self::Spark),
            _ => None,
        }
    }

    /// Looks up a `UiIconId` by exact slug.
    pub fn from_id(id: &str) -> Option<Self> {
        let trimmed = id.trim();
        UI_ICONS
            .iter()
            .find(|icon| icon.id == trimmed)
            .and_then(|icon| Self::from_index(icon.index))
    }
}

/// Metadata for a built-in modern Macintosh UI control icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiIconMeta {
    /// Zero-based index `0..15` matching the 4x4 UI atlas slot and `NN-id.svg` prefix.
    pub index: u8,
    /// Exact slug matching `assets/icons/ui/NN-id.svg` and `ui-icon-<id>` sprite symbol.
    pub id: &'static str,
    /// Human-readable display label.
    pub label: &'static str,
}

/// Canonical ordered registry of all 16 UI control icons (`0..15`), matching `scripts/build-icons.sh`.
pub const UI_ICONS: [UiIconMeta; UI_ICON_COUNT] = [
    UiIconMeta { index: 0, id: "settings", label: "Settings" },
    UiIconMeta { index: 1, id: "plus", label: "New" },
    UiIconMeta { index: 2, id: "close", label: "Close" },
    UiIconMeta { index: 3, id: "rename", label: "Rename" },
    UiIconMeta { index: 4, id: "palette", label: "Color" },
    UiIconMeta { index: 5, id: "icon-grid", label: "Icon" },
    UiIconMeta { index: 6, id: "trash", label: "Delete" },
    UiIconMeta { index: 7, id: "copy", label: "Copy" },
    UiIconMeta { index: 8, id: "search", label: "Search" },
    UiIconMeta { index: 9, id: "external-link", label: "External Link" },
    UiIconMeta { index: 10, id: "theme", label: "Theme" },
    UiIconMeta { index: 11, id: "font", label: "Font" },
    UiIconMeta { index: 12, id: "history", label: "History" },
    UiIconMeta { index: 13, id: "keyboard", label: "Keybindings" },
    UiIconMeta { index: 14, id: "globe", label: "Remote Access" },
    UiIconMeta { index: 15, id: "spark", label: "Content" },
];

/// Resolves a UI icon slug to its `UiIconMeta`.
pub fn resolve_ui_icon(id: &str) -> Option<&'static UiIconMeta> {
    let trimmed = id.trim();
    UI_ICONS.iter().find(|icon| icon.id == trimmed)
}

/// Returns the `0..15` UI atlas index for `id`, if valid.
pub fn ui_icon_index(id: &str) -> Option<u8> {
    resolve_ui_icon(id).map(|meta| meta.index)
}

/// Number of status states stored in the 8×8 status icon atlas:
/// Rows 0..4 = agent (`Working`, `Done`, `Error`, `Blocked`, `Idle`),
/// Rows 5..7 = terminal runtime (`ShellPrompt`, `ShellRunning`, `HighOutput`).
pub const STATUS_STATE_COUNT: usize = 8;

/// Number of animation frames per status state.
pub const STATUS_FRAMES_PER_STATE: usize = 8;

/// Total number of status icon animation frames (`8 * 8 = 64`).
pub const STATUS_ICON_FRAME_COUNT: usize = STATUS_STATE_COUNT * STATUS_FRAMES_PER_STATE;

/// Maps a [`TabAgentStatus`] and frame counter to its zero-based index (`0..40`) in the
/// `8×8` status icon atlas (Row 0 = `Working`, Row 1 = `Done`, Row 2 = `Error`,
/// Row 3 = `Blocked`, Row 4 = `Idle`). Returns `None` for [`TabAgentStatus::None`].
pub const fn status_icon_frame_index(status: TabAgentStatus, frame: u8) -> Option<u8> {
    let row: u8 = match status {
        TabAgentStatus::None => return None,
        TabAgentStatus::Working => 0,
        TabAgentStatus::Done => 1,
        TabAgentStatus::Error => 2,
        TabAgentStatus::Blocked => 3,
        TabAgentStatus::Idle => 4,
    };
    Some(row * (STATUS_FRAMES_PER_STATE as u8) + (frame % (STATUS_FRAMES_PER_STATE as u8)))
}

/// Maps a resolved [`TabStatusIcon`] and frame counter to its zero-based index (`0..64`)
/// in the `8×8` status icon atlas.
pub const fn tab_status_icon_frame_index(icon: TabStatusIcon, frame: u8) -> Option<u8> {
    let row: u8 = match icon {
        TabStatusIcon::Agent(status) => return status_icon_frame_index(status, frame),
        TabStatusIcon::ShellPrompt => 5,
        TabStatusIcon::ShellRunning => 6,
        TabStatusIcon::HighOutput => 7,
    };
    let effective_frame = match icon {
        TabStatusIcon::ShellPrompt => 0,
        _ => frame % (STATUS_FRAMES_PER_STATE as u8),
    };
    Some(row * (STATUS_FRAMES_PER_STATE as u8) + effective_frame)
}
