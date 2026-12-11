// Wave 1 Task 3: shared data types stubbed in Wave 0 so Wave 1 protocol worker compiles cleanly.
use serde::{Deserialize, Serialize};

pub type WorkspaceId = String;
pub type TabId = String;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabExitState {
    Running,
    ExitedAbnormal {
        code: i32,
        signal: Option<String>,
    },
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: Option<String>,
    pub color: String,
    pub icon: String,
    pub tab_ids: Vec<TabId>,
    pub last_active_tab_id: Option<TabId>,
}
