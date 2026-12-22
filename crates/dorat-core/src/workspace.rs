use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ConfirmCloseTabMode;
use crate::grid::{MIN_COLS, MIN_ROWS};
use crate::history_format::{atomic_write_bytes, generate_tab_uuid_v4, is_safe_tab_id};
use crate::icons::{DEFAULT_WORKSPACE_ICON_ID, normalize_workspace_icon_id};

pub type WorkspaceId = String;
pub type TabId = String;

const DEFAULT_WORKSPACE_COLOR: &str = "#89b4fa";
pub const DEFAULT_WORKSPACE_NAME: &str = "Workspace";
pub const DEFAULT_TAB_TITLE: &str = "Terminal";
const PERSISTENCE_VERSION: u32 = 1;
const STATE_PERSISTENCE_VERSION: u32 = 2;

const fn default_tab_cols() -> u16 {
    MIN_COLS
}

const fn default_tab_rows() -> u16 {
    MIN_ROWS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabExitState {
    Running,
    ExitedAbnormal { code: i32, signal: Option<String> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabAgentStatus {
    #[default]
    None,
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// Shell prompt / command execution state tracked from OSC 133 (`FTCS` / Semantic Prompt).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellState {
    #[default]
    Unknown,
    Prompt,
    Running,
}

/// Long-running task / interactive prompt state detected in a pane when no Coding Agent is active.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    None,
    Working,
    Blocked,
    Done,
    Error,
}

/// Per-pane runtime status combining OSC 133 shell state, foreground process info,
/// 1-second output rate, high-output flag, last command exit code, active Coding Agent
/// display name, and long-running task detection state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneRuntimeStatus {
    pub shell_state: ShellState,
    pub foreground_process: Option<String>,
    pub foreground_pgid: Option<u32>,
    #[serde(default)]
    pub foreground_is_child: bool,
    pub output_bytes_per_sec: u64,
    pub high_output: bool,
    pub last_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_agent_name: Option<String>,
    #[serde(default)]
    pub task_state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_progress: Option<String>,
}

/// Effective tab status icon after applying priority:
/// `Agent(!= None) > Task(Blocked) > Task(Error) > Task(Done) > HighOutput > (Task::Working || ShellState::Running) > ShellPrompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabStatusIcon {
    Agent(TabAgentStatus),
    HighOutput,
    ShellRunning,
    ShellPrompt,
}

impl TabStatusIcon {
    /// Resolves the highest-priority tab status icon for `agent_status` + `runtime_status`.
    pub fn resolve(agent_status: TabAgentStatus, runtime: &PaneRuntimeStatus) -> Option<Self> {
        if agent_status != TabAgentStatus::None {
            return Some(Self::Agent(agent_status));
        }
        match runtime.task_state {
            TaskState::Blocked => return Some(Self::Agent(TabAgentStatus::Blocked)),
            TaskState::Error => return Some(Self::Agent(TabAgentStatus::Error)),
            TaskState::Done => return Some(Self::Agent(TabAgentStatus::Done)),
            TaskState::None | TaskState::Working => {}
        }
        if runtime.high_output {
            return Some(Self::HighOutput);
        }
        if runtime.task_state == TaskState::Working || runtime.shell_state == ShellState::Running {
            return Some(Self::ShellRunning);
        }
        Some(Self::ShellPrompt)
    }
}

/// Structured context displayed in `ActiveModal::ConfirmCloseTab` & Web close confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseTabGuardInfo {
    /// Present when `meta.agent_status` is `Working | Blocked | Idle`.
    pub active_agent: Option<(String, TabAgentStatus)>,
    /// Child foreground process name (ONLY when `foreground_is_child == true`) or active `task_name`.
    /// Never populated with an idle root shell name like `"zsh"`.
    pub program_name: Option<String>,
    /// `true` when CLI is actively running (`foreground_is_child || shell_state == Running || high_output || task_state in Working|Blocked`).
    pub has_running_command: bool,
    /// Trimmed non-empty working directory from `meta.cwd`.
    pub cwd: Option<String>,
    /// `true` when triggered solely by `ConfirmCloseTabMode::Always` with no active agent or command.
    pub always_only: bool,
}

/// Determines whether closing `meta` should be guarded under `mode`, returning structured
/// context (active Coding Agent, running child program, and working directory) when confirmation
/// is required.
pub fn tab_close_guard_info(
    meta: &TabMeta,
    mode: ConfirmCloseTabMode,
) -> Option<CloseTabGuardInfo> {
    if mode == ConfirmCloseTabMode::Never {
        return None;
    }

    let cwd = meta
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (active_agent, program_name, has_running_command) =
        if meta.exit_state == TabExitState::Running {
            let rt = &meta.runtime_status;
            let active_agent = match meta.agent_status {
                TabAgentStatus::Working | TabAgentStatus::Blocked | TabAgentStatus::Idle => {
                    let name = rt
                        .active_agent_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Coding Agent")
                        .to_string();
                    Some((name, meta.agent_status))
                }
                TabAgentStatus::None | TabAgentStatus::Done | TabAgentStatus::Error => None,
            };

            let task_active = matches!(rt.task_state, TaskState::Working | TaskState::Blocked);
            let has_running_command = rt.foreground_is_child
                || rt.shell_state == ShellState::Running
                || rt.high_output
                || task_active;

            let program_name = if rt.foreground_is_child {
                rt.foreground_process
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            } else {
                None
            }
            .or_else(|| {
                if task_active {
                    rt.task_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                } else {
                    None
                }
            });

            (active_agent, program_name, has_running_command)
        } else {
            (None, None, false)
        };

    let has_active_work = active_agent.is_some() || has_running_command;

    match mode {
        ConfirmCloseTabMode::Never => None,
        ConfirmCloseTabMode::RunningProcess => {
            if has_active_work {
                Some(CloseTabGuardInfo {
                    active_agent,
                    program_name,
                    has_running_command,
                    cwd,
                    always_only: false,
                })
            } else {
                None
            }
        }
        ConfirmCloseTabMode::Always => {
            if has_active_work {
                Some(CloseTabGuardInfo {
                    active_agent,
                    program_name,
                    has_running_command,
                    cwd,
                    always_only: false,
                })
            } else {
                Some(CloseTabGuardInfo {
                    active_agent: None,
                    program_name: None,
                    has_running_command: false,
                    cwd,
                    always_only: true,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMeta {
    pub id: TabId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    #[serde(default)]
    pub initial_title: Option<String>,
    pub custom_title: Option<String>,
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    pub exit_state: TabExitState,
    pub attention: bool,
    #[serde(default)]
    pub agent_status: TabAgentStatus,
    #[serde(default)]
    pub runtime_status: PaneRuntimeStatus,
    #[serde(default = "default_tab_cols")]
    pub cols: u16,
    #[serde(default = "default_tab_rows")]
    pub rows: u16,
}

/// Extracts the last non-empty path component from a directory path (`/` or `\` separated)
/// for use as a concise tab title fallback when a child program clears OSC 0/2.
pub fn cwd_display_leaf(cwd: &str) -> Option<&str> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return Some(if trimmed.starts_with('\\') { "\\" } else { "/" });
    }
    let leaf = stripped
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(leaf)
}

/// Computes a non-empty default tab title from an optional working directory,
/// falling back to [`DEFAULT_TAB_TITLE`] (`"Terminal"`).
pub fn default_tab_title_for_cwd(cwd: Option<&str>) -> String {
    cwd.and_then(cwd_display_leaf)
        .unwrap_or(DEFAULT_TAB_TITLE)
        .to_string()
}

/// Strips leading terminal-agent spinner / status-glyph prefixes from an OSC tab title
/// (e.g. Claude Code's `◐ Claude Code` / `✳ Claude Code` / `⠋ ...`, or dsh-tui's
/// `⠐ 🐋 Greeting` / `✦ 🐋 Greeting`) so the tab bar never displays duplicate icons
/// alongside Dorat's native animated status icon.
///
/// Only strips prefix tokens followed by ASCII/Unicode whitespace and never returns an
/// empty string if the input had non-empty content.
pub fn sanitize_tab_display_title(raw: &str, strip_leading_emoji: bool) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }
    let mut cur = trimmed;
    while let Some(first) = cur.chars().next() {
        let is_spinner_glyph = matches!(
            first,
            '\u{2800}'..='\u{28FF}'
                | '\u{25D0}'..='\u{25D3}'
                | '✳'
                | '✻'
                | '✦'
                | '✧'
                | '✴'
                | '✸'
                | '✺'
                | '✽'
                | '✶'
                | '✢'
                | '✣'
                | '✤'
                | '✥'
        );
        let is_status_or_emoji_prefix = strip_leading_emoji
            && matches!(
                first,
                '●'
                    | '○'
                    | '◉'
                    | '◎'
                    | '◌'
                    | '◍'
                    | '✓'
                    | '✔'
                    | '✗'
                    | '✘'
                    | '⚠'
                    | '⏳'
                    | '⌛'
                    | '⚡'
                    | '\u{1F300}'..='\u{1FAFF}'
                    | '\u{2600}'..='\u{27BF}'
            );
        if !is_spinner_glyph && !is_status_or_emoji_prefix {
            break;
        }
        let mut rest = &cur[first.len_utf8()..];
        // Consume optional Unicode variation selector suffix on the symbol token.
        while let Some(next) = rest.chars().next() {
            if matches!(next, '\u{FE0E}' | '\u{FE0F}') {
                rest = &rest[next.len_utf8()..];
            } else {
                break;
            }
        }
        // Only strip when followed by whitespace separating the prefix symbol from the title.
        let Some(ws) = rest.chars().next() else {
            break;
        };
        if !ws.is_whitespace() {
            break;
        }
        let next_cur = rest.trim_start();
        if next_cur.is_empty() {
            break;
        }
        cur = next_cur;
    }
    cur
}

impl TabMeta {
    pub fn display_title(&self) -> &str {
        if let Some(custom) = self
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return custom;
        }
        let title = self.title.trim();
        if !title.is_empty() {
            let cleaned =
                sanitize_tab_display_title(title, self.agent_status != TabAgentStatus::None);
            if !cleaned.is_empty() {
                return cleaned;
            }
            return title;
        }
        if let Some(initial) = self
            .initial_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return initial;
        }
        if let Some(leaf) = self.cwd.as_deref().and_then(cwd_display_leaf) {
            return leaf;
        }
        DEFAULT_TAB_TITLE
    }

    /// Returns normalized `(cols, rows)`, falling back to `80×25` whenever either dimension is `0`.
    pub const fn effective_size(&self) -> (u16, u16) {
        let cols = if self.cols == 0 { MIN_COLS } else { self.cols };
        let rows = if self.rows == 0 { MIN_ROWS } else { self.rows };
        (cols, rows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: Option<String>,
    pub color: String,
    pub icon: String,
    pub tab_ids: Vec<TabId>,
    pub last_active_tab_id: Option<TabId>,
}

impl Workspace {
    pub fn is_named(&self) -> bool {
        self.name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

/// Outcome of closing a tab: all workspaces (named or unnamed) stay alive in 0-tab empty state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseTabOutcome {
    KeptWorkspace {
        workspace_id: WorkspaceId,
        next_tab_id: Option<TabId>,
    },
}

/// Errors produced by `WorkspaceStore` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    #[error("workspace not found: {0}")]
    WorkspaceNotFound(String),
    #[error("workspace {workspace_id} still has {active_tabs} active tab(s)")]
    WorkspaceNotEmpty {
        workspace_id: WorkspaceId,
        active_tabs: usize,
    },
    #[error("tab not found: {0}")]
    TabNotFound(String),
    #[error("invalid tab index")]
    InvalidIndex,
}

/// Decodes an OSC 7 payload (or bare absolute path) into a local filesystem `PathBuf`.
///
/// Supports:
/// - `file://host/path%20dir` (percent-decoded, preserves `?` and `#`, handles MAC-address hosts)
/// - `kitty-shell-cwd://host/path` (raw, not percent-decoded)
/// - Bare absolute POSIX paths (`/Users/...`) and bare Windows paths (`C:\...`, `C:/...`)
///
/// Rejects remote hosts not matching empty host, `localhost`, or `local_hostname`,
/// unknown schemes, relative paths, and NUL bytes. Normalizes Windows drive paths
/// (`/C:/Users/a` -> `C:\Users\a`, `/C:` -> `C:\`).
pub fn parse_osc7_uri_to_local_path(uri: &str, local_hostname: Option<&str>) -> Option<PathBuf> {
    if uri.is_empty() || uri.as_bytes().contains(&0) {
        return None;
    }

    if let Some(sep) = uri.find("://") {
        let scheme = &uri[..sep];
        let rest = &uri[sep + 3..];

        let percent_encoded = if scheme.eq_ignore_ascii_case("file") {
            true
        } else if scheme.eq_ignore_ascii_case("kitty-shell-cwd") {
            false
        } else {
            return None;
        };

        let slash = rest.find('/')?;
        let host_raw = &rest[..slash];
        let path_raw = &rest[slash..];

        let host_decoded = if percent_encoded {
            percent_decode_to_utf8(host_raw)?
        } else {
            host_raw.to_string()
        };
        if !host_accepted(&host_decoded, local_hostname) {
            return None;
        }

        let path_decoded = if percent_encoded {
            percent_decode_to_utf8(path_raw)?
        } else {
            path_raw.to_string()
        };
        if path_decoded.as_bytes().contains(&0) {
            return None;
        }

        return normalize_slash_path(&path_decoded);
    }

    // Bare absolute POSIX path (or leading-slash Windows drive path).
    if uri.starts_with('/') {
        return normalize_slash_path(uri);
    }

    // Bare absolute Windows path: `C:\...` or `C:/...`.
    let bytes = uri.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let normalized = uri.replace('/', "\\");
        return Some(PathBuf::from(normalized));
    }

    None
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_to_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
            continue;
        }
        if bytes[i] == 0 {
            return None;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn first_label(host: &str) -> &str {
    match host.find('.') {
        Some(dot) => &host[..dot],
        None => host,
    }
}

fn host_accepted(host: &str, local_hostname: Option<&str>) -> bool {
    if host.len() > 255 {
        return false;
    }
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(local) = local_hostname.filter(|h| !h.is_empty()) else {
        return false;
    };
    if host.eq_ignore_ascii_case(local) {
        return true;
    }
    // Tolerate short-name <-> FQDN mismatch (e.g. `mymac` vs `mymac.local`),
    // while rejecting two distinct FQDNs that happen to share a first label.
    let host_has_dot = host.contains('.');
    let local_has_dot = local.contains('.');
    if host_has_dot != local_has_dot {
        return first_label(host).eq_ignore_ascii_case(first_label(local));
    }
    false
}

fn squeeze_leading_slashes(path: &str) -> &str {
    let bytes = path.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
        i += 1;
    }
    &path[i..]
}

fn normalize_slash_path(path: &str) -> Option<PathBuf> {
    if !path.starts_with('/') {
        return None;
    }
    let squeezed = squeeze_leading_slashes(path);
    let body = &squeezed[1..];
    let body_bytes = body.as_bytes();

    // Detect Windows drive path `/C:/...`, `/C:\...`, or `/C:`.
    if body_bytes.len() >= 2
        && body_bytes[0].is_ascii_alphabetic()
        && body_bytes[1] == b':'
        && (body_bytes.len() == 2 || body_bytes[2] == b'/' || body_bytes[2] == b'\\')
    {
        let mut win = body.replace('/', "\\");
        if win.len() == 2 {
            win.push('\\');
        }
        return Some(PathBuf::from(win));
    }

    Some(PathBuf::from(squeezed))
}

fn normalize_optional_name(name: Option<String>) -> Option<String> {
    name.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Authoritative in-memory Workspace & Tab state machine implementing Decisions 1A & 2A.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceStore {
    workspaces: Vec<Workspace>,
    tabs: HashMap<TabId, TabMeta>,
    activity_ticks: HashMap<WorkspaceId, u64>,
    tick_counter: u64,
    id_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    pub version: u32,
    #[serde(default)]
    pub active_workspace_id: Option<WorkspaceId>,
    #[serde(default)]
    pub workspaces: Vec<PersistedWorkspace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWorkspace {
    pub id: WorkspaceId,
    #[serde(default)]
    pub name: Option<String>,
    pub color: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub last_active_tab_id: Option<TabId>,
    #[serde(default)]
    pub tabs: Vec<PersistedTab>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTab {
    pub id: TabId,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub initial_title: Option<String>,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
}

impl PersistedTab {
    fn from_tab_meta(tab: &TabMeta) -> Self {
        let (cols, rows) = tab.effective_size();
        Self {
            id: tab.id.clone(),
            title: Some(tab.title.clone()),
            initial_title: tab.initial_title.clone(),
            custom_title: tab.custom_title.clone(),
            cwd: tab.cwd.clone(),
            cols,
            rows,
        }
    }
}

impl WorkspaceStore {
    pub fn new_empty() -> Self {
        Self::default()
    }

    pub fn new_with_initial_unnamed() -> (Self, WorkspaceId, TabId) {
        let mut store = Self::new_empty();
        let (ws_id, tab_id) = store.create_workspace(
            None,
            DEFAULT_WORKSPACE_COLOR.to_string(),
            DEFAULT_WORKSPACE_ICON_ID.to_string(),
        );
        (store, ws_id, tab_id)
    }

    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// Returns all tabs in deterministic workspace + tab display order.
    pub fn tabs(&self) -> Vec<TabMeta> {
        let mut ordered = Vec::with_capacity(self.tabs.len());
        for ws in &self.workspaces {
            for tab_id in &ws.tab_ids {
                if let Some(tab) = self.tabs.get(tab_id) {
                    ordered.push(tab.clone());
                }
            }
        }
        ordered
    }

    pub fn workspace(&self, id: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|ws| ws.id == id)
    }

    pub fn tab(&self, id: &str) -> Option<&TabMeta> {
        self.tabs.get(id)
    }

    pub fn tab_mut(&mut self, id: &str) -> Option<&mut TabMeta> {
        self.tabs.get_mut(id)
    }

    /// Marks a workspace as most recently active (used for unnamed-workspace deletion fallback).
    pub fn touch_workspace(&mut self, ws_id: &str) {
        if self.workspaces.iter().any(|ws| ws.id == ws_id) {
            self.bump_activity(ws_id);
        }
    }

    /// Updates `last_active_tab_id` for a workspace and records workspace activity.
    pub fn set_workspace_last_active_tab(
        &mut self,
        ws_id: &str,
        tab_id: &str,
    ) -> Result<(), StoreError> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|w| w.id == ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(ws_id.to_string()))?;
        if !ws.tab_ids.iter().any(|id| id == tab_id) {
            return Err(StoreError::TabNotFound(tab_id.to_string()));
        }
        ws.last_active_tab_id = Some(tab_id.to_string());
        self.bump_activity(ws_id);
        Ok(())
    }

    /// Returns `base` if no tab in `ws_id` currently occupies it, or the smallest
    /// `"{base}-{n}"` (`n >= 1`) that is not occupied within `ws_id`.
    pub fn allocate_unique_tab_title(&self, ws_id: &str, base: &str) -> String {
        let mut occupied = HashSet::new();
        if let Some(ws) = self.workspace(ws_id) {
            for tid in &ws.tab_ids {
                let Some(tab) = self.tabs.get(tid) else {
                    continue;
                };
                if let Some(custom) = tab
                    .custom_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    occupied.insert(custom);
                } else {
                    let display = tab.display_title().trim();
                    if !display.is_empty() {
                        occupied.insert(display);
                    }
                    if let Some(initial) = tab
                        .initial_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        occupied.insert(initial);
                    }
                }
            }
        }
        if !occupied.contains(base) {
            return base.to_string();
        }
        let mut n = 1usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !occupied.contains(candidate.as_str()) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Returns `base` if no existing workspace occupies it, or the smallest `"{base}-{n}"`
    /// (`n >= 1`) that is not occupied.
    ///
    /// Legacy workspaces with `name: None` (or blank) are treated as occupying
    /// [`DEFAULT_WORKSPACE_NAME`].
    pub fn allocate_unique_workspace_name(&self, base: &str) -> String {
        let trimmed_base = base.trim();
        let base = if trimmed_base.is_empty() {
            DEFAULT_WORKSPACE_NAME
        } else {
            trimmed_base
        };
        let mut occupied: HashSet<&str> = HashSet::with_capacity(self.workspaces.len());
        for ws in &self.workspaces {
            match ws
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(name) => {
                    occupied.insert(name);
                }
                None => {
                    occupied.insert(DEFAULT_WORKSPACE_NAME);
                }
            }
        }
        if !occupied.contains(base) {
            return base.to_string();
        }
        let mut n = 1usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !occupied.contains(candidate.as_str()) {
                return candidate;
            }
            n += 1;
        }
    }

    pub fn create_workspace(
        &mut self,
        name: Option<String>,
        color: String,
        icon: String,
    ) -> (WorkspaceId, TabId) {
        self.create_workspace_with_cwd(name, color, icon, None)
    }

    pub fn create_workspace_with_cwd(
        &mut self,
        name: Option<String>,
        color: String,
        icon: String,
        cwd: Option<String>,
    ) -> (WorkspaceId, TabId) {
        let base_name =
            normalize_optional_name(name).unwrap_or_else(|| DEFAULT_WORKSPACE_NAME.to_string());
        let unique_name = self.allocate_unique_workspace_name(&base_name);
        let ws_id = self.next_id("ws");
        let tab_id = self.next_tab_id();
        let (title, initial_title) = match cwd.as_deref().and_then(cwd_display_leaf) {
            Some(leaf) => (leaf.to_string(), Some(leaf.to_string())),
            None => (DEFAULT_TAB_TITLE.to_string(), None),
        };

        let tab = TabMeta {
            id: tab_id.clone(),
            workspace_id: ws_id.clone(),
            title,
            initial_title,
            custom_title: None,
            cwd,
            shell: None,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
            runtime_status: PaneRuntimeStatus::default(),
            cols: MIN_COLS,
            rows: MIN_ROWS,
        };
        let ws = Workspace {
            id: ws_id.clone(),
            name: Some(unique_name),
            color: normalize_workspace_color(Some(color)),
            icon: normalize_workspace_icon_id(&icon).to_string(),
            tab_ids: vec![tab_id.clone()],
            last_active_tab_id: Some(tab_id.clone()),
        };

        self.workspaces.push(ws);
        self.tabs.insert(tab_id.clone(), tab);
        self.bump_activity(&ws_id);

        (ws_id, tab_id)
    }

    /// Creates a new 0-tab empty workspace (used e.g. after deleting the last empty workspace).
    pub fn create_empty_workspace(
        &mut self,
        name: Option<String>,
        color: Option<String>,
        icon: Option<String>,
    ) -> Workspace {
        let base_name =
            normalize_optional_name(name).unwrap_or_else(|| DEFAULT_WORKSPACE_NAME.to_string());
        let unique_name = self.allocate_unique_workspace_name(&base_name);
        let ws_id = self.next_id("ws");
        let ws = Workspace {
            id: ws_id.clone(),
            name: Some(unique_name),
            color: normalize_workspace_color(color),
            icon: normalize_workspace_icon_id(icon.as_deref().unwrap_or(DEFAULT_WORKSPACE_ICON_ID))
                .to_string(),
            tab_ids: Vec::new(),
            last_active_tab_id: None,
        };
        self.workspaces.push(ws.clone());
        self.bump_activity(&ws_id);
        ws
    }

    pub fn update_workspace(
        &mut self,
        id: &str,
        name: Option<Option<String>>,
        color: Option<String>,
        icon: Option<String>,
    ) -> Result<(), StoreError> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|w| w.id == id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(id.to_string()))?;

        if let Some(new_name) = name {
            ws.name = normalize_optional_name(new_name);
        }
        if let Some(new_color) = color {
            ws.color = new_color;
        }
        if let Some(new_icon) = icon {
            ws.icon = normalize_workspace_icon_id(&new_icon).to_string();
        }

        self.bump_activity(id);
        Ok(())
    }

    /// Deletes an empty workspace. Rejects any workspace that still has active tabs with
    /// `StoreError::WorkspaceNotEmpty` without mutating store state.
    pub fn delete_workspace(&mut self, id: &str) -> Result<Vec<TabId>, StoreError> {
        let idx = self
            .workspaces
            .iter()
            .position(|w| w.id == id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(id.to_string()))?;
        let active_tabs = self.workspaces[idx].tab_ids.len();
        if active_tabs > 0 {
            return Err(StoreError::WorkspaceNotEmpty {
                workspace_id: self.workspaces[idx].id.clone(),
                active_tabs,
            });
        }
        let removed = self.workspaces.remove(idx);
        self.activity_ticks.remove(&removed.id);
        Ok(removed.tab_ids)
    }

    pub fn create_tab(&mut self, ws_id: &str, cwd: Option<String>) -> Result<TabId, StoreError> {
        self.create_tab_after(ws_id, cwd, None)
    }

    /// Creates a new tab inside `ws_id`, inserting it at `insert_index` (clamped to the end)
    /// when `Some`, or appending it to the end when `None`.
    pub fn create_tab_at(
        &mut self,
        ws_id: &str,
        cwd: Option<String>,
        insert_index: Option<usize>,
    ) -> Result<TabId, StoreError> {
        let ws_idx = self
            .workspaces
            .iter()
            .position(|w| w.id == ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(ws_id.to_string()))?;

        let (title, initial_title) = match cwd.as_deref().and_then(cwd_display_leaf) {
            Some(leaf) => {
                let name = self.allocate_unique_tab_title(ws_id, leaf);
                (name.clone(), Some(name))
            }
            None => (DEFAULT_TAB_TITLE.to_string(), None),
        };

        let tab_id = self.next_tab_id();
        let tab = TabMeta {
            id: tab_id.clone(),
            workspace_id: ws_id.to_string(),
            title,
            initial_title,
            custom_title: None,
            cwd,
            shell: None,
            exit_state: TabExitState::Running,
            attention: false,
            agent_status: TabAgentStatus::None,
            runtime_status: PaneRuntimeStatus::default(),
            cols: MIN_COLS,
            rows: MIN_ROWS,
        };

        let ws = &mut self.workspaces[ws_idx];
        match insert_index {
            Some(idx) => {
                let pos = idx.min(ws.tab_ids.len());
                ws.tab_ids.insert(pos, tab_id.clone());
            }
            None => ws.tab_ids.push(tab_id.clone()),
        }
        ws.last_active_tab_id = Some(tab_id.clone());
        self.tabs.insert(tab_id.clone(), tab);
        self.bump_activity(ws_id);

        Ok(tab_id)
    }

    /// Creates a new tab inside `ws_id`, inserting it immediately after `after_tab_id` when
    /// found in `ws.tab_ids`, or appending it to the end otherwise.
    pub fn create_tab_after(
        &mut self,
        ws_id: &str,
        cwd: Option<String>,
        after_tab_id: Option<&str>,
    ) -> Result<TabId, StoreError> {
        let ws = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(ws_id.to_string()))?;
        let insert_index = after_tab_id
            .and_then(|after_id| ws.tab_ids.iter().position(|id| id == after_id))
            .map(|pos| pos + 1);
        self.create_tab_at(ws_id, cwd, insert_index)
    }

    /// Closes a tab. NEVER auto-deletes any workspace (named or unnamed keep 0-tab empty state).
    pub fn close_tab(&mut self, tab_id: &str) -> Result<CloseTabOutcome, StoreError> {
        let tab = self
            .tabs
            .remove(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        let workspace_id = tab.workspace_id;

        let ws_idx = self
            .workspaces
            .iter()
            .position(|w| w.id == workspace_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(workspace_id.clone()))?;

        let pos = self.workspaces[ws_idx]
            .tab_ids
            .iter()
            .position(|id| id == tab_id);
        if let Some(p) = pos {
            self.workspaces[ws_idx].tab_ids.remove(p);
        }

        if !self.workspaces[ws_idx].tab_ids.is_empty() {
            let ws = &mut self.workspaces[ws_idx];
            let next_idx = pos.unwrap_or(0).min(ws.tab_ids.len() - 1);
            let next_tab_id = Some(ws.tab_ids[next_idx].clone());
            if ws.last_active_tab_id.as_deref() == Some(tab_id) || ws.last_active_tab_id.is_none() {
                ws.last_active_tab_id = next_tab_id.clone();
            }
            return Ok(CloseTabOutcome::KeptWorkspace {
                workspace_id,
                next_tab_id,
            });
        }

        self.workspaces[ws_idx].last_active_tab_id = None;
        Ok(CloseTabOutcome::KeptWorkspace {
            workspace_id,
            next_tab_id: None,
        })
    }

    /// Handles PTY process exit for `tab_id` (Decision 1A):
    /// - Clean exit (`code == 0 && signal.is_none()`): automatically closes the tab and returns `Ok(Some(outcome))`.
    /// - Abnormal exit (non-zero or signaled): keeps the tab with `TabExitState::ExitedAbnormal` and returns `Ok(None)`.
    pub fn on_tab_process_exit(
        &mut self,
        tab_id: &str,
        code: i32,
        signal: Option<String>,
    ) -> Result<Option<CloseTabOutcome>, StoreError> {
        if !self.tabs.contains_key(tab_id) {
            return Err(StoreError::TabNotFound(tab_id.to_string()));
        }

        if code == 0 && signal.is_none() {
            let outcome = self.close_tab(tab_id)?;
            return Ok(Some(outcome));
        }

        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.exit_state = TabExitState::ExitedAbnormal { code, signal };
        }
        Ok(None)
    }

    pub fn mark_tab_restarted(&mut self, tab_id: &str) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.exit_state = TabExitState::Running;
        tab.attention = false;
        tab.agent_status = TabAgentStatus::None;
        tab.runtime_status = PaneRuntimeStatus::default();
        Ok(())
    }

    pub fn set_tab_title(&mut self, tab_id: &str, title: String) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        let cleaned: String = title
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        tab.title = if cleaned.is_empty() {
            // TUI programs (e.g. coding agents like codex) often clear OSC 0/2 or pop an
            // empty title stack on exit; restore a clean non-empty fallback instead of blanking the tab.
            tab.initial_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| default_tab_title_for_cwd(tab.cwd.as_deref()))
        } else {
            cleaned
        };
        Ok(())
    }

    pub fn set_tab_custom_title(
        &mut self,
        tab_id: &str,
        custom_title: Option<String>,
    ) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.custom_title = normalize_optional_name(custom_title);
        Ok(())
    }

    pub fn set_tab_cwd(&mut self, tab_id: &str, cwd: Option<String>) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.cwd = cwd;
        Ok(())
    }

    pub fn set_tab_attention(&mut self, tab_id: &str, attention: bool) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.attention = attention;
        Ok(())
    }

    /// Updates a tab's transient [`TabAgentStatus`]. Returns `Ok(true)` iff the status changed.
    pub fn set_tab_agent_status(
        &mut self,
        tab_id: &str,
        status: TabAgentStatus,
    ) -> Result<bool, StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        if tab.agent_status == status {
            return Ok(false);
        }
        tab.agent_status = status;
        Ok(true)
    }

    /// Updates a tab's transient [`TabAgentStatus`] and [`PaneRuntimeStatus`].
    /// Returns `Ok(true)` iff either field changed.
    pub fn set_tab_status(
        &mut self,
        tab_id: &str,
        agent_status: TabAgentStatus,
        runtime_status: PaneRuntimeStatus,
    ) -> Result<bool, StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        if tab.agent_status == agent_status && tab.runtime_status == runtime_status {
            return Ok(false);
        }
        tab.agent_status = agent_status;
        tab.runtime_status = runtime_status;
        Ok(true)
    }

    pub fn set_tab_size(&mut self, tab_id: &str, cols: u16, rows: u16) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.cols = if cols == 0 { MIN_COLS } else { cols };
        tab.rows = if rows == 0 { MIN_ROWS } else { rows };
        Ok(())
    }

    pub fn reorder_tab(
        &mut self,
        ws_id: &str,
        tab_id: &str,
        new_index: usize,
    ) -> Result<(), StoreError> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|w| w.id == ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(ws_id.to_string()))?;

        let old_index = ws
            .tab_ids
            .iter()
            .position(|id| id == tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;

        if new_index >= ws.tab_ids.len() {
            return Err(StoreError::InvalidIndex);
        }

        let moved = ws.tab_ids.remove(old_index);
        ws.tab_ids.insert(new_index, moved);
        self.bump_activity(ws_id);
        Ok(())
    }

    /// Moves an existing tab into `target_ws_id`, appending it at the end of the target
    /// workspace's `tab_ids`, setting `target_ws.last_active_tab_id = Some(tab_id)`, and
    /// updating `src_ws.last_active_tab_id` to an adjacent remaining tab (or `None` when empty).
    ///
    /// Returns `Ok(false)` without mutating state if `tab_id` is already in `target_ws_id`.
    pub fn move_tab_to_workspace(
        &mut self,
        tab_id: &str,
        target_ws_id: &str,
    ) -> Result<bool, StoreError> {
        let src_ws_id = self
            .tabs
            .get(tab_id)
            .map(|t| t.workspace_id.clone())
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;

        let target_ws_idx = self
            .workspaces
            .iter()
            .position(|w| w.id == target_ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(target_ws_id.to_string()))?;

        if src_ws_id == target_ws_id {
            return Ok(false);
        }

        let src_ws_idx = self
            .workspaces
            .iter()
            .position(|w| w.id == src_ws_id)
            .ok_or(StoreError::WorkspaceNotFound(src_ws_id))?;

        {
            let src_ws = &mut self.workspaces[src_ws_idx];
            let pos = src_ws.tab_ids.iter().position(|id| id == tab_id);
            if let Some(p) = pos {
                src_ws.tab_ids.remove(p);
            }
            if src_ws.tab_ids.is_empty() {
                src_ws.last_active_tab_id = None;
            } else if src_ws.last_active_tab_id.as_deref() == Some(tab_id)
                || src_ws.last_active_tab_id.is_none()
            {
                let next_idx = pos.unwrap_or(0).min(src_ws.tab_ids.len() - 1);
                src_ws.last_active_tab_id = Some(src_ws.tab_ids[next_idx].clone());
            }
        }

        {
            let target_ws = &mut self.workspaces[target_ws_idx];
            if !target_ws.tab_ids.iter().any(|id| id == tab_id) {
                target_ws.tab_ids.push(tab_id.to_string());
            }
            target_ws.last_active_tab_id = Some(tab_id.to_string());
        }

        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.workspace_id = target_ws_id.to_string();
        }
        self.bump_activity(target_ws_id);
        Ok(true)
    }

    /// Atomically persists ALL workspaces (including unnamed and 0-tab empty workspaces),
    /// active workspace ID, and per-tab metadata (`cols`, `rows`, `cwd`, `title`, `custom_title`)
    /// to `<history_dir>/state.json`.
    pub fn save_all_state(&self, path: &Path, active_workspace_id: Option<&str>) -> io::Result<()> {
        let active_ws = active_workspace_id
            .filter(|id| self.workspace(id).is_some())
            .map(str::to_string);
        let persisted = PersistedState {
            version: STATE_PERSISTENCE_VERSION,
            active_workspace_id: active_ws,
            workspaces: self
                .workspaces
                .iter()
                .map(|ws| {
                    let tabs = ws
                        .tab_ids
                        .iter()
                        .filter_map(|tid| self.tabs.get(tid))
                        .map(PersistedTab::from_tab_meta)
                        .collect();
                    PersistedWorkspace {
                        id: ws.id.clone(),
                        name: normalize_optional_name(ws.name.clone()),
                        color: normalize_workspace_color(Some(ws.color.clone())),
                        icon: normalize_workspace_icon_id(&ws.icon).to_string(),
                        last_active_tab_id: ws.last_active_tab_id.clone(),
                        tabs,
                    }
                })
                .collect(),
        };

        let bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(path, &bytes)
    }

    /// Loads ALL persisted workspaces (named, unnamed, and 0-tab empty) and the active workspace ID
    /// from `state.json`. Returns `(WorkspaceStore::new_empty(), None)` if `path` does not exist.
    ///
    /// Validates every restored tab ID with `is_safe_tab_id`; any unsafe tab ID is replaced with
    /// a fresh RFC 4122 UUIDv4 (and `last_active_tab_id` is remapped accordingly).
    pub fn load_all_state(path: &Path) -> io::Result<(Self, Option<WorkspaceId>)> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Self::new_empty(), None)),
            Err(e) => return Err(e),
        };

        let persisted: PersistedState = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self::from_persisted_state(persisted, false))
    }

    /// One-time migration from legacy `<state_dir>/workspaces.json` to `<history_dir>/state.json`.
    ///
    /// - If `state_path` already exists or `legacy_path` does not exist, returns `Ok(false)`.
    /// - Otherwise loads legacy named workspaces, validates/sanitizes all tab IDs (preserving safe
    ///   legacy IDs like `tab-xxxx-yyyy`, replacing unsafe IDs with fresh UUIDv4), writes
    ///   `state_path` atomically, and returns `Ok(true)`.
    pub fn migrate_legacy_workspaces_json(
        legacy_path: &Path,
        state_path: &Path,
    ) -> io::Result<bool> {
        if state_path.exists() || !legacy_path.exists() {
            return Ok(false);
        }
        let store = Self::load_named_workspaces(legacy_path)?;
        let active_ws = store.workspaces.first().map(|w| w.id.as_str());
        store.save_all_state(state_path, active_ws)?;
        Ok(true)
    }

    /// Atomically persists ONLY named workspaces (with their ordered tabs, custom titles, and cwds) to JSON.
    pub fn save_named_workspaces(&self, path: &Path) -> io::Result<()> {
        let persisted = PersistedState {
            version: PERSISTENCE_VERSION,
            active_workspace_id: None,
            workspaces: self
                .workspaces
                .iter()
                .filter_map(|ws| {
                    let name = ws
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())?;
                    let tabs = ws
                        .tab_ids
                        .iter()
                        .filter_map(|tid| self.tabs.get(tid))
                        .map(PersistedTab::from_tab_meta)
                        .collect();
                    Some(PersistedWorkspace {
                        id: ws.id.clone(),
                        name: Some(name.to_string()),
                        color: ws.color.clone(),
                        icon: normalize_workspace_icon_id(&ws.icon).to_string(),
                        last_active_tab_id: ws.last_active_tab_id.clone(),
                        tabs,
                    })
                })
                .collect(),
        };

        let bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_bytes(path, &bytes)
    }

    /// Loads persisted named workspaces from JSON. Returns an empty store if `path` does not exist.
    pub fn load_named_workspaces(path: &Path) -> io::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new_empty()),
            Err(e) => return Err(e),
        };

        let persisted: PersistedState = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let (store, _) = Self::from_persisted_state(persisted, true);
        Ok(store)
    }

    fn from_persisted_state(
        persisted: PersistedState,
        named_only: bool,
    ) -> (Self, Option<WorkspaceId>) {
        let mut store = Self::new_empty();
        let mut seen_ws_ids = HashSet::new();
        let mut seen_tab_ids = HashSet::new();

        for pws in persisted.workspaces {
            let normalized_name = normalize_optional_name(pws.name);
            if named_only && normalized_name.is_none() {
                continue;
            }
            if pws.id.trim().is_empty() || !seen_ws_ids.insert(pws.id.clone()) {
                continue;
            }

            let mut tab_ids = Vec::with_capacity(pws.tabs.len());
            let mut remapped_last_active = pws.last_active_tab_id.clone();
            for pt in pws.tabs {
                let raw_id = pt.id;
                let sanitized_id = if is_safe_tab_id(&raw_id) {
                    if !seen_tab_ids.insert(raw_id.clone()) {
                        continue;
                    }
                    raw_id
                } else {
                    let mut fresh = generate_tab_uuid_v4();
                    while !seen_tab_ids.insert(fresh.clone()) {
                        fresh = generate_tab_uuid_v4();
                    }
                    if remapped_last_active.as_deref() == Some(raw_id.as_str()) {
                        remapped_last_active = Some(fresh.clone());
                    }
                    fresh
                };

                let cols = if pt.cols == 0 { MIN_COLS } else { pt.cols };
                let rows = if pt.rows == 0 { MIN_ROWS } else { pt.rows };
                let initial_title = normalize_optional_name(pt.initial_title);
                let tab = TabMeta {
                    id: sanitized_id.clone(),
                    workspace_id: pws.id.clone(),
                    title: pt
                        .title
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| {
                            initial_title
                                .clone()
                                .unwrap_or_else(|| DEFAULT_TAB_TITLE.to_string())
                        }),
                    initial_title,
                    custom_title: normalize_optional_name(pt.custom_title),
                    cwd: pt.cwd,
                    shell: None,
                    exit_state: TabExitState::Running,
                    attention: false,
                    agent_status: TabAgentStatus::None,
                    runtime_status: PaneRuntimeStatus::default(),
                    cols,
                    rows,
                };
                tab_ids.push(sanitized_id.clone());
                store.tabs.insert(sanitized_id, tab);
            }

            let last_active_tab_id = remapped_last_active
                .filter(|tid| tab_ids.iter().any(|id| id == tid))
                .or_else(|| tab_ids.last().cloned());

            let ws_id = pws.id.clone();
            store.workspaces.push(Workspace {
                id: pws.id,
                name: normalized_name,
                color: normalize_workspace_color(Some(pws.color)),
                icon: normalize_workspace_icon_id(&pws.icon).to_string(),
                tab_ids,
                last_active_tab_id,
            });
            store.bump_activity(&ws_id);
        }

        let active_ws = persisted
            .active_workspace_id
            .filter(|id| store.workspace(id).is_some());
        (store, active_ws)
    }

    fn bump_activity(&mut self, ws_id: &str) {
        self.tick_counter = self.tick_counter.wrapping_add(1);
        self.activity_ticks
            .insert(ws_id.to_string(), self.tick_counter);
    }

    fn next_tab_id(&self) -> String {
        loop {
            let id = generate_tab_uuid_v4();
            if !self.tabs.contains_key(&id) && !self.workspaces.iter().any(|w| w.id == id) {
                return id;
            }
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        loop {
            self.id_seq = self.id_seq.wrapping_add(1);
            let mut rnd = [0u8; 6];
            let _ = getrandom::fill(&mut rnd);
            let id = format!(
                "{prefix}-{:04x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                self.id_seq & 0xffff,
                rnd[0],
                rnd[1],
                rnd[2],
                rnd[3],
                rnd[4],
                rnd[5],
            );
            if !self.workspaces.iter().any(|w| w.id == id) && !self.tabs.contains_key(&id) {
                return id;
            }
        }
    }
}

fn normalize_workspace_color(color: Option<String>) -> String {
    color
        .and_then(|c| {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .unwrap_or_else(|| DEFAULT_WORKSPACE_COLOR.to_string())
}
