use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::stages::StageState;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceId(pub Uuid);

impl WorkspaceId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for WorkspaceId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskId(pub Uuid);

impl TaskId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TaskId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct AppState {
    pub version: u32,
    pub workspaces: Vec<Workspace>,
    pub selection: Option<Selection>,
    pub window: Option<WindowGeometry>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub pane_sizes: BTreeMap<String, f32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    pub repo_path: PathBuf,
    pub tasks: Vec<Task>,
    pub expanded: bool,
}

impl Workspace {
    pub fn new(repo_path: PathBuf, name: String) -> Self {
        let main = Task {
            id: TaskId::new(),
            title: "Main".to_string(),
            kind: TaskKind::Main,
            branch: None,
            worktree: repo_path.clone(),
            issue: None,
            stage: None,
            view: View::default(),
            archived: false,
            created_at: unix_now(),
            stage_state: StageState::default(),
        };
        Self {
            id: WorkspaceId::new(),
            name,
            repo_path,
            tasks: vec![main],
            expanded: true,
        }
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub kind: TaskKind,
    pub branch: Option<String>,
    pub worktree: PathBuf,
    pub issue: Option<u64>,
    pub stage: Option<String>,
    pub view: View,
    pub archived: bool,
    pub created_at: u64,
    #[serde(default)]
    pub stage_state: StageState,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum TaskKind {
    Main,
    Feature,
    Review { number: u64 },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Agent,
    Workflow,
    Git,
    Editor,
    Terminal,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Selection {
    Terminal,
    NeedsYou,
    Board(WorkspaceId),
    MergeRequests(WorkspaceId),
    Settings,
    Task(WorkspaceId, TaskId),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_workspace_has_one_main_task_on_the_repo() {
        let repo = PathBuf::from("/tmp/repo");

        let workspace = Workspace::new(repo.clone(), "repo".to_string());

        assert_eq!(workspace.tasks.len(), 1);
        let task = &workspace.tasks[0];
        assert_eq!(task.kind, TaskKind::Main);
        assert_eq!(task.title, "Main");
        assert_eq!(task.worktree, repo);
    }

    #[test]
    fn app_state_survives_json_round_trip() {
        let workspace = Workspace::new(PathBuf::from("/tmp/repo"), "repo".to_string());
        let selection = Selection::Task(workspace.id, workspace.tasks[0].id);
        let state = AppState {
            version: 1,
            workspaces: vec![workspace],
            selection: Some(selection),
            window: Some(WindowGeometry {
                x: 10.0,
                y: 20.0,
                width: 1200.0,
                height: 800.0,
            }),
            theme: Some("Dune".to_string()),
            pane_sizes: BTreeMap::from([("sidebar".to_string(), 300.0)]),
        };

        let json = serde_json::to_string(&state).unwrap();
        let restored: AppState = serde_json::from_str(&json).unwrap();

        assert_eq!(restored, state);
    }

    #[test]
    fn a_task_saved_before_stages_loads_with_an_empty_stage_state() {
        let state = AppState {
            workspaces: vec![Workspace::new(
                PathBuf::from("/tmp/repo"),
                "repo".to_string(),
            )],
            ..AppState::default()
        };
        let mut saved = serde_json::to_value(&state).unwrap();
        saved["workspaces"][0]["tasks"][0]
            .as_object_mut()
            .unwrap()
            .remove("stage_state");

        let loaded: AppState = serde_json::from_value(saved).unwrap();

        assert_eq!(
            loaded.workspaces[0].tasks[0].stage_state,
            StageState::default()
        );
    }

    #[test]
    fn state_without_a_theme_field_loads_with_the_system_theme() {
        let json = r#"{"version":1,"workspaces":[],"selection":null,"window":null}"#;

        let state: AppState = serde_json::from_str(json).unwrap();

        assert_eq!(state.theme, None);
    }

    #[test]
    fn state_without_pane_sizes_loads_with_none_saved() {
        let json = r#"{"version":1,"workspaces":[],"selection":null,"window":null}"#;

        let state: AppState = serde_json::from_str(json).unwrap();

        assert!(state.pane_sizes.is_empty());
    }
}
