use anyhow::Context as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{AppContext as _, Context, Window};

use super::AppView;
use crate::model::{Selection, TaskId, TaskKind, WorkspaceId};
use crate::provider::{self, MergeRequest, ReviewOutcome, ReviewVerdict};
use crate::stages::findings::Finding;
use crate::stages::flow;
use crate::stages::review::{
    add_new_drafts, confirm_text, draft_ask_prompt, drop_draft, postable_drafts, review_context,
    review_submission, review_to_post,
};
use crate::stages::workflow::default_workflow;
use crate::stages::{StageKind, StageThread, task_files_dir};
use crate::ui::dialogs::open_confirm_dialog;
use crate::ui::{notify_error, state};
use crate::{paths, worktree};

impl AppView {
    pub(super) fn start_review_task(
        &mut self,
        workspace: WorkspaceId,
        mr: MergeRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(task) = state::review_task_for(&self.state, workspace, mr.number) {
            self.select(Selection::Task(workspace, task), window, cx);
            return;
        }
        let Some((repo_path, repo)) = self.workspace_repo(workspace) else {
            return;
        };
        let number = mr.number;
        if !self.review_busy.insert((workspace, number)) {
            return;
        }
        let path = worktree::review_worktree_path(&paths::worktrees_root(), &repo, number);
        let task = state::new_review_task(number, &mr.title, path.clone());
        let files_dir = task_files_dir(&paths::rcs_tasks_dir(), task.id);
        let target = mr.target_branch.clone();
        let creation = cx.background_spawn(async move {
            let head_ref = provider::for_repo(&repo_path)?.head_ref(number);
            worktree::create_review_worktree(&repo_path, &head_ref, &target, &path)?;
            std::fs::create_dir_all(&files_dir)
                .with_context(|| format!("create {}", files_dir.display()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = creation.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.review_busy.remove(&(workspace, number));
                match result {
                    Ok(()) => {
                        let id = task.id;
                        this.add_task(workspace, task, false, window, cx);
                        this.start_reviewer(workspace, id, &mr, window, cx);
                    }
                    Err(err) => notify_error(
                        format!("Could not start the review of !{number}: {err:#}"),
                        window,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    fn start_reviewer(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        mr: &MergeRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo, target)) = state::find_task(&self.state, task)
            .map(|(workspace, task)| (workspace.name.clone(), task.clone()))
        else {
            return;
        };
        let Some(stage) = flow::stage_of_kind(&self.workflow, StageKind::Review)
            .cloned()
            .or_else(|| flow::stage_of_kind(&default_workflow(), StageKind::Review).cloned())
        else {
            notify_error("The workflow has no review stage".to_string(), window, cx);
            return;
        };
        let paths = self.stage_paths_of(&repo, &target);
        let ctx = review_context(&repo, mr, &paths);
        let options = flow::thread_options(&stage, &paths, &ctx, None);
        let thread = self.spawn_stage_thread(&target, &repo, &stage, options, cx);
        let entry = StageThread {
            stage: stage.name,
            thread,
        };
        self.update_task(
            workspace,
            task,
            |task| task.stage_state.threads.push(entry),
            cx,
        );
    }

    pub(super) fn add_review_drafts(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        findings: &[Finding],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = state::task_mut(&mut self.state, workspace, task) else {
            return false;
        };
        if !add_new_drafts(&mut target.stage_state, findings) {
            return false;
        }
        self.stage_changed(task, cx);
        true
    }

    pub(super) fn edit_review_draft(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        index: usize,
        body: String,
        cx: &mut Context<Self>,
    ) {
        self.update_task(
            workspace,
            task,
            |task| {
                if let Some(draft) = task.stage_state.review_drafts.get_mut(index) {
                    draft.body = body;
                }
            },
            cx,
        );
    }

    pub(super) fn drop_review_draft(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        self.update_task(
            workspace,
            task,
            |task| drop_draft(&mut task.stage_state, index),
            cx,
        );
    }

    pub(super) fn ask_review_draft(
        &mut self,
        task: TaskId,
        index: usize,
        question: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = state::find_task(&self.state, task)
            .and_then(|(_, target)| target.stage_state.review_drafts.get(index).cloned())
        else {
            return;
        };
        let Some(thread) = self.stage_thread_of_kind(task, StageKind::Review, cx) else {
            notify_error("The review thread is gone".to_string(), window, cx);
            return;
        };
        if self.send_to_thread(&thread, draft_ask_prompt(&draft, &question), window, cx) {
            self.show_stage_thread(task, &thread, cx);
        }
    }

    pub(super) fn submit_review(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        verdict: ReviewVerdict,
        summary: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let TaskKind::Review { number } = target.kind else {
            return;
        };
        if target.stage_state.review_posted {
            return;
        }
        let comments = postable_drafts(&target.stage_state.review_drafts).len();
        let (title, body) = confirm_text(verdict, number, comments);
        let view = cx.entity();
        open_confirm_dialog(
            title.into(),
            body,
            "Post review",
            window,
            cx,
            move |window, cx| {
                let summary = summary.clone();
                view.update(cx, |this, cx| {
                    this.post_review(workspace, task, verdict, summary, window, cx)
                });
            },
        );
    }

    fn post_review(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        verdict: ReviewVerdict,
        summary: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, (number, drafts))) =
            state::find_task(&self.state, task).and_then(|(workspace, target)| {
                Some((workspace.repo_path.clone(), review_to_post(target)?))
            })
        else {
            return;
        };
        if !self.review_busy.insert((workspace, number)) {
            return;
        }
        let posting = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo_path)?;
            let diff = provider.diff(number)?;
            let (body, mut comments) = review_submission(&summary, &drafts, &diff);
            provider::fill_context_lines(&diff, &mut comments);
            provider.submit_review(number, verdict, &body, &comments)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = posting.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.review_busy.remove(&(workspace, number));
                match result {
                    Ok(outcome) => {
                        this.update_task(
                            workspace,
                            task,
                            |task| task.stage_state.review_posted = true,
                            cx,
                        );
                        let notification = match outcome {
                            ReviewOutcome::Posted => {
                                Notification::success(format!("Posted the review on !{number}"))
                            }
                            ReviewOutcome::PostedVerdictFailed(err) => {
                                log::warn!("verdict on !{number} failed: {err}");
                                Notification::warning(format!(
                                    "The comments on !{number} are posted, but the verdict failed: {err}"
                                ))
                            }
                        };
                        window.push_notification(notification, cx);
                        this.open_archive(workspace, task, window, cx);
                    }
                    Err(err) => notify_error(
                        format!("Could not post the review on !{number}: {err:#}"),
                        window,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }
}
