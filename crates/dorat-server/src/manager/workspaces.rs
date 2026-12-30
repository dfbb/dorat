use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dorat_core::config::effective_scrollback_max_bytes;
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::history_format::{CheckpointHeader, encode_checkpoint};
use dorat_core::protocol::{ServerControl, TabGridSize};
use dorat_core::workspace::{TabId, TabMeta, Workspace, WorkspaceId};

use crate::closed_tabs::{ClosedTabEntry, is_remote_or_multiplexer_process};
use crate::history::CaptureOutcome;
use crate::session::TabSession;

use super::{DEFAULT_CELL_H_PX, DEFAULT_CELL_W_PX, ServerManager, resolve_default_home_cwd};

impl ServerManager {
    pub fn active_workspace_id(&self) -> Option<WorkspaceId> {
        let candidate = self
            .active_workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        candidate
            .filter(|id| store.workspace(id).is_some())
            .or_else(|| store.workspaces().first().map(|w| w.id.clone()))
    }

    /// Returns current workspaces, ordered tabs (enriched with each tab's live shell executable),
    /// and per-tab grid sizes.
    pub fn workspaces_snapshot(
        &self,
    ) -> (Vec<Workspace>, Vec<TabMeta>, BTreeMap<TabId, TabGridSize>) {
        let (workspaces, mut tabs) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            (store.workspaces().to_vec(), store.tabs())
        };
        let cfg_shell = self
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shell
            .clone();
        let (tab_sizes, tab_shells): (BTreeMap<TabId, TabGridSize>, HashMap<TabId, String>) = {
            let map = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            let mut sizes = BTreeMap::new();
            let mut shells = HashMap::new();
            for (id, sess) in map.iter() {
                sizes.insert(id.clone(), sess.size());
                if let Some(exe) = sess.shell_exe() {
                    shells.insert(id.clone(), exe);
                }
            }
            (sizes, shells)
        };
        for tab in &mut tabs {
            if let Some(exe) = tab_shells.get(&tab.id) {
                tab.shell = Some(exe.clone());
            } else if tab.shell.is_none() {
                tab.shell = cfg_shell.clone();
            }
        }
        (workspaces, tabs, tab_sizes)
    }

    pub(super) fn resolve_default_auto_attach_tab_id(&self) -> Option<TabId> {
        let active_ws_id = self.active_workspace_id()?;
        let tab_id = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let ws = store.workspace(&active_ws_id)?;
            if let Some(last) = ws.last_active_tab_id.as_deref()
                && ws.tab_ids.iter().any(|id| id == last)
            {
                Some(last.to_string())
            } else {
                ws.tab_ids.first().cloned()
            }
        }?;
        self.tab_session(&tab_id).map(|_| tab_id)
    }

    /// Captures a manually closed local tab into a pure-value plaintext `DCKP` snapshot for
    /// [`ClosedLocalTabs`], excluding tabs launched with an `initial_command` or running a
    /// remote/multiplexer process (Blueprint P1-1, P1-2, P1-4).
    pub(super) fn capture_closed_local_tab(&self, tab_id: &str) -> Option<ClosedTabEntry> {
        let tab = self.tab_session(tab_id)?;
        if tab.was_launched_with_initial_command() {
            return None;
        }

        let (meta, tab_index) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let meta = store.tab(tab_id)?.clone();
            let idx = store
                .workspace(&meta.workspace_id)
                .and_then(|ws| ws.tab_ids.iter().position(|id| id == tab_id))
                .unwrap_or(0);
            (meta, idx)
        };

        // Check both live foreground process AND cached PaneRuntimeStatus for remote/multiplexer tools.
        // Pass `is_remote_or_multiplexer_process` (not `&|_| true`) so Windows BFS specifically
        // locates remote/multiplexer descendants rather than stopping at the shallowest child.
        if let Some(fg) = tab.foreground_process(&is_remote_or_multiplexer_process)
            && is_remote_or_multiplexer_process(&fg.name)
        {
            return None;
        }
        if meta
            .runtime_status
            .foreground_process
            .as_deref()
            .is_some_and(is_remote_or_multiplexer_process)
        {
            return None;
        }

        // Sample latest CWD if live, or hydrate (and decrypt via history_cipher_provider) if dormant
        // BEFORE capturing primary-screen checkpoint and deleting on-disk history files (P1-1).
        let latest_cwd = if tab.is_dormant() {
            tab.hydrate_for_checkpoint_capture();
            meta.cwd.clone()
        } else {
            self.sample_tab_foreground_cwd(tab_id, false);
            self.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tab(tab_id)
                .and_then(|t| t.cwd.clone())
                .or(meta.cwd)
        };

        let screen_max_lines = self.config().history.screen_max_lines;
        let size = tab.size();
        let scrollback_ckpt = match tab.capture_primary_checkpoint(screen_max_lines, true) {
            CaptureOutcome::Captured(ckpt) if !ckpt.replay.is_empty() => {
                let header = CheckpointHeader {
                    cols: ckpt.cols,
                    rows: ckpt.rows,
                    max_lines: ckpt.max_lines,
                    last_seq: ckpt.last_seq,
                };
                // Blueprint P1-1: ClosedLocalTabs ALWAYS stores plaintext DCKP (`flags == 0x00`).
                encode_checkpoint(&header, &ckpt.replay).unwrap_or_default()
            }
            _ => Vec::new(),
        };

        Some(ClosedTabEntry {
            entry_id: 0,
            workspace_id: meta.workspace_id,
            tab_index,
            custom_title: meta.custom_title,
            cwd: latest_cwd,
            cols: size.cols,
            rows: size.rows,
            scrollback_ckpt,
        })
    }

    pub(super) async fn handle_reopen_closed_tab(
        self: &Arc<Self>,
        client_id: u64,
        requested_workspace_id: Option<WorkspaceId>,
        cols: Option<u16>,
        rows: Option<u16>,
        cell_w_px: Option<u32>,
        cell_h_px: Option<u32>,
    ) {
        // Serialize concurrent ReopenClosedTab requests to preserve strict LIFO and peek-before-pop.
        let _reopen_guard = self.reopen_lock.lock().await;

        let Some(entry) = self
            .closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peek()
            .cloned()
        else {
            return;
        };

        let (target_ws_id, insert_index) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.workspace(&entry.workspace_id).is_some() {
                (entry.workspace_id.clone(), Some(entry.tab_index))
            } else if let Some(ref req_ws) = requested_workspace_id
                && store.workspace(req_ws).is_some()
            {
                (req_ws.clone(), None)
            } else if let Some(active_ws) = self
                .active_workspace_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|id| store.workspace(id).is_some())
            {
                (active_ws.clone(), None)
            } else if let Some(first_ws) = store.workspaces().first() {
                (first_ws.id.clone(), None)
            } else {
                return;
            }
        };

        let effective_cwd = entry
            .cwd
            .clone()
            .filter(|c| Path::new(c).is_dir())
            .or_else(resolve_default_home_cwd);

        let size = TabGridSize {
            cols: cols.unwrap_or(entry.cols).max(MIN_COLS),
            rows: rows.unwrap_or(entry.rows).max(MIN_ROWS),
            cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
            cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
        };

        let tab_id = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            match store.create_tab_at(&target_ws_id, effective_cwd.clone(), insert_index) {
                Ok(tid) => {
                    let _ = store.set_tab_size(&tid, size.cols, size.rows);
                    if let Some(ref title) = entry.custom_title {
                        let _ = store.set_tab_custom_title(&tid, Some(title.clone()));
                    }
                    tid
                }
                Err(e) => {
                    self.send_error_to(client_id, "store_error", e.to_string());
                    return;
                }
            }
        };

        let cfg = self.config();
        let vt_theme = self.resolve_vt_theme(&cfg);
        let effective_sb = effective_scrollback_max_bytes(&cfg);
        let tab = match TabSession::new(
            tab_id.clone(),
            size,
            effective_sb,
            cfg.history.screen_max_lines,
            &vt_theme,
            Some(self.history_writer.clone()),
        ) {
            Ok(t) => t,
            Err(e) => {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.close_tab(&tab_id);
                self.send_error_to(client_id, "spawn_failed", e.to_string());
                return;
            }
        };
        tab.apply_perception_config(
            cfg.high_output_threshold_bytes_per_sec,
            cfg.tasks.clone(),
            cfg.notifications.include_prompt_summary,
        );

        // Silently replay plaintext DCKP scrollback BEFORE spawning fresh shell PTY so zero
        // phantom query responses can ever hit the new PTY.
        if !entry.scrollback_ckpt.is_empty()
            && let Err(e) = tab.seed_reopened_checkpoint(&entry.scrollback_ckpt, size)
        {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to replay closed-tab scrollback checkpoint; continuing with fresh shell"
            );
        }

        let pty_gen = tab.next_pty_gen();
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab_id.clone(), Arc::clone(&tab));

        if let Err(e) = self.spawn_pty_for_tab(
            &tab,
            pty_gen,
            cfg.shell,
            Vec::new(),
            effective_cwd.map(PathBuf::from),
            None,
        ) {
            self.tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tab_id);
            {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.close_tab(&tab_id);
            }
            self.history_writer.remove_tab_dir(&tab_id).await;
            self.send_error_to(client_id, "spawn_failed", e.to_string());
            // Reopen-before-pop: leave top entry intact on spawn failure.
            return;
        }

        // Atomic pop ONLY after tab creation + replay + PTY spawn succeed.
        let remaining_closed_count = {
            let mut stack = self.closed_tabs.lock().unwrap_or_else(|e| e.into_inner());
            let _ = stack.pop_matching(entry.entry_id);
            stack.len()
        };

        // Blueprint P1-1 + Audit P1-02: persist crash-safe baseline checkpoint ONLY when disk
        // history writing is actively enabled (never write plaintext while encryption is paused).
        if self.history_writer.is_enabled() && !entry.scrollback_ckpt.is_empty() {
            self.history_writer.compact_tab(&tab_id, true).await;
        }

        self.set_active_workspace_id(Some(target_ws_id.clone()));
        self.mark_state_dirty();
        self.persist_state_now();
        self.broadcast_state_snapshot();

        // Blueprint P1-2: unicast TabReopened strictly to the requesting client.
        self.send_control_to(
            client_id,
            &ServerControl::TabReopened {
                workspace_id: target_ws_id,
                tab_id,
                closed_tab_count: remaining_closed_count,
            },
        );
    }

    pub(super) fn set_active_workspace_id(&self, ws_id: Option<WorkspaceId>) {
        let mut active = self
            .active_workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *active != ws_id {
            *active = ws_id;
            self.mark_state_dirty();
        }
    }

    pub(super) fn mark_state_dirty(&self) {
        self.state_version.fetch_add(1, Ordering::Release);
    }

    pub(super) fn schedule_state_persist(&self) {
        self.mark_state_dirty();
        self.history_writer.schedule_state_save();
    }

    pub(super) fn persist_state_now(&self) {
        let _save_guard = self
            .state_save_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = self.state_path();
        let target_ver = self.state_version.load(Ordering::Acquire);
        if self.persisted_state_version.load(Ordering::Acquire) >= target_ver && path.exists() {
            return;
        }
        let store_snapshot = {
            self.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        let active_ws = {
            let active = self
                .active_workspace_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            active
                .filter(|id| store_snapshot.workspace(id).is_some())
                .or_else(|| store_snapshot.workspaces().first().map(|w| w.id.clone()))
        };
        if let Err(e) = store_snapshot.save_all_state(&path, active_ws.as_deref()) {
            tracing::warn!(error = %e, path = %path.display(), "failed to persist state.json");
        } else {
            self.persisted_state_version
                .store(target_ver, Ordering::Release);
        }
    }

}
