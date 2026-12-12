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
