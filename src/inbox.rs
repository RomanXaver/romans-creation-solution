use crate::model::{AppState, Task, TaskId, TaskKind, WorkspaceId};
use crate::stages::flow::checks_used_up;
use crate::stages::workflow::{Gate, Workflow};
use crate::stages::{StageKind, active_stage, stage_kind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxKind {
    PlanQuestion,
    PlanToApprove,
    Permission,
    FindingsToTriage,
    ReviewFinished,
    ChecksFailed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InboxItem {
    pub workspace: WorkspaceId,
    pub task: TaskId,
    pub title: String,
    pub kind: InboxKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskFacts {
    pub waiting_for_permission: bool,
    pub has_plan: bool,
    pub open_findings: usize,
    pub has_review: bool,
    pub reviewer_done: bool,
    pub stage_agent_stopped: bool,
}

pub fn collect(
    state: &AppState,
    workflow: &Workflow,
    facts: impl Fn(&Task) -> TaskFacts,
) -> Vec<InboxItem> {
    let mut items = Vec::new();
    for workspace in &state.workspaces {
        for task in workspace.tasks.iter().filter(|task| !task.archived) {
            items.extend(
                task_kinds(workflow, task, facts(task)).map(|kind| InboxItem {
                    workspace: workspace.id,
                    task: task.id,
                    title: format!("{} · {}", workspace.name, task.title),
                    kind,
                }),
            );
        }
    }
    items
}

fn task_kinds(
    workflow: &Workflow,
    task: &Task,
    facts: TaskFacts,
) -> impl Iterator<Item = InboxKind> {
    let stage = active_stage(workflow, task);
    let in_stage = |kind| stage.is_some_and(|stage| stage_kind(stage) == kind);
    let done = &task.stage_state;
    let approved = stage.is_some_and(|stage| done.approved.contains(&stage.name));
    let needs_approval = stage.is_some_and(|stage| stage.gate == Gate::Approve);
    [
        (facts.waiting_for_permission, InboxKind::Permission),
        (
            in_stage(StageKind::Plan) && needs_approval && facts.has_plan && !approved,
            InboxKind::PlanToApprove,
        ),
        (
            in_stage(StageKind::Plan) && facts.stage_agent_stopped && !facts.has_plan,
            InboxKind::PlanQuestion,
        ),
        (
            in_stage(StageKind::Review) && facts.open_findings > 0,
            InboxKind::FindingsToTriage,
        ),
        (
            in_stage(StageKind::Tdd) && checks_used_up(done),
            InboxKind::ChecksFailed,
        ),
        (
            matches!(task.kind, TaskKind::Review { .. })
                && facts.reviewer_done
                && facts.has_review
                && !done.review_posted,
            InboxKind::ReviewFinished,
        ),
    ]
    .into_iter()
    .filter_map(|(due, kind)| due.then_some(kind))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::Workspace;
    use crate::stages::checks::CheckResult;
    use crate::stages::workflow::default_workflow;

    fn task(title: &str, kind: TaskKind, stage: Option<&str>) -> Task {
        let mut task = Workspace::new(PathBuf::from("/repo"), "repo".to_string())
            .tasks
            .remove(0);
        task.title = title.to_string();
        task.kind = kind;
        task.stage = stage.map(str::to_string);
        task
    }

    fn feature(stage: Option<&str>) -> Task {
        task("Fast search", TaskKind::Feature, stage)
    }

    fn state_with(tasks: Vec<Task>) -> AppState {
        let mut workspace = Workspace::new(PathBuf::from("/repo"), "rcs".to_string());
        workspace.tasks = tasks;
        AppState {
            workspaces: vec![workspace],
            ..AppState::default()
        }
    }

    fn kinds_in(workflow: &Workflow, state: &AppState, facts: TaskFacts) -> Vec<InboxKind> {
        collect(state, workflow, |_| facts)
            .into_iter()
            .map(|item| item.kind)
            .collect()
    }

    fn kinds(state: &AppState, facts: TaskFacts) -> Vec<InboxKind> {
        kinds_in(&default_workflow(), state, facts)
    }

    fn approving_plan(mut workflow: Workflow) -> Workflow {
        workflow.stages[0].gate = Gate::Approve;
        workflow
    }

    fn renamed_workflow() -> Workflow {
        let mut workflow = default_workflow();
        for (stage, name) in workflow
            .stages
            .iter_mut()
            .zip(["Design", "Build", "Check", "Ship"])
        {
            stage.name = name.to_string();
        }
        workflow
    }

    #[test]
    fn ready_plan_of_a_renamed_plan_stage_waits_for_approval() {
        let state = state_with(vec![feature(Some("Design"))]);
        let facts = TaskFacts {
            has_plan: true,
            ..TaskFacts::default()
        };

        assert_eq!(
            kinds_in(&approving_plan(renamed_workflow()), &state, facts),
            [InboxKind::PlanToApprove]
        );
    }

    #[test]
    fn plan_agent_that_stopped_without_a_plan_asks_a_question() {
        let state = state_with(vec![feature(Some("Plan"))]);
        let facts = TaskFacts {
            stage_agent_stopped: true,
            ..TaskFacts::default()
        };

        assert_eq!(kinds(&state, facts), [InboxKind::PlanQuestion]);
    }

    #[test]
    fn plan_question_is_gone_once_the_plan_is_written() {
        let state = state_with(vec![feature(Some("Plan"))]);
        let facts = TaskFacts {
            stage_agent_stopped: true,
            has_plan: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn working_plan_agent_asks_no_question() {
        let state = state_with(vec![feature(Some("Plan"))]);

        assert!(kinds(&state, TaskFacts::default()).is_empty());
    }

    #[test]
    fn stopped_agent_outside_the_plan_stage_is_no_plan_question() {
        let state = state_with(vec![feature(Some("TDD"))]);
        let facts = TaskFacts {
            stage_agent_stopped: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn task_waiting_for_permission_asks_for_it() {
        let state = state_with(vec![feature(None)]);
        let facts = TaskFacts {
            waiting_for_permission: true,
            ..TaskFacts::default()
        };

        assert_eq!(kinds(&state, facts), [InboxKind::Permission]);
    }

    #[test]
    fn ready_plan_waits_for_approval() {
        let state = state_with(vec![feature(Some("Plan"))]);
        let facts = TaskFacts {
            has_plan: true,
            ..TaskFacts::default()
        };

        assert_eq!(
            kinds_in(&approving_plan(default_workflow()), &state, facts),
            [InboxKind::PlanToApprove]
        );
    }

    #[test]
    fn a_written_plan_needs_no_approval_by_default() {
        let state = state_with(vec![feature(Some("Plan"))]);
        let facts = TaskFacts {
            has_plan: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn approved_plan_is_not_in_the_inbox() {
        let mut task = feature(Some("Plan"));
        task.stage_state.approved.push("Plan".to_string());
        let facts = TaskFacts {
            has_plan: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state_with(vec![task]), facts).is_empty());
    }

    #[test]
    fn ready_plan_outside_the_plan_stage_is_not_in_the_inbox() {
        let state = state_with(vec![feature(Some("TDD"))]);
        let facts = TaskFacts {
            has_plan: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn open_findings_wait_for_triage() {
        let state = state_with(vec![feature(Some("Review"))]);
        let facts = TaskFacts {
            open_findings: 2,
            ..TaskFacts::default()
        };

        assert_eq!(kinds(&state, facts), [InboxKind::FindingsToTriage]);
    }

    #[test]
    fn open_findings_outside_the_review_stage_are_not_in_the_inbox() {
        let state = state_with(vec![feature(Some("MR"))]);
        let facts = TaskFacts {
            open_findings: 2,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn a_review_task_whose_reviewer_wrote_no_file_is_not_finished() {
        let state = state_with(vec![task("MR 7", TaskKind::Review { number: 7 }, None)]);
        let facts = TaskFacts {
            reviewer_done: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn finished_review_task_waits_to_be_posted() {
        let state = state_with(vec![task("MR 7", TaskKind::Review { number: 7 }, None)]);
        let facts = TaskFacts {
            reviewer_done: true,
            has_review: true,
            ..TaskFacts::default()
        };

        assert_eq!(kinds(&state, facts), [InboxKind::ReviewFinished]);
    }

    #[test]
    fn posted_review_is_not_in_the_inbox() {
        let mut review = task("MR 7", TaskKind::Review { number: 7 }, None);
        review.stage_state.review_posted = true;
        let facts = TaskFacts {
            reviewer_done: true,
            has_review: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state_with(vec![review]), facts).is_empty());
    }

    #[test]
    fn finished_review_of_a_feature_task_is_not_in_the_inbox() {
        let state = state_with(vec![feature(Some("Review"))]);
        let facts = TaskFacts {
            reviewer_done: true,
            has_review: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state, facts).is_empty());
    }

    #[test]
    fn archived_task_is_not_in_the_inbox() {
        let mut task = feature(None);
        task.archived = true;
        let facts = TaskFacts {
            waiting_for_permission: true,
            ..TaskFacts::default()
        };

        assert!(kinds(&state_with(vec![task]), facts).is_empty());
    }

    #[test]
    fn one_task_can_need_you_for_several_things() {
        let state = state_with(vec![feature(Some("Plan"))]);
        let facts = TaskFacts {
            waiting_for_permission: true,
            has_plan: true,
            ..TaskFacts::default()
        };

        assert_eq!(
            kinds_in(&approving_plan(default_workflow()), &state, facts),
            [InboxKind::Permission, InboxKind::PlanToApprove]
        );
    }

    #[test]
    fn item_names_workspace_and_task() {
        let task = feature(None);
        let state = state_with(vec![task.clone()]);
        let workspace = state.workspaces[0].id;

        let items = collect(&state, &default_workflow(), |_| TaskFacts {
            waiting_for_permission: true,
            ..TaskFacts::default()
        });

        assert_eq!(
            items,
            [InboxItem {
                workspace,
                task: task.id,
                title: "rcs · Fast search".to_string(),
                kind: InboxKind::Permission,
            }]
        );
    }

    #[test]
    fn items_follow_workspace_then_task_order() {
        let first = feature(None);
        let second = task("Tidy", TaskKind::Feature, None);
        let mut state = state_with(vec![first.clone(), second.clone()]);
        let mut other = Workspace::new(PathBuf::from("/other"), "other".to_string());
        let third = other.tasks[0].clone();
        other.tasks = vec![third.clone()];
        state.workspaces.push(other);

        let tasks: Vec<_> = collect(&state, &default_workflow(), |_| TaskFacts {
            waiting_for_permission: true,
            ..TaskFacts::default()
        })
        .into_iter()
        .map(|item| item.task)
        .collect();

        assert_eq!(tasks, [first.id, second.id, third.id]);
    }

    #[test]
    fn facts_are_asked_per_task() {
        let quiet = feature(None);
        let waiting = task("Tidy", TaskKind::Feature, None);
        let waiting_id = waiting.id;
        let state = state_with(vec![quiet, waiting]);

        let tasks: Vec<_> = collect(&state, &default_workflow(), |task| TaskFacts {
            waiting_for_permission: task.id == waiting_id,
            ..TaskFacts::default()
        })
        .into_iter()
        .map(|item| item.task)
        .collect();

        assert_eq!(tasks, [waiting_id]);
    }

    #[test]
    fn a_task_whose_checks_are_used_up_is_in_the_inbox() {
        let mut task = feature(Some("TDD"));
        task.stage_state.checks = Some(vec![CheckResult {
            command: "cargo test".to_string(),
            passed: false,
            output: String::new(),
        }]);
        task.stage_state.check_retries = 3;

        assert_eq!(
            kinds(&state_with(vec![task]), TaskFacts::default()),
            [InboxKind::ChecksFailed]
        );
    }

    #[test]
    fn red_checks_with_tries_left_are_not_in_the_inbox() {
        let mut task = feature(Some("TDD"));
        task.stage_state.checks = Some(vec![CheckResult {
            command: "cargo test".to_string(),
            passed: false,
            output: String::new(),
        }]);
        task.stage_state.check_retries = 2;

        assert!(kinds(&state_with(vec![task]), TaskFacts::default()).is_empty());
    }
}
