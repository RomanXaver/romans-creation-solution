use std::collections::HashMap;

use crate::agents::thread::{ThreadId, ThreadStatus};
use crate::model::{Task, TaskKind};
use crate::stages::flow::{self, StageMark, TaskFiles};
use crate::stages::gate_open;
use crate::stages::workflow::{Gate, StageConfig, Workflow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateMark {
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiagramStage {
    pub name: String,
    pub skill: String,
    pub model: Option<String>,
    pub mark: StageMark,
    pub gate: Gate,
    pub gate_mark: GateMark,
    pub status: Option<ThreadStatus>,
}

pub fn has_workflow(task: &Task) -> bool {
    task.kind == TaskKind::Feature
}

pub fn diagram(
    workflow: &Workflow,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
    files: &TaskFiles,
) -> Vec<DiagramStage> {
    workflow
        .stages
        .iter()
        .zip(flow::stage_marks(workflow, task))
        .map(|(stage, mark)| DiagramStage {
            name: stage.name.clone(),
            skill: stage.skill.clone(),
            model: stage.model.clone(),
            mark,
            gate: stage.gate,
            gate_mark: gate_mark(stage, mark, task, files),
            status: status(stage, mark, task, threads),
        })
        .collect()
}

fn gate_mark(stage: &StageConfig, mark: StageMark, task: &Task, files: &TaskFiles) -> GateMark {
    let open = mark == StageMark::Done
        || (mark == StageMark::Active && gate_open(stage, &task.stage_state, files));
    if open {
        return GateMark::Open;
    }
    GateMark::Closed
}

fn status(
    stage: &StageConfig,
    mark: StageMark,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
) -> Option<ThreadStatus> {
    if mark != StageMark::Active {
        return None;
    }
    let thread = flow::thread_for_stage(&task.stage_state, &stage.name, |id| {
        threads.contains_key(&id)
    })?;
    threads.get(&thread).cloned()
}

pub fn finished(task: &Task) -> bool {
    flow::memory_settled(&task.stage_state)
}

pub fn gate_label(gate: Gate) -> &'static str {
    match gate {
        Gate::Approve => "Approved?",
        Gate::ChecksGreen => "Checks green?",
        Gate::FindingsTriaged => "Findings triaged?",
        Gate::PlanWritten => "Plan written?",
        Gate::MrOpened => "MR opened?",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{TaskId, View};
    use crate::stages::checks::CheckResult;
    use crate::stages::findings::{Finding, Severity, Triage};
    use crate::stages::workflow::default_workflow;
    use crate::stages::{MemoryStep, StageState, StageThread};

    fn task(stage: Option<&str>) -> Task {
        Task {
            id: TaskId::new(),
            title: "Add cart".to_string(),
            kind: TaskKind::Feature,
            branch: Some("feat/12-add-cart".to_string()),
            worktree: PathBuf::from("/wt/add-cart"),
            issue: Some(12),
            stage: stage.map(str::to_string),
            view: View::Agent,
            archived: false,
            created_at: 0,
            stage_state: StageState::default(),
        }
    }

    fn gate_marks(task: &Task) -> Vec<GateMark> {
        diagram(
            &default_workflow(),
            task,
            &HashMap::new(),
            &TaskFiles::default(),
        )
        .iter()
        .map(|stage| stage.gate_mark)
        .collect()
    }

    fn review_gate(task: &Task, findings: Vec<Finding>) -> GateMark {
        let files = TaskFiles {
            findings: Some(Ok(findings)),
            ..TaskFiles::default()
        };
        diagram(&default_workflow(), task, &HashMap::new(), &files)[2].gate_mark
    }

    fn finding(id: &str) -> Finding {
        Finding {
            id: id.to_string(),
            file: "src/x.rs".to_string(),
            line: 3,
            severity: Severity::Red,
            title: "Bug".to_string(),
            body: "Broken".to_string(),
            fix: None,
        }
    }

    fn with_thread(task: &mut Task, stage: &str) -> ThreadId {
        let thread = ThreadId::new();
        task.stage_state.threads.push(StageThread {
            stage: stage.to_string(),
            thread,
        });
        thread
    }

    fn checks(passed: bool) -> Option<Vec<CheckResult>> {
        Some(vec![CheckResult {
            command: "cargo test".to_string(),
            passed,
            output: String::new(),
        }])
    }

    #[test]
    fn the_diagram_shows_every_stage_in_order_with_its_config_and_mark() {
        let workflow = default_workflow();
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];

        let stages = diagram(&workflow, &task, &HashMap::new(), &TaskFiles::default());

        let names: Vec<&str> = stages.iter().map(|stage| stage.name.as_str()).collect();
        assert_eq!(names, ["Plan", "TDD", "Review", "MR"]);
        let marks: Vec<StageMark> = stages.iter().map(|stage| stage.mark).collect();
        assert_eq!(
            marks,
            [
                StageMark::Done,
                StageMark::Active,
                StageMark::Pending,
                StageMark::Pending
            ]
        );
        for (stage, config) in stages.iter().zip(&workflow.stages) {
            assert_eq!(stage.skill, config.skill);
            assert_eq!(stage.model, config.model);
            assert_eq!(stage.gate, config.gate);
        }
    }

    #[test]
    fn only_feature_tasks_have_a_workflow() {
        let mut task = task(None);
        assert!(has_workflow(&task));

        task.kind = TaskKind::Main;
        assert!(!has_workflow(&task));

        task.kind = TaskKind::Review { number: 7 };
        assert!(!has_workflow(&task));
    }

    #[test]
    fn the_workflow_is_finished_once_the_memory_is_accepted_or_dropped() {
        let mut task = task(Some("MR"));
        assert!(!finished(&task));

        for memory in [MemoryStep::Accepted, MemoryStep::Dropped] {
            task.stage_state.memory = memory;
            assert!(finished(&task));
        }
    }

    #[test]
    fn each_gate_has_a_question_as_its_label() {
        assert_eq!(gate_label(Gate::Approve), "Approved?");
        assert_eq!(gate_label(Gate::ChecksGreen), "Checks green?");
        assert_eq!(gate_label(Gate::FindingsTriaged), "Findings triaged?");
        assert_eq!(gate_label(Gate::PlanWritten), "Plan written?");
        assert_eq!(gate_label(Gate::MrOpened), "MR opened?");
    }

    #[test]
    fn a_done_stage_has_an_open_gate() {
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];

        assert_eq!(gate_marks(&task)[0], GateMark::Open);
    }

    #[test]
    fn an_active_stage_with_a_closed_gate_has_a_closed_gate() {
        let mut task = task(Some("TDD"));
        task.stage_state.checks = checks(false);

        assert_eq!(gate_marks(&task)[1], GateMark::Closed);
    }

    #[test]
    fn an_active_stage_with_an_open_gate_has_an_open_gate() {
        let mut task = task(Some("TDD"));
        task.stage_state.checks = checks(true);

        assert_eq!(gate_marks(&task)[1], GateMark::Open);
    }

    #[test]
    fn an_active_plan_that_was_written_has_an_open_gate() {
        let files = TaskFiles {
            plan: Some("# Plan".to_string()),
            ..TaskFiles::default()
        };

        let stages = diagram(
            &default_workflow(),
            &task(Some("Plan")),
            &HashMap::new(),
            &files,
        );

        assert_eq!(stages[0].gate_mark, GateMark::Open);
    }

    #[test]
    fn a_pending_stage_has_a_closed_gate() {
        let mut task = task(Some("Plan"));
        task.stage_state.checks = checks(true);

        assert_eq!(gate_marks(&task)[1], GateMark::Closed);
    }

    #[test]
    fn the_active_stage_carries_the_status_of_its_thread() {
        let mut task = task(Some("TDD"));
        let thread = with_thread(&mut task, "TDD");
        let threads = HashMap::from([(thread, ThreadStatus::Working)]);

        let stages = diagram(&default_workflow(), &task, &threads, &TaskFiles::default());

        assert_eq!(stages[1].status, Some(ThreadStatus::Working));
    }

    #[test]
    fn stages_that_are_not_active_carry_no_status() {
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];
        let thread = with_thread(&mut task, "Plan");
        let threads = HashMap::from([(thread, ThreadStatus::Done)]);

        let stages = diagram(&default_workflow(), &task, &threads, &TaskFiles::default());

        assert_eq!(stages[0].status, None);
    }

    #[test]
    fn an_active_stage_whose_thread_is_gone_carries_no_status() {
        let mut task = task(Some("TDD"));
        with_thread(&mut task, "TDD");

        let stages = diagram(
            &default_workflow(),
            &task,
            &HashMap::new(),
            &TaskFiles::default(),
        );

        assert_eq!(stages[1].status, None);
    }

    #[test]
    fn an_active_review_with_every_finding_triaged_has_an_open_gate() {
        let mut task = task(Some("Review"));
        task.stage_state.triage = HashMap::from([
            ("f1".to_string(), Triage::Fix),
            ("f2".to_string(), Triage::Skip),
        ]);

        assert_eq!(
            review_gate(&task, vec![finding("f1"), finding("f2")]),
            GateMark::Open
        );
    }

    #[test]
    fn an_active_review_without_findings_has_an_open_gate() {
        assert_eq!(
            review_gate(&task(Some("Review")), Vec::new()),
            GateMark::Open
        );
    }

    #[test]
    fn an_active_review_with_an_untriaged_finding_has_a_closed_gate() {
        let mut task = task(Some("Review"));
        task.stage_state.triage = HashMap::from([("f1".to_string(), Triage::Fix)]);

        assert_eq!(
            review_gate(&task, vec![finding("f1"), finding("f2")]),
            GateMark::Closed
        );
    }
}
