use std::path::PathBuf;

use crate::model::{
    AppState, Selection, Task, TaskId, TaskKind, View, Workspace, WorkspaceId, unix_now,
};
use crate::provider::{MergeRequest, closing_issue};
use crate::stages::StageState;

pub const PLAN_STAGE: &str = "Plan";

pub fn workspace(state: &AppState, workspace: WorkspaceId) -> Option<&Workspace> {
    state.workspaces.iter().find(|w| w.id == workspace)
}

pub fn workspace_mut(state: &mut AppState, workspace: WorkspaceId) -> Option<&mut Workspace> {
    state.workspaces.iter_mut().find(|w| w.id == workspace)
}

pub fn add_workspace(state: &mut AppState, repo_path: PathBuf, name: String) -> WorkspaceId {
    let id = match state.workspaces.iter().find(|w| w.repo_path == repo_path) {
        Some(workspace) => workspace.id,
        None => {
            let workspace = Workspace::new(repo_path, name);
            let id = workspace.id;
            state.workspaces.push(workspace);
            id
        }
    };
    state.selection = main_selection(state, id);
    id
}

pub fn remove_workspace(state: &mut AppState, workspace: WorkspaceId) {
    state.workspaces.retain(|w| w.id != workspace);
    fix_selection(state);
}

pub fn add_task(state: &mut AppState, workspace: WorkspaceId, task: Task) {
    let Some(target) = workspace_mut(state, workspace) else {
        return;
    };
    let task_id = task.id;
    target.tasks.push(task);
    state.selection = Some(Selection::Task(workspace, task_id));
}

pub fn new_feature_task(
    title: String,
    branch: String,
    worktree: PathBuf,
    issue: Option<u64>,
) -> Task {
    Task {
        id: TaskId::new(),
        title,
        kind: TaskKind::Feature,
        branch: Some(branch),
        worktree,
        issue,
        stage: issue.map(|_| PLAN_STAGE.to_string()),
        view: View::Agent,
        archived: false,
        created_at: unix_now(),
        stage_state: StageState::default(),
    }
}

pub fn task_for_branch(state: &AppState, workspace: WorkspaceId, branch: &str) -> Option<TaskId> {
    self::workspace(state, workspace)?
        .tasks
        .iter()
        .find(|t| t.kind != TaskKind::Main && !t.archived && t.branch.as_deref() == Some(branch))
        .map(|t| t.id)
}

pub fn task_for_issue(state: &AppState, workspace: WorkspaceId, id: u64) -> Option<TaskId> {
    self::workspace(state, workspace)?
        .tasks
        .iter()
        .find(|t| t.kind == TaskKind::Feature && !t.archived && t.issue == Some(id))
        .map(|t| t.id)
}

pub fn task_for_issue_or_branch(
    state: &AppState,
    workspace: WorkspaceId,
    id: u64,
    branch: &str,
) -> Option<TaskId> {
    task_for_issue(state, workspace, id).or_else(|| task_for_branch(state, workspace, branch))
}

pub fn issue_for_mr(state: &AppState, workspace: WorkspaceId, mr: &MergeRequest) -> Option<u64> {
    task_for_branch(state, workspace, &mr.source_branch)
        .and_then(|task| find_task(state, task)?.1.issue)
        .or_else(|| closing_issue(&mr.body))
}

pub fn new_review_task(number: u64, title: &str, worktree: PathBuf) -> Task {
    Task {
        id: TaskId::new(),
        title: format!("Review !{number} {title}"),
        kind: TaskKind::Review { number },
        branch: None,
        worktree,
        issue: None,
        stage: None,
        view: View::Agent,
        archived: false,
        created_at: unix_now(),
        stage_state: StageState::default(),
    }
}

pub fn review_task_for(state: &AppState, workspace: WorkspaceId, number: u64) -> Option<TaskId> {
    self::workspace(state, workspace)?
        .tasks
        .iter()
        .find(|t| !t.archived && t.kind == TaskKind::Review { number })
        .map(|t| t.id)
}

pub fn archive_task(state: &mut AppState, workspace: WorkspaceId, task: TaskId) {
    if let Some(target) = task_mut(state, workspace, task) {
        target.archived = true;
    }
    if state.selection == Some(Selection::Task(workspace, task)) {
        state.selection = main_selection(state, workspace);
    }
}

pub fn delete_task(state: &mut AppState, workspace: WorkspaceId, task: TaskId) {
    if let Some(target) = workspace_mut(state, workspace) {
        target.tasks.retain(|t| t.id != task);
    }
    if state.selection == Some(Selection::Task(workspace, task)) {
        state.selection = main_selection(state, workspace);
    }
}

pub fn workspace_for_selection(state: &AppState) -> Option<WorkspaceId> {
    let selected = match state.selection {
        Some(Selection::Board(id) | Selection::MergeRequests(id) | Selection::Task(id, _)) => {
            Some(id)
        }
        _ => None,
    };
    selected
        .filter(|id| state.workspaces.iter().any(|w| w.id == *id))
        .or_else(|| state.workspaces.first().map(|w| w.id))
}

pub fn set_selected_view(state: &mut AppState, view: View) -> bool {
    let Some(Selection::Task(workspace, task)) = state.selection else {
        return false;
    };
    let Some(target) = task_mut(state, workspace, task) else {
        return false;
    };
    target.view = view;
    true
}

pub fn selected_task(state: &AppState) -> Option<(&Workspace, &Task)> {
    let Some(Selection::Task(workspace, task)) = state.selection else {
        return None;
    };
    let workspace = self::workspace(state, workspace)?;
    let task = workspace.tasks.iter().find(|t| t.id == task)?;
    Some((workspace, task))
}

pub fn fix_selection(state: &mut AppState) {
    let has_workspace = |id: WorkspaceId| workspace(state, id).is_some();
    let valid = match state.selection {
        Some(Selection::Terminal | Selection::NeedsYou | Selection::Settings) => true,
        Some(Selection::Board(id) | Selection::MergeRequests(id)) => has_workspace(id),
        Some(Selection::Task(..)) => selected_task(state).is_some_and(|(_, task)| !task.archived),
        None => false,
    };
    if valid {
        return;
    }
    state.selection = state
        .workspaces
        .first()
        .and_then(|w| main_selection(state, w.id));
}

pub fn task_mut(state: &mut AppState, workspace: WorkspaceId, task: TaskId) -> Option<&mut Task> {
    state
        .workspaces
        .iter_mut()
        .filter(|w| w.id == workspace)
        .flat_map(|w| w.tasks.iter_mut())
        .find(|t| t.id == task)
}

pub fn find_task(state: &AppState, task: TaskId) -> Option<(&Workspace, &Task)> {
    state
        .workspaces
        .iter()
        .find_map(|w| Some((w, w.tasks.iter().find(|t| t.id == task)?)))
}

pub fn task_branches(workspace: &Workspace) -> Vec<String> {
    workspace
        .tasks
        .iter()
        .filter_map(|t| t.branch.clone())
        .collect()
}

fn main_selection(state: &AppState, workspace: WorkspaceId) -> Option<Selection> {
    let main = self::workspace(state, workspace)?
        .tasks
        .iter()
        .find(|t| t.kind == TaskKind::Main)?;
    Some(Selection::Task(workspace, main.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature_task(title: &str) -> Task {
        Task {
            id: TaskId::new(),
            title: title.to_string(),
            kind: TaskKind::Feature,
            branch: Some(format!("feat/{title}")),
            worktree: PathBuf::from(format!("/wt/{title}")),
            issue: None,
            stage: None,
            view: View::Agent,
            archived: false,
            created_at: 0,
            stage_state: StageState::default(),
        }
    }

    fn main_of(state: &AppState, workspace: WorkspaceId) -> TaskId {
        self::workspace(state, workspace).unwrap().tasks[0].id
    }

    #[test]
    fn adding_a_workspace_selects_its_main() {
        let mut state = AppState::default();

        let id = add_workspace(&mut state, PathBuf::from("/repo"), "repo".to_string());

        assert_eq!(state.workspaces.len(), 1);
        assert_eq!(
            state.selection,
            Some(Selection::Task(id, main_of(&state, id)))
        );
    }

    #[test]
    fn adding_a_known_repo_again_selects_it_without_a_duplicate() {
        let mut state = AppState::default();
        let first = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());

        let again = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());

        assert_eq!(again, first);
        assert_eq!(state.workspaces.len(), 2);
        assert_eq!(
            state.selection,
            Some(Selection::Task(first, main_of(&state, first)))
        );
    }

    #[test]
    fn removing_the_selected_workspace_selects_another_main() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());

        remove_workspace(&mut state, b);

        assert_eq!(state.workspaces.len(), 1);
        assert_eq!(
            state.selection,
            Some(Selection::Task(a, main_of(&state, a)))
        );
    }

    #[test]
    fn removing_the_last_workspace_clears_the_selection() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());

        remove_workspace(&mut state, a);

        assert!(state.workspaces.is_empty());
        assert_eq!(state.selection, None);
    }

    #[test]
    fn removing_another_workspace_keeps_the_selection() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());
        state.selection = Some(Selection::Settings);

        remove_workspace(&mut state, a);

        assert_eq!(state.workspaces[0].id, b);
        assert_eq!(state.selection, Some(Selection::Settings));
    }

    #[test]
    fn a_workspace_is_found_by_its_id() {
        let mut state = AppState::default();
        add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());

        assert_eq!(workspace(&state, b).map(|w| w.name.as_str()), Some("b"));
        assert!(workspace(&state, WorkspaceId::new()).is_none());
    }

    #[test]
    fn adding_a_task_appends_and_selects_it() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let task = feature_task("login");
        let task_id = task.id;

        add_task(&mut state, ws, task);

        assert_eq!(state.workspaces[0].tasks.len(), 2);
        assert_eq!(state.selection, Some(Selection::Task(ws, task_id)));
    }

    #[test]
    fn archiving_the_selected_task_selects_the_workspace_main() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let task = feature_task("login");
        let task_id = task.id;
        add_task(&mut state, ws, task);

        archive_task(&mut state, ws, task_id);

        assert!(state.workspaces[0].tasks[1].archived);
        assert_eq!(
            state.selection,
            Some(Selection::Task(ws, main_of(&state, ws)))
        );
    }

    #[test]
    fn archiving_another_task_keeps_the_selection() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let task = feature_task("login");
        let task_id = task.id;
        add_task(&mut state, ws, task);
        state.selection = Some(Selection::NeedsYou);

        archive_task(&mut state, ws, task_id);

        assert_eq!(state.selection, Some(Selection::NeedsYou));
    }

    #[test]
    fn deleting_the_selected_task_removes_it_and_selects_the_workspace_main() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let kept = feature_task("kept");
        let kept_id = kept.id;
        add_task(&mut state, ws, kept);
        let task = feature_task("login");
        let task_id = task.id;
        add_task(&mut state, ws, task);

        delete_task(&mut state, ws, task_id);

        let ids: Vec<TaskId> = state.workspaces[0].tasks.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![main_of(&state, ws), kept_id]);
        assert_eq!(
            state.selection,
            Some(Selection::Task(ws, main_of(&state, ws)))
        );
    }

    #[test]
    fn deleting_another_task_keeps_the_selection() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let task = feature_task("login");
        let task_id = task.id;
        add_task(&mut state, ws, task);
        state.selection = Some(Selection::Board(ws));

        delete_task(&mut state, ws, task_id);

        assert_eq!(state.workspaces[0].tasks.len(), 1);
        assert_eq!(state.selection, Some(Selection::Board(ws)));
    }

    #[test]
    fn workspace_for_selection_follows_the_selected_entry() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());

        assert_eq!(workspace_for_selection(&state), Some(b));
        state.selection = Some(Selection::MergeRequests(a));
        assert_eq!(workspace_for_selection(&state), Some(a));
        state.selection = Some(Selection::Board(b));
        assert_eq!(workspace_for_selection(&state), Some(b));
    }

    #[test]
    fn workspace_for_selection_falls_back_to_the_first_workspace() {
        let mut state = AppState::default();
        assert_eq!(workspace_for_selection(&state), None);
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());

        state.selection = Some(Selection::Settings);

        assert_eq!(workspace_for_selection(&state), Some(a));
    }

    #[test]
    fn setting_the_view_changes_the_selected_task_only() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        add_task(&mut state, ws, feature_task("login"));

        assert!(set_selected_view(&mut state, View::Terminal));

        assert_eq!(state.workspaces[0].tasks[0].view, View::Agent);
        assert_eq!(state.workspaces[0].tasks[1].view, View::Terminal);
    }

    #[test]
    fn setting_the_view_without_a_selected_task_does_nothing() {
        let mut state = AppState::default();
        add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        state.selection = Some(Selection::NeedsYou);

        assert!(!set_selected_view(&mut state, View::Git));

        assert_eq!(state.workspaces[0].tasks[0].view, View::Agent);
    }

    #[test]
    fn selected_task_returns_the_selected_workspace_and_task() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());

        let (workspace, task) = selected_task(&state).unwrap();

        assert_eq!(workspace.id, ws);
        assert_eq!(task.kind, TaskKind::Main);
    }

    #[test]
    fn fix_selection_replaces_a_missing_or_archived_task() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let main = main_of(&state, ws);
        let mut archived = feature_task("old");
        archived.archived = true;
        let archived_id = archived.id;
        state.workspaces[0].tasks.push(archived);

        state.selection = Some(Selection::Task(ws, archived_id));
        fix_selection(&mut state);
        assert_eq!(state.selection, Some(Selection::Task(ws, main)));

        state.selection = Some(Selection::Board(WorkspaceId::new()));
        fix_selection(&mut state);
        assert_eq!(state.selection, Some(Selection::Task(ws, main)));
    }

    #[test]
    fn fix_selection_keeps_the_terminal_without_workspaces() {
        let mut state = AppState {
            selection: Some(Selection::Terminal),
            ..AppState::default()
        };

        fix_selection(&mut state);

        assert_eq!(state.selection, Some(Selection::Terminal));
    }

    #[test]
    fn fix_selection_keeps_a_valid_selection() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        state.selection = Some(Selection::Board(ws));

        fix_selection(&mut state);

        assert_eq!(state.selection, Some(Selection::Board(ws)));
    }

    #[test]
    fn task_branches_cover_all_tasks() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        add_task(&mut state, ws, feature_task("one"));
        let mut archived = feature_task("two");
        archived.archived = true;
        state.workspaces[0].tasks.push(archived);
        let workspace = &state.workspaces[0];

        assert_eq!(
            task_branches(workspace),
            vec!["feat/one".to_string(), "feat/two".to_string()]
        );
    }

    #[test]
    fn a_new_issue_task_carries_the_issue_and_the_plan_stage() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let task = new_feature_task(
            "Add cart".to_string(),
            "feat/12-add-cart".to_string(),
            PathBuf::from("/wt/a/feat-12-add-cart"),
            Some(12),
        );

        add_task(&mut state, ws, task);

        let added = &state.workspaces[0].tasks[1];
        assert_eq!(added.title, "Add cart");
        assert_eq!(added.kind, TaskKind::Feature);
        assert_eq!(added.branch.as_deref(), Some("feat/12-add-cart"));
        assert_eq!(added.worktree, PathBuf::from("/wt/a/feat-12-add-cart"));
        assert_eq!(added.issue, Some(12));
        assert_eq!(added.stage.as_deref(), Some(PLAN_STAGE));
        assert_eq!(added.view, View::Agent);
    }

    #[test]
    fn a_new_task_without_an_issue_has_no_stage() {
        let task = new_feature_task(
            "Login".to_string(),
            "feat/login".to_string(),
            PathBuf::from("/wt/a/feat-login"),
            None,
        );

        assert_eq!(task.issue, None);
        assert_eq!(task.stage, None);
    }

    #[test]
    fn finding_a_task_by_branch_returns_the_open_feature_task() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        add_task(&mut state, ws, feature_task("one"));
        let task = feature_task("two");
        let task_id = task.id;
        add_task(&mut state, ws, task);

        assert_eq!(task_for_branch(&state, ws, "feat/two"), Some(task_id));
        assert_eq!(task_for_branch(&state, ws, "feat/three"), None);
    }

    #[test]
    fn finding_a_task_by_branch_ignores_archived_tasks_and_main() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let mut archived = feature_task("old");
        archived.archived = true;
        state.workspaces[0].tasks.push(archived);
        state.workspaces[0].tasks[0].branch = Some("main".to_string());

        assert_eq!(task_for_branch(&state, ws, "feat/old"), None);
        assert_eq!(task_for_branch(&state, ws, "main"), None);
    }

    #[test]
    fn finding_a_task_by_branch_looks_only_in_the_given_workspace() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());
        add_task(&mut state, a, feature_task("one"));

        assert_eq!(task_for_branch(&state, b, "feat/one"), None);
    }

    #[test]
    fn task_for_issue_finds_the_feature_task_of_the_issue_and_skips_archived_ones() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let mut archived = feature_task("old");
        archived.issue = Some(7);
        archived.archived = true;
        state.workspaces[0].tasks.push(archived);
        let mut review = new_review_task(3, "Fix cart", PathBuf::from("/wt/a/review-3"));
        review.issue = Some(7);
        add_task(&mut state, ws, review);
        let mut open = feature_task("new");
        open.issue = Some(7);
        let open_id = open.id;
        add_task(&mut state, ws, open);

        assert_eq!(
            task_for_issue(&state, ws, 7),
            Some(open_id),
            "the open feature task of issue 7"
        );
        assert_eq!(task_for_issue(&state, ws, 8), None, "no task for issue 8");
    }

    #[test]
    fn task_for_issue_or_branch_falls_back_to_the_branch_and_prefers_the_issue() {
        let mut state = AppState::default();
        let ws = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let on_branch = feature_task("7-fix");
        let on_branch_id = on_branch.id;
        add_task(&mut state, ws, on_branch);

        assert_eq!(
            task_for_issue_or_branch(&state, ws, 7, "feat/7-fix"),
            Some(on_branch_id),
            "the branch task without an issue"
        );

        let mut for_issue = feature_task("other");
        for_issue.issue = Some(7);
        let for_issue_id = for_issue.id;
        add_task(&mut state, ws, for_issue);

        assert_eq!(
            task_for_issue_or_branch(&state, ws, 7, "feat/7-fix"),
            Some(for_issue_id),
            "the issue match wins over the branch match"
        );
    }

    #[test]
    fn a_new_review_task_names_the_mr_and_has_no_branch() {
        let task = new_review_task(7, "Fix cart", PathBuf::from("/wt/a/review-7"));

        assert_eq!(task.title, "Review !7 Fix cart");
        assert_eq!(task.kind, TaskKind::Review { number: 7 });
        assert_eq!(task.branch, None);
        assert_eq!(task.worktree, PathBuf::from("/wt/a/review-7"));
        assert_eq!(task.view, View::Agent);
    }

    #[test]
    fn finding_a_review_task_by_mr_number_skips_archived_ones_and_other_workspaces() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());
        let mut old = new_review_task(7, "Fix cart", PathBuf::from("/wt/a/review-7"));
        old.archived = true;
        state.workspaces[0].tasks.push(old);
        assert_eq!(review_task_for(&state, a, 7), None);

        let open = new_review_task(7, "Fix cart", PathBuf::from("/wt/a/review-7"));
        let id = open.id;
        add_task(&mut state, a, open);

        assert_eq!(review_task_for(&state, a, 7), Some(id));
        assert_eq!(review_task_for(&state, a, 8), None);
        assert_eq!(review_task_for(&state, b, 7), None);
    }

    #[test]
    fn task_mut_finds_the_task_only_in_its_workspace() {
        let mut state = AppState::default();
        let a = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());
        let task = feature_task("one");
        let id = task.id;
        add_task(&mut state, a, task);

        task_mut(&mut state, a, id).unwrap().stage = Some("TDD".to_string());

        assert!(task_mut(&mut state, b, id).is_none());
        assert_eq!(state.workspaces[0].tasks[1].stage.as_deref(), Some("TDD"));
    }

    #[test]
    fn find_task_returns_the_task_with_its_workspace() {
        let mut state = AppState::default();
        add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let b = add_workspace(&mut state, PathBuf::from("/b"), "b".to_string());
        let task = feature_task("one");
        let id = task.id;
        add_task(&mut state, b, task);

        let (workspace, found) = find_task(&state, id).unwrap();

        assert_eq!((workspace.id, found.id), (b, id));
        assert!(find_task(&state, TaskId::new()).is_none());
    }

    fn merge_request_from(branch: &str, body: &str) -> crate::provider::MergeRequest {
        crate::provider::MergeRequest {
            number: 3,
            title: "MR".to_string(),
            body: body.to_string(),
            author: "alice".to_string(),
            source_branch: branch.to_string(),
            target_branch: "main".to_string(),
            state: crate::provider::MrState::Open,
            draft: true,
            pipeline: crate::provider::Pipeline::None,
            approved_by: Vec::new(),
            unresolved_threads: 0,
            url: String::new(),
            has_conflicts: false,
            from_fork: false,
        }
    }

    #[test]
    fn issue_for_mr_prefers_the_task_issue_over_the_body() {
        let mut state = AppState::default();
        let workspace = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let mut task = feature_task("one");
        task.issue = Some(7);
        add_task(&mut state, workspace, task);

        let mr = merge_request_from("feat/one", "Closes #12");

        assert_eq!(issue_for_mr(&state, workspace, &mr), Some(7));
    }

    #[test]
    fn issue_for_mr_falls_back_to_the_body_without_a_task() {
        let mut state = AppState::default();
        let workspace = add_workspace(&mut state, PathBuf::from("/a"), "a".to_string());
        let mr = merge_request_from("feat/one", "Fixes #12");

        assert_eq!(issue_for_mr(&state, workspace, &mr), Some(12));

        add_task(&mut state, workspace, feature_task("one"));

        assert_eq!(issue_for_mr(&state, workspace, &mr), Some(12));
    }
}
