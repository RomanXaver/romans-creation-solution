use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{App, AppContext as _, Context, Entity, Window};

use super::AppView;
use crate::agents::connection::AgentThread;
use crate::agents::thread::{ThreadId, ThreadOptions, ThreadStatus};
use crate::env::task_env;
use crate::inbox::{self, InboxItem};
use crate::model::{Task, TaskId, TaskKind, WorkspaceId};
use crate::provider::{self, BoardMove};
use crate::stages::checks::{
    CheckPlan, CheckResult, ChecksStatus, check_failures_prompt, docker_running, plan_checks,
    repo_config_or_default, run_checks, start_docker,
};
use crate::stages::drafts;
use crate::stages::findings::{self, Finding, Triage};
use crate::stages::flow::{self, AutoStep, StagePaths, TaskFiles, TurnFollowUp};
use crate::stages::workflow::{StageConfig, artifact_path};
use crate::stages::{IssueRef, MemoryStep, StageKind, StageMove, active_stage, stage_kind};
use crate::ui::agent_view::ReviewNotes;
use crate::ui::notify_error;
use crate::ui::state;
use crate::{paths, store, worktree};

enum CheckRun {
    DockerDown,
    Done(Vec<CheckResult>),
}

struct CheckOutcome {
    warning: Option<String>,
    run: CheckRun,
}

struct StageStart {
    stage: StageConfig,
    artifact: Option<PathBuf>,
    paths: StagePaths,
    extra_prompt: Option<String>,
    fixes: Option<String>,
    review_reset: bool,
}

#[derive(Default)]
struct StageRequest {
    stage: Option<String>,
    extra_prompt: Option<String>,
    fixes: Option<String>,
    fresh: bool,
}

struct StageDirs<'a> {
    files_dir: &'a Path,
    artifact: Option<&'a Path>,
    stale: Option<&'a Path>,
}

impl AppView {
    pub(super) fn stage_paths_of(&self, repo: &str, task: &Task) -> StagePaths {
        flow::stage_paths(
            &self.workflow,
            &paths::agents_dir(),
            &paths::rcs_tasks_dir(),
            repo,
            task,
        )
    }

    pub(super) fn task_paths(&self, task: TaskId) -> Option<StagePaths> {
        let (workspace, task) = state::find_task(&self.state, task)?;
        Some(self.stage_paths_of(&workspace.name, task))
    }

    fn findings_of(&self, task: TaskId) -> Option<Vec<Finding>> {
        self.stage_files
            .get(&task)
            .and_then(|files| files.findings().map(<[Finding]>::to_vec))
    }

    fn finding(&self, task: TaskId, id: &str) -> Option<Finding> {
        self.findings_of(task)?
            .into_iter()
            .find(|finding| finding.id == id)
    }

    pub(super) fn hub_thread(
        &self,
        task: TaskId,
        id: ThreadId,
        cx: &App,
    ) -> Option<Entity<AgentThread>> {
        self.hub
            .read(cx)
            .threads_for(task)
            .into_iter()
            .find(|thread| thread.read(cx).record().id == id)
    }

    fn live_threads(&self, task: TaskId, cx: &App) -> HashMap<ThreadId, ThreadStatus> {
        self.hub
            .read(cx)
            .threads_for(task)
            .iter()
            .map(|thread| {
                let record = thread.read(cx).record();
                (record.id, record.status.clone())
            })
            .collect()
    }

    fn stage_thread(&self, task: &Task, stage: &str, cx: &App) -> Option<Entity<AgentThread>> {
        let live = self.live_threads(task.id, cx);
        let id = flow::thread_for_stage(&task.stage_state, stage, |id| live.contains_key(&id))?;
        self.hub_thread(task.id, id, cx)
    }

    pub(super) fn stage_thread_of_kind(
        &self,
        task: TaskId,
        kind: StageKind,
        cx: &App,
    ) -> Option<Entity<AgentThread>> {
        let stage = flow::stage_of_kind(&self.workflow, kind)?;
        let (_, task) = state::find_task(&self.state, task)?;
        self.stage_thread(task, &stage.name, cx)
    }

    pub(super) fn show_stage_thread(
        &self,
        task: TaskId,
        thread: &Entity<AgentThread>,
        cx: &mut App,
    ) {
        if let Some(agent) = self.agents.get(&task) {
            agent.update(cx, |agent, cx| agent.show_thread(thread, cx));
        }
    }

    pub(super) fn send_to_thread(
        &self,
        thread: &Entity<AgentThread>,
        prompt: String,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let agent = thread.read(cx);
        if agent.record().is_busy() || agent.is_deleting() {
            let title = agent.record().title.clone();
            notify_error(
                format!("The {title} thread is busy. Try again when its turn ends."),
                window,
                cx,
            );
            return false;
        }
        thread.update(cx, |thread, cx| thread.send_prompt(prompt, cx));
        true
    }

    pub(super) fn update_task(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        change: impl FnOnce(&mut Task),
        cx: &mut Context<Self>,
    ) {
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return;
        };
        change(target);
        self.stage_changed(task, cx);
    }

    pub(super) fn stage_changed(&mut self, task: TaskId, cx: &mut Context<Self>) {
        self.save();
        self.push_stage_snapshots(cx);
        self.push_review(task, cx);
        self.refresh_inbox(cx);
        cx.notify();
    }

    pub(super) fn push_stage_snapshots(&self, cx: &mut Context<Self>) {
        for (task, panel) in &self.stage_panels {
            if let Some((_, task)) = state::find_task(&self.state, *task) {
                let threads = self.live_threads(task.id, cx);
                panel.update(cx, |panel, cx| panel.set_task(task, threads, cx));
            }
        }
    }

    pub(super) fn push_review(&self, task: TaskId, cx: &mut Context<Self>) {
        let Some(agent) = self.agents.get(&task) else {
            return;
        };
        let Some((_, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let notes = match target.kind {
            TaskKind::Review { .. } => Some(ReviewNotes::Drafts(
                target.stage_state.review_drafts.clone(),
            )),
            TaskKind::Main | TaskKind::Feature => active_stage(&self.workflow, target)
                .is_some_and(|stage| stage_kind(stage) == StageKind::Review)
                .then(|| ReviewNotes::Findings(self.findings_of(task).unwrap_or_default())),
        };
        agent.update(cx, |agent, cx| agent.set_review(notes, cx));
    }

    pub(super) fn inbox_items(&self, cx: &App) -> Vec<InboxItem> {
        let hub = self.hub.read(cx);
        let none = TaskFiles::default();
        inbox::collect(&self.state, &self.workflow, |task| {
            let threads = hub.threads_for(task.id);
            let any = |status: ThreadStatus| {
                threads
                    .iter()
                    .any(|thread| thread.read(cx).record().status == status)
            };
            flow::task_facts(
                task,
                self.stage_files.get(&task.id).unwrap_or(&none),
                any(ThreadStatus::WaitingForInput),
                any(ThreadStatus::Done),
                false,
            )
        })
    }

    pub(super) fn refresh_inbox(&self, cx: &mut Context<Self>) {
        let Some(inbox) = &self.inbox else {
            return;
        };
        let items = self.inbox_items(cx);
        inbox.update(cx, |inbox, cx| inbox.set_items(items, cx));
    }

    pub(super) fn refresh_all_stage_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tasks: Vec<TaskId> = self
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tasks)
            .filter(|task| task.kind != TaskKind::Main && !task.archived)
            .map(|task| task.id)
            .collect();
        for task in tasks {
            self.refresh_stage_files(task, window, cx);
        }
    }

    pub(super) fn refresh_stage_files(
        &mut self,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(paths) = self.task_paths(task) else {
            return;
        };
        let Some(worktree) =
            state::find_task(&self.state, task).map(|(_, task)| task.worktree.clone())
        else {
            return;
        };
        let read = cx.background_spawn({
            let paths = paths.clone();
            async move { flow::read_task_files(&paths, &worktree) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let files = read.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.stage_files_read(task, paths, files, window, cx)
            });
        })
        .detach();
    }

    fn stage_files_read(
        &mut self,
        task: TaskId,
        paths: StagePaths,
        files: TaskFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((workspace, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let workspace = workspace.id;
        let proposed = flow::memory_proposed(&target.stage_state, files.memory.is_some());
        let reviewing = matches!(target.kind, TaskKind::Review { .. });
        if let Some(panel) = self.stage_panels.get(&task) {
            let files = files.clone();
            panel.update(cx, |panel, cx| panel.set_files(paths, files, window, cx));
        }
        let findings = files
            .findings()
            .map(<[Finding]>::to_vec)
            .filter(|_| reviewing);
        let last_read = self.stage_files.insert(task, files);
        if self.pending_auto.take(task) {
            let at_start = self
                .stage_start_files
                .get(&task)
                .cloned()
                .or(last_read)
                .unwrap_or_default();
            self.run_auto_step(workspace, task, &at_start, window, cx);
        }
        if let Some(findings) = findings
            && self.add_review_drafts(workspace, task, &findings, cx)
        {
            return;
        }
        if proposed {
            self.update_task(
                workspace,
                task,
                |task| task.stage_state.memory = MemoryStep::Proposed,
                cx,
            );
            return;
        }
        self.push_review(task, cx);
        self.refresh_inbox(cx);
        cx.notify();
    }

    pub(super) fn on_stage_turn_ended(
        &mut self,
        task: TaskId,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_stage_files(task, window, cx);
        let Some((workspace, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let Some(stage) = flow::stage_of_thread(&target.stage_state, thread)
            .and_then(|name| self.workflow.stages.iter().find(|stage| stage.name == name))
        else {
            return;
        };
        let workspace = workspace.id;
        let kind = stage_kind(stage);
        let follow_up = flow::turn_follow_up(kind, &target.stage_state);
        let armed = self
            .thread_status(task, thread, cx)
            .is_some_and(|status| flow::arms_auto_step(target, &stage.name, &status));
        if armed && matches!(kind, StageKind::Plan | StageKind::Review) {
            self.pending_auto.arm(task);
        }
        match follow_up {
            TurnFollowUp::RunChecks => {
                if armed {
                    self.auto_checks.arm(task);
                }
                self.update_task(workspace, task, |task| task.stage_state.checks = None, cx);
                self.run_checks(workspace, task, window, cx);
            }
            TurnFollowUp::FindMr => self.find_mr(workspace, task, window, cx),
            TurnFollowUp::None => {}
        }
    }

    fn thread_status(&self, task: TaskId, thread: ThreadId, cx: &App) -> Option<ThreadStatus> {
        let thread = self.hub_thread(task, thread, cx)?;
        Some(thread.read(cx).record().status.clone())
    }

    fn run_auto_step(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        at_start: &TaskFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let none = TaskFiles::default();
        let files = self.stage_files.get(&task).unwrap_or(&none);
        match flow::auto_step_since(&self.workflow, target, files, at_start) {
            AutoStep::Advance => self.move_stage(workspace, task, StageMove::Next, window, cx),
            AutoStep::SendCheckFailures => self.send_check_failures(workspace, task, window, cx),
            AutoStep::Wait | AutoStep::Stop => {}
        }
    }

    fn send_check_failures(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(checks) = state::find_task(&self.state, task)
            .and_then(|(_, target)| target.stage_state.checks.clone())
        else {
            return;
        };
        let Some(thread) = self.stage_thread_of_kind(task, StageKind::Tdd, cx) else {
            notify_error("The TDD thread is gone".to_string(), window, cx);
            return;
        };
        if !self.send_to_thread(&thread, check_failures_prompt(&checks), window, cx) {
            return;
        }
        self.update_task(
            workspace,
            task,
            |task| task.stage_state.check_retries += 1,
            cx,
        );
    }

    pub(super) fn approve_stage(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workflow = self.workflow.clone();
        self.update_task(workspace, task, |task| flow::approve(&workflow, task), cx);
        self.move_stage(workspace, task, StageMove::Next, window, cx);
    }

    pub(super) fn move_stage(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        step: StageMove,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let none = TaskFiles::default();
        let files = self.stage_files.get(&task).unwrap_or(&none);
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return;
        };
        if !flow::apply_move(&self.workflow, target, step, files) {
            return;
        }
        let stage = target.stage.clone().unwrap_or_default();
        self.stage_changed(task, cx);
        self.refresh_stage_files(task, window, cx);
        let thread = state::find_task(&self.state, task)
            .and_then(|(_, target)| self.stage_thread(target, &stage, cx));
        if let Some(thread) = &thread {
            self.show_stage_thread(task, thread, cx);
        }
        if thread.is_none() {
            self.start_stage(workspace, task, window, cx);
        }
    }

    pub(super) fn go_back_to(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        stage: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return;
        };
        if !flow::go_back_to(&self.workflow, target, &stage) {
            return;
        }
        let stale = self
            .task_paths(task)
            .map(|paths| flow::stale_files_going_back(&self.workflow, &stage, &paths))
            .unwrap_or_default();
        let files = self.stage_files.entry(task).or_default();
        if !stale.is_empty() {
            files.findings = None;
        }
        self.stage_start_files.insert(task, files.clone());
        self.stage_changed(task, cx);
        self.drop_stale_files(task, stale, window, cx);
        let thread = state::find_task(&self.state, task)
            .and_then(|(_, target)| self.stage_thread(target, &stage, cx));
        if let Some(thread) = &thread {
            self.show_stage_thread(task, thread, cx);
        }
    }

    fn drop_stale_files(
        &mut self,
        task: TaskId,
        stale: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let removal = cx.background_spawn(async move {
            stale
                .iter()
                .try_for_each(|path| store::remove_if_present(path))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = removal.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(err) = result {
                    notify_error(
                        format!("Could not reset the review file: {err:#}"),
                        window,
                        cx,
                    );
                }
                this.refresh_stage_files(task, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn start_stage(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_stage_with(workspace, task, StageRequest::default(), window, cx);
    }

    pub(super) fn rerun_review(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(review) = flow::stage_of_kind(&self.workflow, StageKind::Review) else {
            return;
        };
        let request = StageRequest {
            stage: Some(review.name.clone()),
            fresh: true,
            ..StageRequest::default()
        };
        self.start_stage_with(workspace, task, request, window, cx);
    }

    fn start_stage_with(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        request: StageRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(stage) = self.pick_stage(task, request.stage.as_deref()) else {
            return;
        };
        if !request.fresh && self.reuse_stage_thread(workspace, task, &stage, &request, window, cx)
        {
            return;
        }
        self.prepare_stage_thread(workspace, task, stage, request, window, cx);
    }

    fn pick_stage(&self, task: TaskId, name: Option<&str>) -> Option<StageConfig> {
        let (_, current) = state::find_task(&self.state, task)?;
        match name {
            Some(name) => self.workflow.stages.iter().find(|stage| stage.name == name),
            None => flow::stage_to_start(&self.workflow, current),
        }
        .cloned()
    }

    fn reuse_stage_thread(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        stage: &StageConfig,
        request: &StageRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(thread) = state::find_task(&self.state, task)
            .and_then(|(_, current)| self.stage_thread(current, &stage.name, cx))
        else {
            return false;
        };
        if let Some(prompt) = request.extra_prompt.clone() {
            if !self.send_to_thread(&thread, prompt, window, cx) {
                return true;
            }
            if let Some(finding) = request.fixes.clone() {
                self.triage(workspace, task, finding, Triage::Fix, cx);
            }
        }
        self.show_stage_thread(task, &thread, cx);
        true
    }

    fn prepare_stage_thread(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        stage: StageConfig,
        request: StageRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.starting.contains(&task) {
            if request.extra_prompt.is_some() {
                notify_error(
                    format!("{} is still starting. Try again in a moment.", stage.name),
                    window,
                    cx,
                );
            }
            return;
        }
        let Some((target, current)) = state::find_task(&self.state, task) else {
            return;
        };
        let (repo, repo_path) = (target.name.clone(), target.repo_path.clone());
        let paths = self.stage_paths_of(&repo, current);
        let artifact = artifact_path(
            &paths::agents_dir(),
            &stage,
            &repo,
            &flow::issue_slug(current),
        );
        let stale = flow::stale_file(stage_kind(&stage), &paths);
        let (issue, title) = (current.issue, current.title.clone());
        let needs_stage = active_stage(&self.workflow, current).is_none();
        self.starting.insert(task);
        if needs_stage {
            let name = stage.name.clone();
            self.update_task(workspace, task, |task| task.stage = Some(name), cx);
        }
        let prepare = cx.background_spawn({
            let (files_dir, artifact, stale) =
                (paths.files_dir.clone(), artifact.clone(), stale.clone());
            async move {
                let dirs = StageDirs {
                    files_dir: &files_dir,
                    artifact: artifact.as_deref(),
                    stale: stale.as_deref(),
                };
                prepare_stage(&repo_path, dirs, issue, &title)
            }
        });
        let start = StageStart {
            stage,
            artifact,
            paths,
            extra_prompt: request.extra_prompt,
            fixes: request.fixes,
            review_reset: stale.is_some(),
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = prepare.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.starting.remove(&task);
                match result {
                    Ok((default_branch, issue)) => {
                        let review_reset = start.review_reset;
                        this.open_stage_thread(workspace, task, start, default_branch, issue, cx);
                        if review_reset {
                            this.refresh_stage_files(task, window, cx);
                        }
                    }
                    Err(err) => notify_error(
                        format!("Could not start {}: {err:#}", start.stage.name),
                        window,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    fn open_stage_thread(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        start: StageStart,
        default_branch: String,
        issue: Option<IssueRef>,
        cx: &mut Context<Self>,
    ) {
        let Some((repo, target)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.name.clone(), target.clone()))
        else {
            return;
        };
        let ctx = flow::prompt_context(
            &repo,
            &target,
            issue,
            start.artifact,
            &start.paths,
            default_branch,
        );
        let options = flow::thread_options(&start.stage, &start.paths, &ctx, start.extra_prompt);
        let thread = self.spawn_stage_thread(&target, &repo, &start.stage, options, cx);
        if start.review_reset
            && let Some(files) = self.stage_files.get_mut(&task)
        {
            files.findings = None;
        }
        let at_start = self.stage_files.get(&task).cloned().unwrap_or_default();
        self.stage_start_files.insert(task, at_start);
        let (fixes, review_reset) = (start.fixes, start.review_reset);
        self.update_task(
            workspace,
            task,
            |task| {
                flow::record_new_thread(
                    &mut task.stage_state,
                    start.stage.name,
                    thread,
                    fixes,
                    review_reset,
                )
            },
            cx,
        );
    }

    pub(super) fn spawn_stage_thread(
        &mut self,
        task: &Task,
        repo: &str,
        stage: &StageConfig,
        options: ThreadOptions,
        cx: &mut Context<Self>,
    ) -> ThreadId {
        let thread = self.hub.update(cx, |hub, cx| {
            hub.new_thread_with(task, repo, &stage.agent, options, cx)
        });
        self.show_stage_thread(task.id, &thread, cx);
        thread.read(cx).record().id
    }

    fn set_checks_status(&mut self, task: TaskId, status: ChecksStatus, cx: &mut Context<Self>) {
        self.checks_status.insert(task, status);
        if let Some(panel) = self.stage_panels.get(&task) {
            panel.update(cx, |panel, cx| panel.set_checks_status(status, cx));
        }
    }

    pub(super) fn run_checks(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.check_runs.request(task) {
            self.start_check_run(workspace, task, window, cx);
        }
    }

    fn start_check_run(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo, worktree)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.name.clone(), target.worktree.clone()))
        else {
            self.check_runs.forget(task);
            return;
        };
        self.set_checks_status(task, ChecksStatus::Running, cx);
        let run = cx.background_spawn(async move { check_worktree(&worktree, &repo) });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = run.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(warning) = outcome.warning {
                    log::warn!("{warning}");
                    window.push_notification(Notification::warning(warning), cx);
                }
                if this.check_runs.finish(task) {
                    this.start_check_run(workspace, task, window, cx);
                    return;
                }
                match outcome.run {
                    CheckRun::DockerDown => {
                        this.set_checks_status(task, ChecksStatus::DockerDown, cx)
                    }
                    CheckRun::Done(results) => {
                        this.set_checks_status(task, ChecksStatus::Idle, cx);
                        this.update_task(
                            workspace,
                            task,
                            |task| task.stage_state.checks = Some(results),
                            cx,
                        );
                        if this.auto_checks.take(task) && this.in_stage(task, StageKind::Tdd) {
                            let at_start = TaskFiles::default();
                            this.run_auto_step(workspace, task, &at_start, window, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn in_stage(&self, task: TaskId, kind: StageKind) -> bool {
        state::find_task(&self.state, task)
            .and_then(|(_, target)| active_stage(&self.workflow, target))
            .is_some_and(|stage| stage_kind(stage) == kind)
    }

    pub(super) fn start_docker(
        &mut self,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = cx.background_spawn(async move { start_docker() });
        cx.spawn_in(window, async move |this, cx| {
            let result = start.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.set_checks_status(task, ChecksStatus::Idle, cx);
                    window.push_notification(
                        Notification::info("Docker is starting. Run the checks when it is up."),
                        cx,
                    );
                }
                Err(err) => notify_error(format!("Could not start Docker: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn triage(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        finding: String,
        triage: Triage,
        cx: &mut Context<Self>,
    ) {
        self.update_task(
            workspace,
            task,
            |task| {
                task.stage_state.triage.insert(finding, triage);
            },
            cx,
        );
    }

    pub(super) fn fix_finding(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        finding: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(found) = self.finding(task, &finding) else {
            return;
        };
        let Some(tdd) = flow::stage_of_kind(&self.workflow, StageKind::Tdd) else {
            notify_error(
                "The workflow has no TDD stage to send the fix to".to_string(),
                window,
                cx,
            );
            return;
        };
        let request = StageRequest {
            stage: Some(tdd.name.clone()),
            extra_prompt: Some(findings::fix_prompt(&found)),
            fixes: Some(finding),
            fresh: false,
        };
        self.start_stage_with(workspace, task, request, window, cx);
    }

    pub(super) fn skip_finding(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        finding: String,
        cx: &mut Context<Self>,
    ) {
        self.triage(workspace, task, finding, Triage::Skip, cx);
    }

    pub(super) fn ask_finding(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        finding: String,
        question: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(found) = self.finding(task, &finding) else {
            return;
        };
        let Some(thread) = self.stage_thread_of_kind(task, StageKind::Review, cx) else {
            notify_error("The review thread is gone".to_string(), window, cx);
            return;
        };
        if !self.send_to_thread(&thread, findings::ask_prompt(&found, &question), window, cx) {
            return;
        }
        self.show_stage_thread(task, &thread, cx);
        self.triage(workspace, task, finding, Triage::Asked, cx);
    }

    fn find_mr(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, branch)) =
            state::find_task(&self.state, task).and_then(|(workspace, target)| {
                Some((workspace.repo_path.clone(), target.branch.clone()?))
            })
        else {
            return;
        };
        let lookup = cx.background_spawn(async move {
            provider::for_repo(&repo_path)?.merge_request_for_branch(&branch)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = lookup.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Some(mr)) if flow::mr_opened(mr.state) => {
                    this.mr_found(workspace, task, mr.number, window, cx)
                }
                Ok(_) => log::info!("no open merge request yet for task {task:?}"),
                Err(err) => log::warn!("could not look up the merge request: {err:#}"),
            });
        })
        .detach();
    }

    fn mr_found(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        number: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return;
        };
        if !flow::record_mr_found(&mut target.stage_state, number) {
            return;
        }
        self.stage_changed(task, cx);
        let Some(paths) = self.task_paths(task) else {
            return;
        };
        if let Some(thread) = self.stage_thread_of_kind(task, StageKind::Mr, cx) {
            let prompt = drafts::memory_prompt(&paths.memory_file);
            self.send_to_thread(&thread, prompt, window, cx);
        }
    }

    pub(super) fn move_issue_to_review(
        &mut self,
        workspace: WorkspaceId,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        let moving = cx.background_spawn(async move {
            provider::for_repo(&repo_path)?.move_issue(id, BoardMove::ReadyToReview)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = moving.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.refresh_board(workspace, window, cx),
                Err(err) => notify_error(
                    format!("Could not move issue #{id} to ready to review: {err:#}"),
                    window,
                    cx,
                ),
            });
        })
        .detach();
    }

    pub(super) fn accept_memory(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self
            .stage_files
            .get(&task)
            .and_then(|files| files.memory.clone())
        else {
            return;
        };
        let accept =
            cx.background_spawn(async move { drafts::accept_memory(&draft, &paths::memory_dir()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = accept.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(path) => {
                    this.settle_memory(workspace, task, MemoryStep::Accepted, cx);
                    window.push_notification(
                        Notification::success(format!("Saved the memory to {}", path.display())),
                        cx,
                    );
                }
                Err(err) => notify_error(format!("Could not save the memory: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    pub(super) fn drop_memory(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(paths) = self.task_paths(task) else {
            return;
        };
        let removal = cx.background_spawn(async move { drafts::drop_memory(&paths.memory_file) });
        cx.spawn_in(window, async move |this, cx| {
            let result = removal.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.settle_memory(workspace, task, MemoryStep::Dropped, cx),
                Err(err) => notify_error(format!("Could not drop the memory: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn settle_memory(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        step: MemoryStep,
        cx: &mut Context<Self>,
    ) {
        let files = self.stage_files.entry(task).or_default();
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return;
        };
        flow::settle_memory(&mut target.stage_state, files, step);
        self.stage_changed(task, cx);
    }
}

fn prepare_stage(
    repo_path: &Path,
    dirs: StageDirs,
    issue: Option<u64>,
    title: &str,
) -> Result<(String, Option<IssueRef>)> {
    std::fs::create_dir_all(dirs.files_dir)
        .with_context(|| format!("create {}", dirs.files_dir.display()))?;
    if let Some(parent) = dirs.artifact.and_then(Path::parent) {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if let Some(stale) = dirs.stale {
        store::remove_if_present(stale)?;
    }
    let default_branch = worktree::default_branch(repo_path);
    let issue = issue.map(|id| fetch_issue(repo_path, id, title));
    Ok((default_branch, issue))
}

fn fetch_issue(repo_path: &Path, id: u64, title: &str) -> IssueRef {
    match provider::for_repo(repo_path).and_then(|provider| provider.issue(id)) {
        Ok(detail) => IssueRef {
            id,
            title: detail.issue.title,
            body: detail.issue.body,
        },
        Err(err) => {
            log::warn!("could not fetch issue #{id}, using the task title: {err:#}");
            IssueRef {
                id,
                title: title.to_string(),
                body: String::new(),
            }
        }
    }
}

fn check_worktree(worktree: &Path, repo: &str) -> CheckOutcome {
    let (config, warning) = repo_config_or_default(worktree);
    let docker_up = !config.needs_docker || docker_running();
    let run = match plan_checks(worktree, &config, docker_up) {
        CheckPlan::DockerDown => CheckRun::DockerDown,
        CheckPlan::Run(commands) => {
            CheckRun::Done(run_checks(worktree, &task_env(repo), &commands))
        }
    };
    CheckOutcome { warning, run }
}
