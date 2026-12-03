use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::checks::ChecksStatus;
use super::drafts::{MemoryDraft, read_memory_draft};
use super::findings::{Finding, Triage, read_findings, relative_to};
use super::workflow::{Gate, StageConfig, Workflow, artifact_path};
use super::{
    IssueRef, MAX_CHECK_RETRIES, MemoryStep, PromptContext, REVIEW_FILE_ENV, StageKind, StageMove,
    StageState, StageThread, active_stage, first_prompt, gate_open, move_stage, stage_kind,
    task_files_dir,
};

use crate::agents::thread::{ThreadId, ThreadOptions, ThreadStatus};
use crate::inbox::TaskFacts;
use crate::model::{Task, TaskId, TaskKind};
use crate::provider::{self, MrState};
use crate::{store, worktree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageMark {
    Done,
    Active,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnFollowUp {
    None,
    RunChecks,
    FindMr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoStep {
    Wait,
    Advance,
    SendCheckFailures,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepAction {
    Start,
    Approve,
    RunChecks,
    StartDocker,
    Next,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NextStep {
    pub label: String,
    pub action: Option<StepAction>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StagePaths {
    pub files_dir: PathBuf,
    pub plan: Option<PathBuf>,
    pub review_file: PathBuf,
    pub memory_file: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskFiles {
    pub plan: Option<String>,
    pub findings: Option<Result<Vec<Finding>, String>>,
    pub memory: Option<MemoryDraft>,
}

impl TaskFiles {
    pub fn findings(&self) -> Option<&[Finding]> {
        self.findings.as_ref()?.as_deref().ok()
    }
}

#[derive(Debug, Default)]
pub struct PendingAuto(HashSet<TaskId>);

impl PendingAuto {
    pub fn arm(&mut self, task: TaskId) {
        self.0.insert(task);
    }

    pub fn take(&mut self, task: TaskId) -> bool {
        self.0.remove(&task)
    }

    pub fn clear(&mut self, task: TaskId) {
        self.0.remove(&task);
    }
}

pub fn stage_to_start<'a>(workflow: &'a Workflow, task: &Task) -> Option<&'a StageConfig> {
    active_stage(workflow, task).or_else(|| workflow.stages.first())
}

pub fn stage_of_kind(workflow: &Workflow, kind: StageKind) -> Option<&StageConfig> {
    workflow
        .stages
        .iter()
        .find(|stage| stage_kind(stage) == kind)
}

pub fn thread_for_stage(
    state: &StageState,
    stage: &str,
    exists: impl Fn(ThreadId) -> bool,
) -> Option<ThreadId> {
    state
        .threads
        .iter()
        .rev()
        .find(|entry| entry.stage == stage && exists(entry.thread))
        .map(|entry| entry.thread)
}

pub fn stage_started(workflow: &Workflow, task: &Task, exists: impl Fn(ThreadId) -> bool) -> bool {
    active_stage(workflow, task)
        .is_some_and(|stage| thread_for_stage(&task.stage_state, &stage.name, exists).is_some())
}

pub fn stage_to_offer<'a>(
    workflow: &'a Workflow,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
) -> Option<&'a StageConfig> {
    if stage_started(workflow, task, |id| threads.contains_key(&id)) {
        return None;
    }
    stage_to_start(workflow, task)
}

pub fn stage_agent_stopped(
    workflow: &Workflow,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
) -> bool {
    active_stage(workflow, task)
        .and_then(|stage| {
            thread_for_stage(&task.stage_state, &stage.name, |id| {
                threads.contains_key(&id)
            })
        })
        .is_some_and(|thread| threads[&thread] == ThreadStatus::Done)
}

pub fn can_rerun_review(
    state: &StageState,
    stage: &str,
    threads: &HashMap<ThreadId, ThreadStatus>,
) -> bool {
    let Some(thread) = thread_for_stage(state, stage, |id| threads.contains_key(&id)) else {
        return true;
    };
    !matches!(
        threads[&thread],
        ThreadStatus::Queued | ThreadStatus::Working | ThreadStatus::WaitingForInput
    )
}

pub fn stage_of_thread(state: &StageState, thread: ThreadId) -> Option<&str> {
    state
        .threads
        .iter()
        .find(|entry| entry.thread == thread)
        .map(|entry| entry.stage.as_str())
}

pub fn stale_file(kind: StageKind, paths: &StagePaths) -> Option<PathBuf> {
    (kind == StageKind::Review).then(|| paths.review_file.clone())
}

pub fn delete_task_files(paths: &StagePaths) -> anyhow::Result<()> {
    if let Some(plan) = &paths.plan {
        store::remove_if_present(plan)?;
    }
    store::remove_if_present(&paths.review_file)?;
    match std::fs::remove_dir_all(&paths.files_dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("delete {}", paths.files_dir.display()))
        }
        _ => Ok(()),
    }
}

pub fn record_new_thread(
    state: &mut StageState,
    stage: String,
    thread: ThreadId,
    fixed: Option<String>,
    review_reset: bool,
) {
    if review_reset {
        state.triage.clear();
    }
    state.threads.push(StageThread { stage, thread });
    if let Some(finding) = fixed {
        state.triage.insert(finding, Triage::Fix);
    }
}

pub fn turn_follow_up(kind: StageKind, state: &StageState) -> TurnFollowUp {
    match kind {
        StageKind::Tdd => TurnFollowUp::RunChecks,
        StageKind::Mr if state.mr_number.is_none() => TurnFollowUp::FindMr,
        _ => TurnFollowUp::None,
    }
}

pub fn memory_proposed(state: &StageState, has_memory_draft: bool) -> bool {
    has_memory_draft && state.mr_number.is_some() && state.memory == MemoryStep::None
}

pub fn record_mr_found(state: &mut StageState, number: u64) -> bool {
    if state.mr_number.is_some() {
        return false;
    }
    state.mr_number = Some(number);
    true
}

pub fn settle_memory(state: &mut StageState, files: &mut TaskFiles, step: MemoryStep) {
    state.memory = step;
    if step == MemoryStep::Dropped {
        files.memory = None;
    }
}

pub fn memory_settled(state: &StageState) -> bool {
    matches!(state.memory, MemoryStep::Accepted | MemoryStep::Dropped)
}

pub fn stage_marks(workflow: &Workflow, task: &Task) -> Vec<StageMark> {
    let all_done = memory_settled(&task.stage_state);
    workflow
        .stages
        .iter()
        .map(|stage| {
            if all_done {
                return StageMark::Done;
            }
            if task.stage.as_deref() == Some(stage.name.as_str()) {
                return StageMark::Active;
            }
            if task.stage_state.approved.contains(&stage.name) {
                return StageMark::Done;
            }
            StageMark::Pending
        })
        .collect()
}

pub fn can_move(
    step: StageMove,
    stage: Option<&StageConfig>,
    state: &StageState,
    files: &TaskFiles,
) -> bool {
    let Some(stage) = stage else {
        return false;
    };
    match step {
        StageMove::Next => gate_open(stage, state, files),
        StageMove::Skip => true,
    }
}

pub fn approve(workflow: &Workflow, task: &mut Task) {
    let Some(name) = active_stage(workflow, task).map(|stage| stage.name.clone()) else {
        return;
    };
    if !task.stage_state.approved.contains(&name) {
        task.stage_state.approved.push(name);
    }
}

pub fn apply_move(
    workflow: &Workflow,
    task: &mut Task,
    step: StageMove,
    files: &TaskFiles,
) -> bool {
    let stage = active_stage(workflow, task);
    if !can_move(step, stage, &task.stage_state, files) {
        return false;
    }
    let Some(target) = move_stage(workflow, task.stage.as_deref(), step) else {
        return false;
    };
    if task.stage.as_deref() == Some(target.as_str()) {
        return false;
    }
    if step == StageMove::Next {
        approve(workflow, task);
    }
    task.stage = Some(target);
    true
}

pub fn open_findings(findings: &[Finding], state: &StageState) -> usize {
    findings
        .iter()
        .filter(|finding| !state.triage.contains_key(&finding.id))
        .count()
}

pub fn issue_slug(task: &Task) -> String {
    match task.issue {
        Some(id) => provider::issue_slug(id, &task.title),
        None => Some(worktree::slugify(&task.title))
            .filter(|slug| !slug.is_empty())
            .unwrap_or_else(|| task.id.0.to_string()),
    }
}

pub fn stage_paths(
    workflow: &Workflow,
    agents_dir: &Path,
    tasks_dir: &Path,
    repo: &str,
    task: &Task,
) -> StagePaths {
    let files_dir = task_files_dir(tasks_dir, task.id);
    let slug = issue_slug(task);
    let reviewing = matches!(task.kind, TaskKind::Review { .. });
    let artifact = |kind| {
        stage_of_kind(workflow, kind)
            .filter(|_| !reviewing)
            .and_then(|stage| artifact_path(agents_dir, stage, repo, &slug))
    };
    StagePaths {
        plan: artifact(StageKind::Plan),
        review_file: artifact(StageKind::Review).unwrap_or_else(|| files_dir.join("review.json")),
        memory_file: files_dir.join("memory.md"),
        files_dir,
    }
}

pub fn prompt_context(
    repo: &str,
    task: &Task,
    issue: Option<IssueRef>,
    artifact: Option<PathBuf>,
    paths: &StagePaths,
    default_branch: String,
) -> PromptContext {
    PromptContext {
        repo: repo.to_string(),
        issue,
        title: task.title.clone(),
        subject: None,
        plan: paths.plan.clone(),
        artifact,
        review_file: paths.review_file.clone(),
        memory_file: paths.memory_file.clone(),
        default_branch,
    }
}

pub fn thread_options(
    stage: &StageConfig,
    paths: &StagePaths,
    ctx: &PromptContext,
    extra_prompt: Option<String>,
) -> ThreadOptions {
    let env = match stage_kind(stage) {
        StageKind::Review => HashMap::from([(
            REVIEW_FILE_ENV.to_string(),
            paths.review_file.to_string_lossy().into_owned(),
        )]),
        _ => HashMap::new(),
    };
    let plan = ctx
        .plan
        .clone()
        .filter(|_| stage_kind(stage) == StageKind::Tdd);
    let allowed_paths = std::iter::once(paths.files_dir.clone())
        .chain(ctx.artifact.clone())
        .chain(plan)
        .collect();
    let prompt = first_prompt(stage, ctx);
    ThreadOptions {
        model: stage.model.clone(),
        effort: None,
        env,
        first_prompt: Some(match extra_prompt {
            Some(extra) => format!("{prompt}\n\n{extra}"),
            None => prompt,
        }),
        title: Some(stage.name.clone()),
        allowed_paths,
    }
}

pub fn read_task_files(paths: &StagePaths, worktree: &Path) -> TaskFiles {
    TaskFiles {
        plan: paths
            .plan
            .as_deref()
            .and_then(|path| read_if_present(path, |path| Ok(std::fs::read_to_string(path)?))),
        findings: read_or_error(&paths.review_file, |path| {
            Ok(relative_to(read_findings(path)?, worktree))
        }),
        memory: read_if_present(&paths.memory_file, read_memory_draft),
    }
}

pub fn task_facts(
    task: &Task,
    files: &TaskFiles,
    waiting_for_permission: bool,
    reviewer_done: bool,
    stage_agent_stopped: bool,
) -> TaskFacts {
    TaskFacts {
        waiting_for_permission,
        has_plan: files.plan.is_some(),
        open_findings: files
            .findings()
            .map_or(0, |findings| open_findings(findings, &task.stage_state)),
        has_review: files.findings().is_some(),
        reviewer_done,
        stage_agent_stopped,
    }
}

pub fn auto_step(
    workflow: &Workflow,
    task: &Task,
    files: &TaskFiles,
    plan_before: Option<&str>,
) -> AutoStep {
    let Some(stage) = active_stage(workflow, task) else {
        return AutoStep::Wait;
    };
    if workflow.stages.last() == Some(stage) {
        return AutoStep::Wait;
    }
    let kind = stage_kind(stage);
    let state = &task.stage_state;
    if gate_open(stage, state, files) {
        if kind == StageKind::Plan && files.plan.as_deref() == plan_before {
            return AutoStep::Wait;
        }
        return AutoStep::Advance;
    }
    if kind != StageKind::Tdd || !a_check_failed(state) {
        return AutoStep::Wait;
    }
    if checks_used_up(state) {
        return AutoStep::Stop;
    }
    AutoStep::SendCheckFailures
}

pub fn auto_step_since(
    workflow: &Workflow,
    task: &Task,
    files: &TaskFiles,
    at_start: &TaskFiles,
) -> AutoStep {
    let reviewing =
        active_stage(workflow, task).is_some_and(|stage| stage_kind(stage) == StageKind::Review);
    if reviewing && files.findings == at_start.findings {
        return AutoStep::Wait;
    }
    auto_step(workflow, task, files, at_start.plan.as_deref())
}

pub fn arms_auto_step(task: &Task, turn_stage: &str, status: &ThreadStatus) -> bool {
    task.stage.as_deref() == Some(turn_stage) && *status == ThreadStatus::Done
}

pub fn mr_opened(state: MrState) -> bool {
    state == MrState::Open
}

pub fn checks_started_by_hand(state: &mut StageState) {
    state.check_retries = 0;
}

pub fn checks_used_up(state: &StageState) -> bool {
    a_check_failed(state) && state.check_retries >= MAX_CHECK_RETRIES
}

fn a_check_failed(state: &StageState) -> bool {
    state
        .checks
        .as_ref()
        .is_some_and(|checks| checks.iter().any(|check| !check.passed))
}

pub fn next_step(
    workflow: &Workflow,
    task: &Task,
    files: &TaskFiles,
    threads: &HashMap<ThreadId, ThreadStatus>,
    checks: ChecksStatus,
) -> NextStep {
    if let Some(stage) = stage_to_offer(workflow, task, threads) {
        return offered(format!("Start {}", stage.name), StepAction::Start);
    }
    let Some(stage) = active_stage(workflow, task) else {
        return greyed("No stages");
    };
    let state = &task.stage_state;
    let status = thread_for_stage(state, &stage.name, |id| threads.contains_key(&id))
        .map(|thread| &threads[&thread]);
    match status {
        Some(ThreadStatus::Queued | ThreadStatus::Working) => {
            return greyed(working_label(stage_kind(stage)));
        }
        Some(ThreadStatus::WaitingForInput) => return greyed("Waiting for you"),
        _ => {}
    }
    if stage.gate == Gate::ChecksGreen {
        match checks {
            ChecksStatus::Running => return greyed("Running checks\u{2026}"),
            ChecksStatus::DockerDown => return offered("Start Docker", StepAction::StartDocker),
            ChecksStatus::Idle => {}
        }
    }
    if gate_open(stage, state, files) {
        return match move_stage(workflow, Some(&stage.name), StageMove::Next) {
            Some(next) => offered(format!("Start {next}"), StepAction::Next),
            None => greyed(finished_label(state)),
        };
    }
    match stage.gate {
        Gate::Approve => offered(format!("Approve {}", stage.name), StepAction::Approve),
        Gate::ChecksGreen if state.checks.is_none() => offered("Run checks", StepAction::RunChecks),
        Gate::ChecksGreen => offered("Run checks again", StepAction::RunChecks),
        Gate::FindingsTriaged => match files.findings() {
            Some(findings) => greyed(format!(
                "Decide {} findings",
                open_findings(findings, state)
            )),
            None => greyed("Waiting for the review"),
        },
        Gate::PlanWritten => greyed("Waiting for the plan"),
        Gate::MrOpened => greyed("Waiting for the MR"),
    }
}

fn offered(label: impl Into<String>, action: StepAction) -> NextStep {
    NextStep {
        label: label.into(),
        action: Some(action),
    }
}

fn greyed(label: impl Into<String>) -> NextStep {
    NextStep {
        label: label.into(),
        action: None,
    }
}

fn working_label(kind: StageKind) -> &'static str {
    match kind {
        StageKind::Plan => "Planning\u{2026}",
        StageKind::Tdd => "Implementing\u{2026}",
        StageKind::Review => "Reviewing\u{2026}",
        StageKind::Mr => "Opening MR\u{2026}",
    }
}

fn finished_label(state: &StageState) -> String {
    match state.mr_number {
        Some(number) => format!("MR #{number} opened"),
        None => "Done".to_string(),
    }
}

pub fn go_back_to(workflow: &Workflow, task: &mut Task, stage: &str) -> bool {
    let position = |name: &str| workflow.stages.iter().position(|step| step.name == name);
    let (Some(target), Some(current)) = (position(stage), task.stage.as_deref().and_then(position))
    else {
        return false;
    };
    if target >= current {
        return false;
    }
    let undone = &workflow.stages[target..];
    let state = &mut task.stage_state;
    state
        .approved
        .retain(|name| undone.iter().all(|step| &step.name != name));
    for step in undone {
        match stage_kind(step) {
            StageKind::Plan | StageKind::Mr => {}
            StageKind::Tdd => {
                state.checks = None;
                state.check_retries = 0;
            }
            StageKind::Review => state.triage.clear(),
        }
    }
    task.stage = Some(stage.to_string());
    true
}

pub fn stale_files_going_back(
    workflow: &Workflow,
    stage: &str,
    paths: &StagePaths,
) -> Vec<PathBuf> {
    let Some(target) = workflow.stages.iter().position(|step| step.name == stage) else {
        return Vec::new();
    };
    workflow.stages[target..]
        .iter()
        .filter_map(|step| stale_file(stage_kind(step), paths))
        .collect()
}

pub fn skip_label(workflow: &Workflow, task: &Task) -> Option<String> {
    active_stage(workflow, task).map(|stage| format!("Skip {}", stage.name))
}

pub fn stage_to_view(task: &Task, thread: ThreadId) -> Option<String> {
    stage_of_thread(&task.stage_state, thread)
        .filter(|stage| task.stage.as_deref() != Some(*stage))
        .map(str::to_string)
}

fn read_or_error<T>(
    path: &Path,
    read: impl FnOnce(&Path) -> anyhow::Result<T>,
) -> Option<Result<T, String>> {
    if !path.exists() {
        return None;
    }
    Some(read(path).map_err(|err| format!("{err:#}")))
}

fn read_if_present<T>(path: &Path, read: impl FnOnce(&Path) -> anyhow::Result<T>) -> Option<T> {
    if !path.exists() {
        return None;
    }
    read(path)
        .inspect_err(|err| log::warn!("could not read {}: {err:#}", path.display()))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{TaskId, View};
    use crate::stages::checks::CheckResult;
    use crate::stages::findings::Severity;
    use crate::stages::workflow::{Gate, default_workflow};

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

    fn named(name: &str) -> StageConfig {
        default_workflow()
            .stages
            .into_iter()
            .find(|stage| stage.name == name)
            .unwrap()
    }

    fn finding(id: &str, file: &str, line: u32) -> Finding {
        Finding {
            id: id.to_string(),
            file: file.to_string(),
            line,
            severity: Severity::Red,
            title: format!("Title {id}"),
            body: format!("Body {id}"),
            fix: None,
        }
    }

    fn paths() -> StagePaths {
        stage_paths(
            &default_workflow(),
            Path::new("/home/me/.agents"),
            Path::new("/home/me/.rcs/tasks"),
            "shop",
            &task(Some("Plan")),
        )
    }

    fn memory_draft() -> MemoryDraft {
        MemoryDraft {
            folder: crate::stages::drafts::MemoryFolder::Learnings,
            slug: "pipes".to_string(),
            text: "---\nname: Pipes\n---\n".to_string(),
        }
    }

    fn files_with_all() -> TaskFiles {
        TaskFiles {
            plan: Some("# Plan".to_string()),
            findings: Some(Ok(vec![finding("f1", "a.rs", 1), finding("f2", "b.rs", 2)])),
            memory: None,
        }
    }

    #[test]
    fn each_default_stage_has_its_own_panel_kind() {
        let kinds: Vec<StageKind> = default_workflow().stages.iter().map(stage_kind).collect();

        assert_eq!(
            kinds,
            [
                StageKind::Plan,
                StageKind::Tdd,
                StageKind::Review,
                StageKind::Mr
            ]
        );
    }

    #[test]
    fn the_active_stage_is_the_workflow_stage_named_by_the_task() {
        let workflow = default_workflow();

        assert_eq!(
            active_stage(&workflow, &task(Some("Review"))).map(|s| s.name.as_str()),
            Some("Review")
        );
        assert_eq!(active_stage(&workflow, &task(Some("Gone"))), None);
        assert_eq!(active_stage(&workflow, &task(None)), None);
    }

    #[test]
    fn a_task_without_a_known_stage_starts_with_the_first_stage() {
        let workflow = default_workflow();

        assert_eq!(
            stage_to_start(&workflow, &task(None)).map(|s| s.name.as_str()),
            Some("Plan")
        );
        assert_eq!(
            stage_to_start(&workflow, &task(Some("TDD"))).map(|s| s.name.as_str()),
            Some("TDD")
        );
    }

    #[test]
    fn a_thread_belongs_to_the_stage_it_was_started_for() {
        let (plan, tdd, other) = (ThreadId::new(), ThreadId::new(), ThreadId::new());
        let state = StageState {
            threads: vec![
                StageThread {
                    stage: "Plan".to_string(),
                    thread: plan,
                },
                StageThread {
                    stage: "TDD".to_string(),
                    thread: tdd,
                },
            ],
            ..StageState::default()
        };

        assert_eq!(stage_of_thread(&state, tdd), Some("TDD"));
        assert_eq!(stage_of_thread(&state, other), None);
        assert_eq!(thread_for_stage(&state, "Plan", |_| true), Some(plan));
        assert_eq!(thread_for_stage(&state, "Review", |_| true), None);
    }

    #[test]
    fn the_latest_thread_of_a_stage_wins() {
        let (old, new) = (ThreadId::new(), ThreadId::new());
        let mut state = StageState::default();
        for thread in [old, new] {
            state.threads.push(StageThread {
                stage: "TDD".to_string(),
                thread,
            });
        }

        assert_eq!(thread_for_stage(&state, "TDD", |_| true), Some(new));
    }

    #[test]
    fn the_latest_thread_of_a_stage_that_still_exists_wins() {
        let (old, deleted) = (ThreadId::new(), ThreadId::new());
        let mut state = StageState::default();
        for thread in [old, deleted] {
            state.threads.push(StageThread {
                stage: "TDD".to_string(),
                thread,
            });
        }

        assert_eq!(
            thread_for_stage(&state, "TDD", |id| id != deleted),
            Some(old)
        );
    }

    #[test]
    fn a_stage_counts_as_started_only_while_its_thread_exists() {
        let mut task = task(Some("TDD"));
        let thread = ThreadId::new();
        task.stage_state.threads.push(StageThread {
            stage: "TDD".to_string(),
            thread,
        });
        let workflow = default_workflow();

        assert!(stage_started(&workflow, &task, |id| id == thread));
        assert!(!stage_started(&workflow, &task, |_| false));
    }

    #[test]
    fn a_fresh_task_is_offered_the_first_stage() {
        let workflow = default_workflow();

        let offered = stage_to_offer(&workflow, &task(None), &HashMap::new());

        assert_eq!(offered.map(|stage| stage.name.as_str()), Some("Plan"));
    }

    #[test]
    fn a_stage_without_a_thread_is_offered_to_start() {
        let workflow = default_workflow();

        let offered = stage_to_offer(&workflow, &task(Some("TDD")), &HashMap::new());

        assert_eq!(offered.map(|stage| stage.name.as_str()), Some("TDD"));
    }

    #[test]
    fn a_started_stage_is_not_offered_to_start() {
        let mut task = task(Some("TDD"));
        let thread = ThreadId::new();
        task.stage_state.threads.push(StageThread {
            stage: "TDD".to_string(),
            thread,
        });
        let threads = HashMap::from([(thread, ThreadStatus::Idle)]);

        assert_eq!(stage_to_offer(&default_workflow(), &task, &threads), None);
    }

    fn review_state(thread: ThreadId) -> StageState {
        let mut state = StageState::default();
        state.threads.push(StageThread {
            stage: "Review".to_string(),
            thread,
        });
        state
    }

    #[test]
    fn a_review_cannot_rerun_while_its_reviewer_is_queued_works_or_waits_for_input() {
        let thread = ThreadId::new();
        let state = review_state(thread);

        for status in [
            ThreadStatus::Queued,
            ThreadStatus::Working,
            ThreadStatus::WaitingForInput,
        ] {
            let threads = HashMap::from([(thread, status)]);
            assert!(!can_rerun_review(&state, "Review", &threads));
        }
    }

    #[test]
    fn a_review_can_rerun_once_its_reviewer_stopped_working() {
        let thread = ThreadId::new();
        let state = review_state(thread);

        for status in [
            ThreadStatus::Idle,
            ThreadStatus::Done,
            ThreadStatus::Failed("boom".to_string()),
        ] {
            let threads = HashMap::from([(thread, status)]);
            assert!(can_rerun_review(&state, "Review", &threads));
        }
    }

    #[test]
    fn a_review_whose_reviewer_was_deleted_can_rerun() {
        let state = review_state(ThreadId::new());

        assert!(can_rerun_review(&state, "Review", &HashMap::new()));
    }

    #[test]
    fn a_new_review_thread_replaces_the_old_review_file_but_keeps_the_plan() {
        let paths = paths();

        assert_eq!(
            stale_file(StageKind::Review, &paths),
            Some(paths.review_file.clone())
        );
        for kind in [StageKind::Plan, StageKind::Tdd, StageKind::Mr] {
            assert_eq!(stale_file(kind, &paths), None, "{kind:?}");
        }
    }

    #[test]
    fn a_fresh_review_thread_clears_the_old_triage() {
        let mut state = StageState::default();
        state.triage.insert("f1".to_string(), Triage::Skip);
        let thread = ThreadId::new();

        record_new_thread(&mut state, "Review".to_string(), thread, None, true);

        assert!(state.triage.is_empty());
        assert_eq!(thread_for_stage(&state, "Review", |_| true), Some(thread));
    }

    #[test]
    fn a_thread_started_with_a_fix_marks_the_finding_as_sent() {
        let mut state = StageState::default();
        state.triage.insert("f2".to_string(), Triage::Skip);

        record_new_thread(
            &mut state,
            "TDD".to_string(),
            ThreadId::new(),
            Some("f1".to_string()),
            false,
        );

        assert_eq!(state.triage.get("f1"), Some(&Triage::Fix));
        assert_eq!(state.triage.get("f2"), Some(&Triage::Skip));
    }

    #[test]
    fn a_thread_started_without_a_fix_marks_nothing() {
        let mut state = StageState::default();

        record_new_thread(&mut state, "TDD".to_string(), ThreadId::new(), None, false);

        assert!(state.triage.is_empty());
    }

    #[test]
    fn a_tdd_turn_end_runs_the_checks() {
        assert_eq!(
            turn_follow_up(StageKind::Tdd, &StageState::default()),
            TurnFollowUp::RunChecks
        );
    }

    #[test]
    fn plan_and_review_turn_ends_only_reload_the_files() {
        let state = StageState::default();

        assert_eq!(turn_follow_up(StageKind::Plan, &state), TurnFollowUp::None);
        assert_eq!(
            turn_follow_up(StageKind::Review, &state),
            TurnFollowUp::None
        );
    }

    #[test]
    fn accepting_the_memory_keeps_the_draft_and_settles_the_stage() {
        let mut state = StageState::default();
        let mut files = TaskFiles {
            memory: Some(memory_draft()),
            ..TaskFiles::default()
        };

        settle_memory(&mut state, &mut files, MemoryStep::Accepted);

        assert_eq!(state.memory, MemoryStep::Accepted);
        assert!(files.memory.is_some());
        assert!(memory_settled(&state));
    }

    #[test]
    fn dropping_the_memory_forgets_the_draft_and_settles_the_stage() {
        let mut state = StageState::default();
        let mut files = TaskFiles {
            memory: Some(memory_draft()),
            ..TaskFiles::default()
        };

        settle_memory(&mut state, &mut files, MemoryStep::Dropped);

        assert_eq!(state.memory, MemoryStep::Dropped);
        assert_eq!(files.memory, None);
        assert!(memory_settled(&state));
    }

    #[test]
    fn a_memory_file_after_the_mr_was_found_is_a_proposal() {
        let mut state = StageState::default();
        assert!(!memory_proposed(&state, true));

        state.mr_number = Some(7);
        assert!(!memory_proposed(&state, false));
        assert!(memory_proposed(&state, true));

        state.memory = MemoryStep::Dropped;
        assert!(!memory_proposed(&state, true));
    }

    #[test]
    fn approved_stages_are_done_and_the_current_one_is_active() {
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];

        assert_eq!(
            stage_marks(&default_workflow(), &task),
            [
                StageMark::Done,
                StageMark::Active,
                StageMark::Pending,
                StageMark::Pending
            ]
        );
    }

    #[test]
    fn going_back_to_an_approved_stage_shows_it_as_active() {
        let mut task = task(Some("Plan"));
        task.stage_state.approved = vec!["Plan".to_string()];

        assert_eq!(
            stage_marks(&default_workflow(), &task)[0],
            StageMark::Active
        );
    }

    #[test]
    fn every_stage_is_done_once_the_memory_is_accepted_or_dropped() {
        for memory in [MemoryStep::Accepted, MemoryStep::Dropped] {
            let mut task = task(Some("MR"));
            task.stage_state.memory = memory;

            assert!(
                stage_marks(&default_workflow(), &task)
                    .iter()
                    .all(|mark| *mark == StageMark::Done)
            );
        }
    }

    #[test]
    fn next_needs_an_open_gate_but_skip_does_not() {
        let tdd = named("TDD");
        let mut state = StageState::default();

        let none = TaskFiles::default();

        assert!(!can_move(StageMove::Next, Some(&tdd), &state, &none));
        assert!(can_move(StageMove::Skip, Some(&tdd), &state, &none));

        state.checks = Some(vec![CheckResult {
            command: "cargo test".to_string(),
            passed: true,
            output: String::new(),
        }]);
        assert!(can_move(StageMove::Next, Some(&tdd), &state, &none));
    }

    #[test]
    fn nothing_moves_without_an_active_stage() {
        let state = StageState::default();

        let none = TaskFiles::default();

        assert!(!can_move(StageMove::Skip, None, &state, &none));
    }

    #[test]
    fn next_on_triaged_findings_marks_review_done_and_moves_to_mr() {
        let workflow = default_workflow();
        let mut task = task(Some("Review"));
        let files = review_file(vec![finding("f1", "a.rs", 1)]);
        task.stage_state
            .triage
            .insert("f1".to_string(), Triage::Skip);

        assert!(apply_move(&workflow, &mut task, StageMove::Next, &files));

        assert_eq!(task.stage.as_deref(), Some("MR"));
        assert_eq!(task.stage_state.approved, ["Review"]);
    }

    #[test]
    fn next_with_a_closed_gate_changes_nothing() {
        let workflow = default_workflow();
        let mut task = task(Some("Review"));
        let before = task.clone();

        assert!(!apply_move(
            &workflow,
            &mut task,
            StageMove::Next,
            &review_file(vec![finding("f1", "a.rs", 1)])
        ));

        assert_eq!(task, before);
    }

    #[test]
    fn skip_moves_on_without_marking_the_stage_done() {
        let workflow = default_workflow();
        let mut task = task(Some("TDD"));

        assert!(apply_move(
            &workflow,
            &mut task,
            StageMove::Skip,
            &TaskFiles::default()
        ));

        assert_eq!(task.stage.as_deref(), Some("Review"));
        assert!(task.stage_state.approved.is_empty());
    }

    #[test]
    fn moving_past_the_last_stage_does_nothing() {
        let workflow = default_workflow();
        let mut task = task(Some("MR"));

        assert!(!apply_move(
            &workflow,
            &mut task,
            StageMove::Skip,
            &TaskFiles::default()
        ));

        assert_eq!(task.stage.as_deref(), Some("MR"));
    }

    #[test]
    fn approving_the_plan_marks_it_approved_once() {
        let workflow = default_workflow();
        let mut task = task(Some("Plan"));

        approve(&workflow, &mut task);
        approve(&workflow, &mut task);

        assert_eq!(task.stage_state.approved, ["Plan"]);
    }

    #[test]
    fn open_findings_are_those_without_a_triage() {
        let mut state = StageState::default();
        state.triage.insert("f1".to_string(), Triage::Fix);

        let count = open_findings(
            &[finding("f1", "a.rs", 1), finding("f2", "b.rs", 2)],
            &state,
        );

        assert_eq!(count, 1);
    }

    #[test]
    fn the_issue_slug_uses_the_issue_id_or_only_the_title() {
        let mut without_issue = task(None);
        without_issue.issue = None;

        assert_eq!(issue_slug(&task(None)), "12-add-cart");
        assert_eq!(issue_slug(&without_issue), "add-cart");
    }

    #[test]
    fn a_task_without_issue_or_usable_title_is_named_by_its_id() {
        let mut task = task(None);
        task.issue = None;
        task.title = "???".to_string();

        assert_eq!(issue_slug(&task), task.id.0.to_string());
    }

    #[test]
    fn finding_paths_are_read_relative_to_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: None,
            review_file: dir.path().join("review.json"),
            memory_file: dir.path().join("memory.md"),
        };
        std::fs::write(
            &paths.review_file,
            r#"[{"id":"f1","file":"/wt/add-cart/src/a.rs","line":1,"severity":"red","title":"t","body":"b"},
               {"id":"f2","file":"./src/b.rs","line":1,"severity":"red","title":"t","body":"b"}]"#,
        )
        .unwrap();

        let files = read_task_files(&paths, Path::new("/wt/add-cart"));

        let found: Vec<&str> = files
            .findings()
            .unwrap()
            .iter()
            .map(|finding| finding.file.as_str())
            .collect();
        assert_eq!(found, ["src/a.rs", "src/b.rs"]);
    }

    #[test]
    fn stage_files_live_in_the_task_folder_and_the_artifacts_under_agents() {
        let task = task(Some("Plan"));
        let task_dir = task_files_dir(Path::new("/home/me/.rcs/tasks"), task.id);

        let paths = stage_paths(
            &default_workflow(),
            Path::new("/home/me/.agents"),
            Path::new("/home/me/.rcs/tasks"),
            "shop",
            &task,
        );

        assert_eq!(
            paths,
            StagePaths {
                plan: Some(PathBuf::from("/home/me/.agents/plans/shop/12-add-cart.md")),
                review_file: PathBuf::from("/home/me/.agents/plans/shop/12-add-cart.review.json"),
                memory_file: task_dir.join("memory.md"),
                files_dir: task_dir,
            }
        );
    }

    #[test]
    fn without_a_review_artifact_the_review_file_is_in_the_task_folder() {
        let mut workflow = default_workflow();
        workflow.stages[2].artifact = None;

        let paths = stage_paths(
            &workflow,
            Path::new("/a"),
            Path::new("/t"),
            "shop",
            &task(None),
        );

        assert_eq!(paths.review_file, paths.files_dir.join("review.json"));
    }

    #[test]
    fn a_review_task_keeps_its_review_file_in_the_task_folder_and_has_no_plan() {
        let mut review = task(None);
        review.kind = TaskKind::Review { number: 7 };

        let paths = stage_paths(
            &default_workflow(),
            Path::new("/home/me/.agents"),
            Path::new("/home/me/.rcs/tasks"),
            "shop",
            &review,
        );

        assert_eq!(paths.review_file, paths.files_dir.join("review.json"));
        assert_eq!(paths.plan, None);
    }

    #[test]
    fn the_review_thread_gets_the_review_file_in_its_env() {
        let paths = paths();
        let review = named("Review");
        let ctx = prompt_context(
            "shop",
            &task(Some("Review")),
            None,
            Some(paths.review_file.clone()),
            &paths,
            "main".to_string(),
        );

        let options = thread_options(&review, &paths, &ctx, None);

        assert_eq!(
            options.env.get("RCS_REVIEW_FILE"),
            Some(&paths.review_file.to_string_lossy().into_owned())
        );
        assert_eq!(options.model.as_deref(), Some("opus"));
        assert_eq!(options.title.as_deref(), Some("Review"));
        assert_eq!(
            options.allowed_paths,
            [paths.files_dir.clone(), paths.review_file.clone()]
        );
    }

    #[test]
    fn the_tdd_thread_may_use_the_task_folder_and_the_plan_file() {
        let paths = paths();
        let ctx = prompt_context("shop", &task(None), None, None, &paths, "main".to_string());

        let options = thread_options(&named("TDD"), &paths, &ctx, None);

        assert_eq!(
            options.allowed_paths,
            [
                paths.files_dir.clone(),
                PathBuf::from("/home/me/.agents/plans/shop/12-add-cart.md")
            ]
        );
        assert!(
            options
                .first_prompt
                .unwrap()
                .contains("/home/me/.agents/plans/shop/12-add-cart.md")
        );
    }

    #[test]
    fn other_threads_get_no_extra_env_and_only_the_task_folder() {
        let paths = paths();
        let ctx = prompt_context("shop", &task(None), None, None, &paths, "main".to_string());

        let options = thread_options(&named("MR"), &paths, &ctx, None);

        assert!(options.env.is_empty());
        assert_eq!(
            options.allowed_paths,
            std::slice::from_ref(&paths.files_dir)
        );
    }

    #[test]
    fn the_first_prompt_is_the_stage_prompt_plus_an_optional_extra() {
        let paths = paths();
        let tdd = named("TDD");
        let ctx = prompt_context("shop", &task(None), None, None, &paths, "main".to_string());

        let plain = thread_options(&tdd, &paths, &ctx, None);
        let extra = thread_options(&tdd, &paths, &ctx, Some("Fix f1".to_string()));

        assert_eq!(plain.first_prompt, Some(first_prompt(&tdd, &ctx)));
        assert_eq!(
            extra.first_prompt,
            Some(format!("{}\n\nFix f1", first_prompt(&tdd, &ctx)))
        );
    }

    #[test]
    fn the_prompt_context_falls_back_to_the_task_title() {
        let paths = paths();

        let ctx = prompt_context("shop", &task(None), None, None, &paths, "main".to_string());

        assert_eq!(ctx.title, "Add cart");
        assert_eq!(ctx.review_file, paths.review_file);
        assert_eq!(ctx.memory_file, paths.memory_file);
        assert_eq!(ctx.default_branch, "main");
    }

    #[test]
    fn delete_task_files_removes_the_plan_the_review_file_and_the_task_folder() {
        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("plans/shop");
        let reviews = dir.path().join("reviews/shop");
        let files_dir = dir.path().join("tasks/task-1");
        for folder in [&plans, &reviews, &files_dir.join("logs")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let paths = StagePaths {
            files_dir: files_dir.clone(),
            plan: Some(plans.join("12.md")),
            review_file: reviews.join("12.json"),
            memory_file: files_dir.join("memory.md"),
        };
        std::fs::write(paths.plan.as_ref().unwrap(), "# Plan").unwrap();
        std::fs::write(&paths.review_file, "[]").unwrap();
        std::fs::write(&paths.memory_file, "notes").unwrap();
        std::fs::write(files_dir.join("logs/run.log"), "log").unwrap();
        std::fs::write(plans.join("13.md"), "# Other plan").unwrap();

        delete_task_files(&paths).unwrap();

        assert!(!paths.plan.as_ref().unwrap().exists(), "plan file is gone");
        assert!(!paths.review_file.exists(), "review file is gone");
        assert!(!files_dir.exists(), "task folder is gone");
        assert!(plans.join("13.md").exists(), "other plans stay");
        delete_task_files(&paths).expect("missing files are fine");
    }

    #[test]
    fn missing_stage_files_read_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: Some(dir.path().join("plan.md")),
            review_file: dir.path().join("review.json"),
            memory_file: dir.path().join("memory.md"),
        };

        assert_eq!(
            read_task_files(&paths, Path::new("/wt")),
            TaskFiles::default()
        );
    }

    #[test]
    fn present_plan_and_findings_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: Some(dir.path().join("plan.md")),
            review_file: dir.path().join("review.json"),
            memory_file: dir.path().join("memory.md"),
        };
        std::fs::write(paths.plan.as_ref().unwrap(), "# Plan").unwrap();
        std::fs::write(&paths.review_file, "[]").unwrap();

        let files = read_task_files(&paths, Path::new("/wt"));

        assert_eq!(files.plan.as_deref(), Some("# Plan"));
        assert_eq!(files.findings(), Some([].as_slice()));
    }

    #[test]
    fn a_broken_review_file_reads_as_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: None,
            review_file: dir.path().join("review.json"),
            memory_file: dir.path().join("memory.md"),
        };
        std::fs::write(&paths.review_file, "[{").unwrap();

        let files = read_task_files(&paths, Path::new("/wt"));

        assert!(matches!(&files.findings, Some(Err(error)) if error.contains("review.json")));
        assert_eq!(files.findings(), None);
    }

    #[test]
    fn task_facts_report_which_files_were_read() {
        let facts = task_facts(&task(Some("Plan")), &files_with_all(), false, false, false);

        assert!(facts.has_plan);
        assert!(facts.has_review);
        assert_eq!(
            task_facts(&task(None), &TaskFiles::default(), false, false, false),
            TaskFacts::default()
        );
    }

    #[test]
    fn open_findings_are_the_untriaged_findings_of_the_review_file() {
        let mut review = task(Some("Review"));
        review
            .stage_state
            .triage
            .insert("f1".to_string(), Triage::Skip);

        assert_eq!(
            task_facts(&review, &files_with_all(), false, false, false).open_findings,
            1
        );
    }

    #[test]
    fn permission_requests_and_finished_reviewers_pass_through() {
        let facts = task_facts(&task(None), &TaskFiles::default(), true, true, false);

        assert!(facts.waiting_for_permission);
        assert!(facts.reviewer_done);
    }

    #[test]
    fn task_facts_pass_the_stopped_stage_agent_through() {
        let facts = task_facts(&task(None), &TaskFiles::default(), false, false, true);

        assert!(facts.stage_agent_stopped);
        assert!(!facts.waiting_for_permission);
        assert!(!facts.reviewer_done);
    }

    fn check_result(passed: bool) -> CheckResult {
        CheckResult {
            command: "cargo test".to_string(),
            passed,
            output: String::new(),
        }
    }

    fn plan_file(text: &str) -> TaskFiles {
        TaskFiles {
            plan: Some(text.to_string()),
            ..TaskFiles::default()
        }
    }

    fn review_file(findings: Vec<Finding>) -> TaskFiles {
        TaskFiles {
            findings: Some(Ok(findings)),
            ..TaskFiles::default()
        }
    }

    fn tdd_with_checks(passed: bool, check_retries: u32) -> Task {
        let mut task = task(Some("TDD"));
        task.stage_state.checks = Some(vec![check_result(true), check_result(passed)]);
        task.stage_state.check_retries = check_retries;
        task
    }

    fn started(stage: &str, status: ThreadStatus) -> (Task, HashMap<ThreadId, ThreadStatus>) {
        let mut task = task(Some(stage));
        let thread = ThreadId::new();
        task.stage_state.threads.push(StageThread {
            stage: stage.to_string(),
            thread,
        });
        (task, HashMap::from([(thread, status)]))
    }

    #[test]
    fn stage_agent_stopped_only_when_the_current_stage_thread_is_done() {
        let workflow = default_workflow();
        let stopped = |status| {
            let (task, threads) = started("Plan", status);
            stage_agent_stopped(&workflow, &task, &threads)
        };

        assert!(stopped(ThreadStatus::Done));
        assert!(!stopped(ThreadStatus::Working));
        assert!(!stopped(ThreadStatus::WaitingForInput));
        assert!(!stage_agent_stopped(
            &workflow,
            &task(Some("Plan")),
            &HashMap::new()
        ));
    }

    #[test]
    fn stage_agent_stopped_reads_only_the_latest_thread_of_the_current_stage() {
        let workflow = default_workflow();
        let with_threads = |stage: &str, statuses: [(&str, ThreadStatus); 2]| {
            let mut task = task(Some(stage));
            let mut threads = HashMap::new();
            for (thread_stage, status) in statuses {
                let thread = ThreadId::new();
                task.stage_state.threads.push(StageThread {
                    stage: thread_stage.to_string(),
                    thread,
                });
                threads.insert(thread, status);
            }
            stage_agent_stopped(&workflow, &task, &threads)
        };

        assert!(!with_threads(
            "Plan",
            [
                ("Plan", ThreadStatus::Done),
                ("Plan", ThreadStatus::Working)
            ]
        ));
        assert!(with_threads(
            "Plan",
            [
                ("Plan", ThreadStatus::Working),
                ("Plan", ThreadStatus::Done)
            ]
        ));
        assert!(!with_threads(
            "TDD",
            [("Plan", ThreadStatus::Done), ("Plan", ThreadStatus::Done)]
        ));
    }

    fn greyed(label: &str) -> NextStep {
        NextStep {
            label: label.to_string(),
            action: None,
        }
    }

    fn offered(label: &str, action: StepAction) -> NextStep {
        NextStep {
            label: label.to_string(),
            action: Some(action),
        }
    }

    fn step_after_turn(task: &Task, files: &TaskFiles, checks: ChecksStatus) -> NextStep {
        let threads = task
            .stage_state
            .threads
            .iter()
            .map(|entry| (entry.thread, ThreadStatus::Done))
            .collect();
        next_step(&default_workflow(), task, files, &threads, checks)
    }

    #[test]
    fn a_written_plan_moves_the_task_on() {
        let step = auto_step(
            &default_workflow(),
            &task(Some("Plan")),
            &plan_file("# Plan\n\n## WP1"),
            None,
        );

        assert_eq!(step, AutoStep::Advance);
    }

    #[test]
    fn a_plan_turn_that_only_asked_questions_does_not_move_on() {
        let step = auto_step(
            &default_workflow(),
            &task(Some("Plan")),
            &plan_file("# Old plan"),
            Some("# Old plan"),
        );

        assert_eq!(step, AutoStep::Wait);
    }

    #[test]
    fn green_checks_move_the_task_to_the_review() {
        let step = auto_step(
            &default_workflow(),
            &tdd_with_checks(true, 0),
            &TaskFiles::default(),
            None,
        );

        assert_eq!(step, AutoStep::Advance);
    }

    #[test]
    fn red_checks_go_back_to_the_agent_while_tries_are_left() {
        for check_retries in [0, 1, 2] {
            let step = auto_step(
                &default_workflow(),
                &tdd_with_checks(false, check_retries),
                &TaskFiles::default(),
                None,
            );

            assert_eq!(step, AutoStep::SendCheckFailures, "{check_retries}");
        }
    }

    #[test]
    fn red_checks_stop_the_run_after_three_tries() {
        let step = auto_step(
            &default_workflow(),
            &tdd_with_checks(false, 3),
            &TaskFiles::default(),
            None,
        );

        assert_eq!(step, AutoStep::Stop);
    }

    #[test]
    fn a_check_run_by_hand_resets_the_tries() {
        let mut state = tdd_with_checks(false, 3).stage_state;

        checks_started_by_hand(&mut state);

        assert_eq!(state.check_retries, 0);
    }

    #[test]
    fn a_review_without_unfixed_findings_moves_the_task_on() {
        let step = auto_step(
            &default_workflow(),
            &task(Some("Review")),
            &review_file(Vec::new()),
            None,
        );

        assert_eq!(step, AutoStep::Advance);
    }

    #[test]
    fn an_unfixed_finding_stops_the_run() {
        let step = auto_step(
            &default_workflow(),
            &task(Some("Review")),
            &review_file(vec![finding("f1", "a.rs", 1)]),
            None,
        );

        assert_eq!(step, AutoStep::Wait);
    }

    #[test]
    fn an_mr_turn_end_looks_for_the_mr_until_found() {
        let mut state = StageState::default();
        assert_eq!(turn_follow_up(StageKind::Mr, &state), TurnFollowUp::FindMr);

        state.mr_number = Some(7);
        assert_eq!(turn_follow_up(StageKind::Mr, &state), TurnFollowUp::None);
    }

    #[test]
    fn the_mr_is_recorded_once() {
        let mut state = StageState::default();

        assert!(record_mr_found(&mut state, 7));
        assert!(!record_mr_found(&mut state, 8));
        assert_eq!(state.mr_number, Some(7));
    }

    #[test]
    fn the_next_step_label_follows_each_stage_and_state() {
        let idle = ChecksStatus::Idle;
        let none = TaskFiles::default();
        let (plan, _) = started("Plan", ThreadStatus::Done);
        let (tdd, _) = started("TDD", ThreadStatus::Done);
        let failed = Task {
            stage_state: StageState {
                checks: Some(vec![check_result(false)]),
                ..tdd.stage_state.clone()
            },
            ..tdd.clone()
        };
        let green = Task {
            stage_state: StageState {
                checks: Some(vec![check_result(true)]),
                ..tdd.stage_state.clone()
            },
            ..tdd.clone()
        };
        let (review, _) = started("Review", ThreadStatus::Done);
        let (mr, _) = started("MR", ThreadStatus::Done);
        let mut opened = mr.clone();
        opened.stage_state.mr_number = Some(7);
        let open_findings = review_file(vec![finding("f1", "a.rs", 1), finding("f2", "b.rs", 2)]);

        assert_eq!(
            next_step(
                &default_workflow(),
                &task(Some("Plan")),
                &none,
                &HashMap::new(),
                idle
            ),
            offered("Start Plan", StepAction::Start)
        );
        assert_eq!(
            step_after_turn(&plan, &none, idle),
            greyed("Waiting for the plan")
        );
        assert_eq!(
            step_after_turn(&plan, &plan_file("# Plan"), idle),
            offered("Start TDD", StepAction::Next)
        );
        assert_eq!(
            step_after_turn(&tdd, &none, idle),
            offered("Run checks", StepAction::RunChecks)
        );
        assert_eq!(
            step_after_turn(&tdd, &none, ChecksStatus::Running),
            greyed("Running checks…")
        );
        assert_eq!(
            step_after_turn(&tdd, &none, ChecksStatus::DockerDown),
            offered("Start Docker", StepAction::StartDocker)
        );
        assert_eq!(
            step_after_turn(&failed, &none, idle),
            offered("Run checks again", StepAction::RunChecks)
        );
        assert_eq!(
            step_after_turn(&green, &none, idle),
            offered("Start Review", StepAction::Next)
        );
        assert_eq!(
            step_after_turn(&review, &open_findings, idle),
            greyed("Decide 2 findings")
        );
        assert_eq!(
            step_after_turn(&review, &review_file(Vec::new()), idle),
            offered("Start MR", StepAction::Next)
        );
        assert_eq!(
            step_after_turn(&mr, &none, idle),
            greyed("Waiting for the MR")
        );
        assert_eq!(
            step_after_turn(&opened, &none, idle),
            greyed("MR #7 opened")
        );

        let mut approving = default_workflow();
        approving.stages[0].gate = Gate::Approve;
        let (plan, threads) = started("Plan", ThreadStatus::Done);
        assert_eq!(
            next_step(&approving, &plan, &plan_file("# Plan"), &threads, idle),
            offered("Approve Plan", StepAction::Approve)
        );
    }

    #[test]
    fn the_next_step_is_greyed_out_while_the_agent_works() {
        for (stage, label) in [
            ("Plan", "Planning…"),
            ("TDD", "Implementing…"),
            ("Review", "Reviewing…"),
            ("MR", "Opening MR…"),
        ] {
            for status in [ThreadStatus::Queued, ThreadStatus::Working] {
                let (task, threads) = started(stage, status);

                assert_eq!(
                    next_step(
                        &default_workflow(),
                        &task,
                        &TaskFiles::default(),
                        &threads,
                        ChecksStatus::Idle
                    ),
                    greyed(label)
                );
            }
        }

        let (task, threads) = started("Plan", ThreadStatus::WaitingForInput);
        assert_eq!(
            next_step(
                &default_workflow(),
                &task,
                &TaskFiles::default(),
                &threads,
                ChecksStatus::Idle
            ),
            greyed("Waiting for you")
        );
    }

    #[test]
    fn skip_names_the_current_stage() {
        let workflow = default_workflow();

        assert_eq!(
            skip_label(&workflow, &task(Some("TDD"))).as_deref(),
            Some("Skip TDD")
        );
        assert_eq!(skip_label(&workflow, &task(None)), None);
    }

    #[test]
    fn selecting_an_earlier_session_shows_its_stage_without_moving_the_task() {
        let (plan, review) = (ThreadId::new(), ThreadId::new());
        let mut task = task(Some("Review"));
        for (stage, thread) in [("Plan", plan), ("Review", review)] {
            task.stage_state.threads.push(StageThread {
                stage: stage.to_string(),
                thread,
            });
        }
        let before = task.clone();

        assert_eq!(stage_to_view(&task, plan).as_deref(), Some("Plan"));
        assert_eq!(stage_to_view(&task, review), None);
        assert_eq!(stage_to_view(&task, ThreadId::new()), None);
        assert_eq!(task, before);
    }

    #[test]
    fn going_back_moves_the_task_to_that_stage() {
        let (mut task, _) = started("Review", ThreadStatus::Done);
        task.stage_state.approved = vec!["Plan".to_string(), "TDD".to_string()];
        task.stage_state.check_retries = 3;
        let threads = task.stage_state.threads.clone();

        assert!(go_back_to(&default_workflow(), &mut task, "TDD"));

        assert_eq!(task.stage.as_deref(), Some("TDD"));
        assert_eq!(task.stage_state.approved, ["Plan"]);
        assert_eq!(task.stage_state.check_retries, 0);
        assert_eq!(task.stage_state.threads, threads);
    }

    #[test]
    fn going_back_clears_the_results_of_that_stage_and_every_later_one() {
        let (mut task, _) = started("MR", ThreadStatus::Done);
        task.stage_state.checks = Some(vec![check_result(true)]);
        task.stage_state.check_retries = 2;
        task.stage_state.triage = HashMap::from([("f1".to_string(), Triage::Skip)]);
        task.stage_state.mr_number = Some(7);
        let mut to_review = task.clone();

        assert!(go_back_to(&default_workflow(), &mut to_review, "Review"));
        assert!(go_back_to(&default_workflow(), &mut task, "TDD"));

        assert_eq!(to_review.stage_state.checks, Some(vec![check_result(true)]));
        assert_eq!(to_review.stage_state.check_retries, 2);
        assert!(to_review.stage_state.triage.is_empty());
        assert_eq!(to_review.stage_state.mr_number, Some(7));
        assert_eq!(task.stage_state.checks, None);
        assert_eq!(task.stage_state.check_retries, 0);
        assert!(task.stage_state.triage.is_empty());
        assert_eq!(task.stage_state.mr_number, Some(7));
    }

    #[test]
    fn going_back_to_review_or_earlier_drops_the_review_file() {
        let workflow = default_workflow();
        let paths = paths();

        for stage in ["Plan", "TDD", "Review"] {
            assert_eq!(
                stale_files_going_back(&workflow, stage, &paths),
                std::slice::from_ref(&paths.review_file),
                "{stage}"
            );
        }
        assert!(stale_files_going_back(&workflow, "MR", &paths).is_empty());
        assert!(stale_files_going_back(&workflow, "Deploy", &paths).is_empty());
    }

    #[test]
    fn going_back_to_the_current_or_an_unknown_stage_is_refused() {
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];
        task.stage_state.check_retries = 2;
        let before = task.clone();

        for stage in ["TDD", "Deploy"] {
            assert!(
                !go_back_to(&default_workflow(), &mut task, stage),
                "{stage}"
            );
        }

        assert_eq!(task, before);
    }

    #[test]
    fn the_last_stage_never_moves_on_by_itself() {
        let mut task = task(Some("MR"));
        task.stage_state.mr_number = Some(7);

        let step = auto_step(&default_workflow(), &task, &TaskFiles::default(), None);

        assert_eq!(step, AutoStep::Wait);
    }

    #[test]
    fn a_blank_plan_does_not_move_on() {
        let step = auto_step(
            &default_workflow(),
            &task(Some("Plan")),
            &plan_file("  \n"),
            None,
        );

        assert_eq!(step, AutoStep::Wait);
    }

    #[test]
    fn green_checks_move_on_even_after_the_last_try() {
        let step = auto_step(
            &default_workflow(),
            &tdd_with_checks(true, 3),
            &TaskFiles::default(),
            None,
        );

        assert_eq!(step, AutoStep::Advance);
    }

    #[test]
    fn red_checks_outside_the_tdd_stage_wait() {
        let mut task = tdd_with_checks(false, 0);
        task.stage = Some("Review".to_string());

        let step = auto_step(&default_workflow(), &task, &TaskFiles::default(), None);

        assert_eq!(step, AutoStep::Wait);
    }

    #[test]
    fn a_review_moves_on_only_once_its_findings_changed_since_the_start() {
        let workflow = default_workflow();
        let task = task(Some("Review"));
        let written = review_file(Vec::new());

        assert_eq!(
            auto_step_since(&workflow, &task, &written, &TaskFiles::default()),
            AutoStep::Advance
        );
        assert_eq!(
            auto_step_since(&workflow, &task, &written, &written),
            AutoStep::Wait
        );
    }

    #[test]
    fn a_plan_moves_on_only_once_it_changed_since_the_start() {
        let workflow = default_workflow();
        let task = task(Some("Plan"));
        let written = plan_file("# Plan\n\n## WP1");

        assert_eq!(
            auto_step_since(&workflow, &task, &written, &TaskFiles::default()),
            AutoStep::Advance
        );
        assert_eq!(
            auto_step_since(&workflow, &task, &written, &written),
            AutoStep::Wait
        );
    }

    #[test]
    fn only_a_finished_turn_of_the_active_stage_arms_the_auto_step() {
        let task = task(Some("Review"));

        assert!(arms_auto_step(&task, "Review", &ThreadStatus::Done));
        for status in [
            ThreadStatus::Idle,
            ThreadStatus::Failed("boom".to_string()),
            ThreadStatus::Working,
        ] {
            assert!(!arms_auto_step(&task, "Review", &status), "{status:?}");
        }
        assert!(!arms_auto_step(&task, "TDD", &ThreadStatus::Done));
    }

    #[test]
    fn a_pending_auto_step_is_taken_once_and_only_after_arming() {
        let task = TaskId::new();
        let mut pending = PendingAuto::default();

        assert!(!pending.take(task));

        pending.arm(task);
        assert!(pending.take(task));
        assert!(!pending.take(task));

        pending.arm(task);
        pending.clear(task);
        assert!(!pending.take(task));
    }

    #[test]
    fn only_an_open_mr_counts_as_opened() {
        assert!(mr_opened(MrState::Open));
        assert!(!mr_opened(MrState::Closed));
        assert!(!mr_opened(MrState::Merged));
    }

    #[test]
    fn going_back_forward_is_refused() {
        let mut task = task(Some("TDD"));
        task.stage_state.approved = vec!["Plan".to_string()];
        let before = task.clone();

        for stage in ["Review", "MR"] {
            assert!(
                !go_back_to(&default_workflow(), &mut task, stage),
                "{stage}"
            );
        }

        assert_eq!(task, before);
    }
}
