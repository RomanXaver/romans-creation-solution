use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::drafts::{MemoryDraft, MrDraft, read_memory_draft, read_mr_draft};
use super::findings::{Finding, Triage, read_findings, relative_to};
use super::workflow::{StageConfig, Workflow, artifact_path};
use super::{
    IssueRef, MemoryStep, PromptContext, REVIEW_FILE_ENV, StageKind, StageMove, StageState,
    StageThread, active_stage, first_prompt, gate_open, move_stage, stage_kind, task_files_dir,
};
use crate::agents::thread::{ThreadId, ThreadOptions, ThreadStatus};
use crate::inbox::TaskFacts;
use crate::model::{Task, TaskKind};
use crate::provider;
use crate::worktree;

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

#[derive(Clone, Debug, PartialEq)]
pub struct StagePaths {
    pub files_dir: PathBuf,
    pub plan: Option<PathBuf>,
    pub review_file: PathBuf,
    pub mr_file: PathBuf,
    pub memory_file: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskFiles {
    pub plan: Option<String>,
    pub findings: Option<Result<Vec<Finding>, String>>,
    pub mr_draft: Option<Result<MrDraft, String>>,
    pub memory: Option<MemoryDraft>,
}

impl TaskFiles {
    pub fn findings(&self) -> Option<&[Finding]> {
        self.findings.as_ref()?.as_deref().ok()
    }

    pub fn mr_draft(&self) -> Option<&MrDraft> {
        self.mr_draft.as_ref()?.as_ref().ok()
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
        StageKind::Mr if state.mr_sent && state.mr_number.is_none() => TurnFollowUp::FindMr,
        _ => TurnFollowUp::None,
    }
}

pub fn memory_proposed(state: &StageState, has_memory_draft: bool) -> bool {
    has_memory_draft && state.mr_number.is_some() && state.memory == MemoryStep::None
}

pub fn record_mr_found(state: &mut StageState, number: u64) -> bool {
    if !state.mr_sent || state.mr_number.is_some() {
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
    findings: Option<&[Finding]>,
) -> bool {
    let Some(stage) = stage else {
        return false;
    };
    match step {
        StageMove::Next => gate_open(stage, state, findings),
        StageMove::Back | StageMove::Skip => true,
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
    findings: Option<&[Finding]>,
) -> bool {
    let stage = active_stage(workflow, task);
    if !can_move(step, stage, &task.stage_state, findings) {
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

pub fn starts_after_move(step: StageMove, has_thread: bool) -> bool {
    step != StageMove::Back && !has_thread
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
        mr_file: files_dir.join("mr.json"),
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
        mr_file: paths.mr_file.clone(),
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
        mr_draft: read_or_error(&paths.mr_file, read_mr_draft),
        memory: read_if_present(&paths.memory_file, read_memory_draft),
    }
}

pub fn task_facts(
    task: &Task,
    files: &TaskFiles,
    waiting_for_permission: bool,
    reviewer_done: bool,
) -> TaskFacts {
    TaskFacts {
        waiting_for_permission,
        has_plan: files.plan.is_some(),
        open_findings: files
            .findings()
            .map_or(0, |findings| open_findings(findings, &task.stage_state)),
        has_mr_draft: files.mr_draft().is_some(),
        has_review: files.findings().is_some(),
        reviewer_done,
    }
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
    use crate::stages::workflow::default_workflow;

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
            mr_draft: Some(Ok(MrDraft {
                commit_message: "feat: cart".to_string(),
                title: "Add cart".to_string(),
                body: "Closes #12".to_string(),
            })),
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
    fn an_mr_turn_end_looks_for_the_mr_only_after_it_was_sent_and_until_found() {
        let mut state = StageState::default();
        assert_eq!(turn_follow_up(StageKind::Mr, &state), TurnFollowUp::None);

        state.mr_sent = true;
        assert_eq!(turn_follow_up(StageKind::Mr, &state), TurnFollowUp::FindMr);

        state.mr_number = Some(7);
        assert_eq!(turn_follow_up(StageKind::Mr, &state), TurnFollowUp::None);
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
    fn a_merge_request_found_before_the_mr_was_sent_changes_nothing() {
        let mut state = StageState::default();

        assert!(!record_mr_found(&mut state, 7));
        assert_eq!(state.mr_number, None);
    }

    #[test]
    fn the_merge_request_is_recorded_once_after_it_was_sent() {
        let mut state = StageState {
            mr_sent: true,
            ..StageState::default()
        };

        assert!(record_mr_found(&mut state, 7));
        assert!(!record_mr_found(&mut state, 8));
        assert_eq!(state.mr_number, Some(7));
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
    fn next_needs_an_open_gate_but_back_and_skip_do_not() {
        let tdd = named("TDD");
        let mut state = StageState::default();

        assert!(!can_move(StageMove::Next, Some(&tdd), &state, None));
        assert!(can_move(StageMove::Skip, Some(&tdd), &state, None));
        assert!(can_move(StageMove::Back, Some(&tdd), &state, None));

        state.checks = Some(vec![CheckResult {
            command: "cargo test".to_string(),
            passed: true,
            output: String::new(),
        }]);
        assert!(can_move(StageMove::Next, Some(&tdd), &state, None));
    }

    #[test]
    fn nothing_moves_without_an_active_stage() {
        let state = StageState::default();

        assert!(!can_move(StageMove::Skip, None, &state, None));
        assert!(!can_move(StageMove::Back, None, &state, None));
    }

    #[test]
    fn next_on_triaged_findings_marks_review_done_and_moves_to_mr() {
        let workflow = default_workflow();
        let mut task = task(Some("Review"));
        let findings = [finding("f1", "a.rs", 1)];
        task.stage_state
            .triage
            .insert("f1".to_string(), Triage::Skip);

        assert!(apply_move(
            &workflow,
            &mut task,
            StageMove::Next,
            Some(&findings)
        ));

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
            Some(&[finding("f1", "a.rs", 1)])
        ));

        assert_eq!(task, before);
    }

    #[test]
    fn skip_moves_on_without_marking_the_stage_done() {
        let workflow = default_workflow();
        let mut task = task(Some("TDD"));

        assert!(apply_move(&workflow, &mut task, StageMove::Skip, None));

        assert_eq!(task.stage.as_deref(), Some("Review"));
        assert!(task.stage_state.approved.is_empty());
    }

    #[test]
    fn moving_past_the_last_stage_does_nothing() {
        let workflow = default_workflow();
        let mut task = task(Some("MR"));

        assert!(!apply_move(&workflow, &mut task, StageMove::Skip, None));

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
    fn a_stage_without_a_thread_starts_after_next_or_skip_but_not_after_back() {
        assert!(starts_after_move(StageMove::Next, false));
        assert!(starts_after_move(StageMove::Skip, false));
        assert!(!starts_after_move(StageMove::Back, false));
        assert!(!starts_after_move(StageMove::Next, true));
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
            mr_file: dir.path().join("mr.json"),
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
                mr_file: task_dir.join("mr.json"),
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
        assert_eq!(ctx.mr_file, paths.mr_file);
        assert_eq!(ctx.memory_file, paths.memory_file);
        assert_eq!(ctx.default_branch, "main");
    }

    #[test]
    fn missing_stage_files_read_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: Some(dir.path().join("plan.md")),
            review_file: dir.path().join("review.json"),
            mr_file: dir.path().join("mr.json"),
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
            mr_file: dir.path().join("mr.json"),
            memory_file: dir.path().join("memory.md"),
        };
        std::fs::write(paths.plan.as_ref().unwrap(), "# Plan").unwrap();
        std::fs::write(&paths.review_file, "[]").unwrap();

        let files = read_task_files(&paths, Path::new("/wt"));

        assert_eq!(files.plan.as_deref(), Some("# Plan"));
        assert_eq!(files.findings(), Some([].as_slice()));
    }

    #[test]
    fn broken_review_and_mr_files_read_as_their_errors() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StagePaths {
            files_dir: dir.path().to_path_buf(),
            plan: None,
            review_file: dir.path().join("review.json"),
            mr_file: dir.path().join("mr.json"),
            memory_file: dir.path().join("memory.md"),
        };
        std::fs::write(&paths.review_file, "[{").unwrap();
        std::fs::write(&paths.mr_file, "{}").unwrap();

        let files = read_task_files(&paths, Path::new("/wt"));

        assert!(matches!(&files.findings, Some(Err(error)) if error.contains("review.json")));
        assert!(matches!(&files.mr_draft, Some(Err(error)) if error.contains("mr.json")));
        assert_eq!(files.findings(), None);
        assert_eq!(files.mr_draft(), None);
    }

    #[test]
    fn task_facts_report_which_files_were_read() {
        let facts = task_facts(&task(Some("Plan")), &files_with_all(), false, false);

        assert!(facts.has_plan);
        assert!(facts.has_mr_draft);
        assert!(facts.has_review);
        assert_eq!(
            task_facts(&task(None), &TaskFiles::default(), false, false),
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
            task_facts(&review, &files_with_all(), false, false).open_findings,
            1
        );
    }

    #[test]
    fn permission_requests_and_finished_reviewers_pass_through() {
        let facts = task_facts(&task(None), &TaskFiles::default(), true, true);

        assert!(facts.waiting_for_permission);
        assert!(facts.reviewer_done);
    }
}
