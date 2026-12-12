use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::icons::{DEFAULT_WORKSPACE_ICON_ID, normalize_workspace_icon_id};

pub type WorkspaceId = String;
pub type TabId = String;

const DEFAULT_WORKSPACE_COLOR: &str = "#89b4fa";
const DEFAULT_TAB_TITLE: &str = "Terminal";
const PERSISTENCE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabExitState {
    Running,
    ExitedAbnormal { code: i32, signal: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMeta {
    pub id: TabId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub custom_title: Option<String>,
    pub cwd: Option<String>,
    pub exit_state: TabExitState,
    pub attention: bool,
}

impl TabMeta {
    pub fn display_title(&self) -> &str {
        self.custom_title.as_deref().unwrap_or(&self.title)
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

/// Outcome of closing a tab (Decision 1A).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseTabOutcome {
    KeptWorkspace {
        workspace_id: WorkspaceId,
        next_tab_id: Option<TabId>,
    },
    DeletedUnnamedWorkspace {
        deleted_id: WorkspaceId,
        fallback_workspace_id: Option<WorkspaceId>,
    },
}

/// Errors produced by `WorkspaceStore` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    #[error("workspace not found: {0}")]
    WorkspaceNotFound(String),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    version: u32,
    workspaces: Vec<PersistedWorkspace>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedWorkspace {
    id: WorkspaceId,
    name: String,
    color: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    last_active_tab_id: Option<TabId>,
    #[serde(default)]
    tabs: Vec<PersistedTab>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTab {
    id: TabId,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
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

    pub fn create_workspace(
        &mut self,
        name: Option<String>,
        color: String,
        icon: String,
    ) -> (WorkspaceId, TabId) {
        let ws_id = self.next_id("ws");
        let tab_id = self.next_id("tab");

        let tab = TabMeta {
            id: tab_id.clone(),
            workspace_id: ws_id.clone(),
            title: DEFAULT_TAB_TITLE.to_string(),
            custom_title: None,
            cwd: None,
            exit_state: TabExitState::Running,
            attention: false,
        };
        let ws = Workspace {
            id: ws_id.clone(),
            name: normalize_optional_name(name),
            color,
            icon: normalize_workspace_icon_id(&icon).to_string(),
            tab_ids: vec![tab_id.clone()],
            last_active_tab_id: Some(tab_id.clone()),
        };

        self.workspaces.push(ws);
        self.tabs.insert(tab_id.clone(), tab);
        self.bump_activity(&ws_id);

        (ws_id, tab_id)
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

    pub fn delete_workspace(&mut self, id: &str) -> Result<Vec<TabId>, StoreError> {
        let idx = self
            .workspaces
            .iter()
            .position(|w| w.id == id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(id.to_string()))?;
        let removed = self.workspaces.remove(idx);
        self.activity_ticks.remove(&removed.id);
        for tab_id in &removed.tab_ids {
            self.tabs.remove(tab_id);
        }
        Ok(removed.tab_ids)
    }

    pub fn create_tab(&mut self, ws_id: &str, cwd: Option<String>) -> Result<TabId, StoreError> {
        let ws_idx = self
            .workspaces
            .iter()
            .position(|w| w.id == ws_id)
            .ok_or_else(|| StoreError::WorkspaceNotFound(ws_id.to_string()))?;

        let tab_id = self.next_id("tab");
        let tab = TabMeta {
            id: tab_id.clone(),
            workspace_id: ws_id.to_string(),
            title: DEFAULT_TAB_TITLE.to_string(),
            custom_title: None,
            cwd,
            exit_state: TabExitState::Running,
            attention: false,
        };

        let ws = &mut self.workspaces[ws_idx];
        ws.tab_ids.push(tab_id.clone());
        ws.last_active_tab_id = Some(tab_id.clone());
        self.tabs.insert(tab_id.clone(), tab);
        self.bump_activity(ws_id);

        Ok(tab_id)
    }

    /// Closes a tab and enforces Decision 1A:
    /// - Unnamed workspace auto-deletes ONLY when its last tab closes, returning the most-recent remaining fallback workspace.
    /// - Named workspace persists even when `tab_ids` becomes empty (`next_tab_id: None`).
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

        if self.workspaces[ws_idx].is_named() {
            self.workspaces[ws_idx].last_active_tab_id = None;
            return Ok(CloseTabOutcome::KeptWorkspace {
                workspace_id,
                next_tab_id: None,
            });
        }

        // Unnamed workspace became empty: auto-delete it and compute most-recent fallback.
        let removed = self.workspaces.remove(ws_idx);
        self.activity_ticks.remove(&removed.id);
        let fallback_workspace_id = self.most_recent_workspace_id();

        Ok(CloseTabOutcome::DeletedUnnamedWorkspace {
            deleted_id: removed.id,
            fallback_workspace_id,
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
        Ok(())
    }

    pub fn set_tab_title(&mut self, tab_id: &str, title: String) -> Result<(), StoreError> {
        let tab = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| StoreError::TabNotFound(tab_id.to_string()))?;
        tab.title = title;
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

    /// Atomically persists ONLY named workspaces (with their ordered tabs, custom titles, and cwds) to JSON.
    pub fn save_named_workspaces(&self, path: &Path) -> io::Result<()> {
        let persisted = PersistedState {
            version: PERSISTENCE_VERSION,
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
                        .map(|t| PersistedTab {
                            id: t.id.clone(),
                            title: Some(t.title.clone()),
                            custom_title: t.custom_title.clone(),
                            cwd: t.cwd.clone(),
                        })
                        .collect();
                    Some(PersistedWorkspace {
                        id: ws.id.clone(),
                        name: name.to_string(),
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

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspaces.json");
        let mut rnd = [0u8; 6];
        let _ = getrandom::fill(&mut rnd);
        let tmp_name = format!(
            ".{file_name}.tmp.{}.{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3],
            rnd[4],
            rnd[5],
        );
        let tmp_path = parent.join(tmp_name);

        let write_result = (|| -> io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result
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

        let mut store = Self::new_empty();
        let mut seen_ws_ids = HashSet::new();
        let mut seen_tab_ids = HashSet::new();

        for pws in persisted.workspaces {
            let name = pws.name.trim();
            if name.is_empty() || !seen_ws_ids.insert(pws.id.clone()) {
                continue;
            }

            let mut tab_ids = Vec::with_capacity(pws.tabs.len());
            for pt in pws.tabs {
                if !seen_tab_ids.insert(pt.id.clone()) {
                    continue;
                }
                let tab = TabMeta {
                    id: pt.id.clone(),
                    workspace_id: pws.id.clone(),
                    title: pt
                        .title
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| DEFAULT_TAB_TITLE.to_string()),
                    custom_title: normalize_optional_name(pt.custom_title),
                    cwd: pt.cwd,
                    exit_state: TabExitState::Running,
                    attention: false,
                };
                tab_ids.push(pt.id.clone());
                store.tabs.insert(pt.id, tab);
            }

            let last_active_tab_id = pws
                .last_active_tab_id
                .filter(|tid| tab_ids.iter().any(|id| id == tid))
                .or_else(|| tab_ids.last().cloned());

            let ws_id = pws.id.clone();
            store.workspaces.push(Workspace {
                id: pws.id,
                name: Some(name.to_string()),
                color: pws.color,
                icon: normalize_workspace_icon_id(&pws.icon).to_string(),
                tab_ids,
                last_active_tab_id,
            });
            store.bump_activity(&ws_id);
        }

        Ok(store)
    }

    fn bump_activity(&mut self, ws_id: &str) {
        self.tick_counter = self.tick_counter.wrapping_add(1);
        self.activity_ticks
            .insert(ws_id.to_string(), self.tick_counter);
    }

    fn most_recent_workspace_id(&self) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .enumerate()
            .max_by_key(|(idx, ws)| {
                let tick = self.activity_ticks.get(&ws.id).copied().unwrap_or(0);
                (tick, *idx)
            })
            .map(|(_, ws)| ws.id.clone())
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
