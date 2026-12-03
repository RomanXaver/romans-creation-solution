use std::path::PathBuf;

use anyhow::Result;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{AppContext as _, Context, Window};

use super::AppView;
use crate::agents::hub::TaskAgentStatus;
use crate::model::{Selection, Task, TaskId, TaskKind, View, WorkspaceId};
use crate::provider::{self, BoardMove, DropAction, Issue, MergeRequest, ReviewThread};
use crate::stages::flow::{self, StagePaths};
use crate::ui::dialogs::{self, TextPrompt};
use crate::ui::{notify_error, state};
use crate::{paths, worktree};

#[derive(Clone)]
struct CleanUp {
    task: TaskId,
    branch: Option<String>,
    worktree: PathBuf,
    paths: StagePaths,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    AssignAndMove,
    Assign,
    AssignAndShow,
}

impl AppView {
    pub(super) fn start_issue_task(
        &mut self,
        workspace: WorkspaceId,
        issue: Issue,
        claim: Claim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let branch = provider::issue_branch(issue.id, &issue.title);
        if let Some(task) =
            state::task_for_issue_or_branch(&self.state, workspace, issue.id, &branch)
        {
            self.select(Selection::Task(workspace, task), window, cx);
            return;
        }
        self.create_feature_task(
            workspace,
            issue.title,
            branch,
            Some((issue.id, claim)),
            window,
            cx,
        );
    }

    pub(super) fn drop_issue(
        &mut self,
        workspace: WorkspaceId,
        issue: Issue,
        to: String,
        columns: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, repo)) = self.workspace_repo(workspace) else {
            return;
        };
        let branch = provider::issue_branch(issue.id, &issue.title);
        let path = worktree::feature_worktree_path(&paths::worktrees_root(), &repo, &branch);
        let task = state::task_for_issue(&self.state, workspace, issue.id);
        let task_worktree = task
            .and_then(|task| state::find_task(&self.state, task))
            .map(|(_, target)| target.worktree.clone());
        if self.worktree_busy.contains(&path)
            || task_worktree.is_some_and(|worktree| self.worktree_busy.contains(&worktree))
        {
            return;
        }
        let has_task = task.is_some();
        let action = match provider::drop_action(columns, &issue.column, &to, has_task) {
            DropAction::Start
                if state::task_for_issue_or_branch(&self.state, workspace, issue.id, &branch)
                    .is_some() =>
            {
                DropAction::Move
            }
            action => action,
        };
        match action {
            DropAction::Stay => {}
            DropAction::CleanUp => self.open_clean_up(workspace, issue, to, window, cx),
            DropAction::Move => self.move_issue_to_column(
                workspace,
                issue,
                to,
                move |this, window, cx| this.refresh_board(workspace, window, cx),
                window,
                cx,
            ),
            DropAction::Start => {
                let claim = if provider::can_start_task(&issue.column) {
                    Claim::AssignAndShow
                } else {
                    Claim::Assign
                };
                self.move_issue_to_column(
                    workspace,
                    issue.clone(),
                    to,
                    move |this, window, cx| {
                        this.start_issue_task(workspace, issue, claim, window, cx)
                    },
                    window,
                    cx,
                )
            }
        }
    }

    fn open_clean_up(
        &mut self,
        workspace: WorkspaceId,
        issue: Issue,
        to: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = state::task_for_issue(&self.state, workspace, issue.id) else {
            return;
        };
        let Some(paths) = self.task_paths(task) else {
            return;
        };
        let Some((repo_path, target)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.repo_path.clone(), target))
        else {
            return;
        };
        let (title, worktree_path) = (target.title.clone(), target.worktree.clone());
        let clean_up = CleanUp {
            task,
            branch: target.branch.clone(),
            worktree: worktree_path.clone(),
            paths,
        };
        let check = cx.background_spawn(async move {
            let unsaved = worktree::unsaved_work(&repo_path, &worktree_path).map_err(|err| {
                log::warn!(
                    "could not check for unsaved work in {}: {err:#}",
                    worktree_path.display()
                );
                format!("{err:#}")
            });
            dialogs::clean_up_lines(&unsaved, &worktree::default_branch(&repo_path))
        });
        cx.spawn_in(window, async move |this, cx| {
            let lines = check.await;
            let _ = this.update_in(cx, |_, window, cx| {
                let view = cx.entity();
                let column = to.clone();
                dialogs::open_clean_up_dialog(
                    title,
                    column,
                    lines,
                    window,
                    cx,
                    move |window, cx| {
                        let (issue, to, clean_up) = (issue.clone(), to.clone(), clean_up.clone());
                        view.update(cx, |this, cx| {
                            this.clean_up_issue(workspace, issue, to, clean_up, window, cx)
                        });
                    },
                );
            });
        })
        .detach();
    }

    fn clean_up_issue(
        &mut self,
        workspace: WorkspaceId,
        issue: Issue,
        to: String,
        clean_up: CleanUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        if !self.worktree_busy.insert(clean_up.worktree.clone()) {
            self.refresh_board(workspace, window, cx);
            return;
        }
        let (id, from) = (issue.id, issue.column);
        if let Some(board) = self.boards.get(&workspace) {
            board.update(cx, |board, cx| board.place(id, &to, cx));
        }
        let branch = clean_up.branch.clone();
        let removal = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo_path)?;
            let issue_move = provider::IssueMove {
                id,
                from: &from,
                to: &to,
            };
            provider::remove_remote_work(
                provider.as_ref(),
                branch.as_deref(),
                issue_move,
                |branch| worktree::delete_remote_branch(&repo_path, branch),
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = removal.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.delete_cleaned_up(workspace, clean_up, window, cx),
                Err(err) => {
                    this.worktree_busy.remove(&clean_up.worktree);
                    notify_error(
                        format!("Could not clean up issue #{id}: {err:#}"),
                        window,
                        cx,
                    );
                    this.refresh_board(workspace, window, cx);
                }
            });
        })
        .detach();
    }

    fn delete_cleaned_up(
        &mut self,
        workspace: WorkspaceId,
        clean_up: CleanUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CleanUp {
            task,
            worktree,
            paths,
            ..
        } = clean_up;
        if state::find_task(&self.state, task).is_none() {
            self.worktree_busy.remove(&worktree);
            self.refresh_board(workspace, window, cx);
            return;
        }
        let failed_worktree = worktree.clone();
        self.delete(
            workspace,
            task,
            window,
            cx,
            move |this, window, cx| {
                this.worktree_busy.remove(&worktree);
                if let Err(err) = flow::delete_task_files(&paths) {
                    notify_error(
                        format!("Could not delete the task files: {err:#}"),
                        window,
                        cx,
                    );
                }
                this.refresh_board(workspace, window, cx);
            },
            move |this, err, window, cx| {
                this.worktree_busy.remove(&failed_worktree);
                notify_error(
                    format!(
                        "Could not remove the worktree: {err:#}. Use Delete on the task in the sidebar to finish."
                    ),
                    window,
                    cx,
                );
                this.refresh_board(workspace, window, cx);
            },
        );
    }

    fn move_issue_to_column(
        &mut self,
        workspace: WorkspaceId,
        issue: Issue,
        to: String,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        let (id, from) = (issue.id, issue.column);
        if let Some(board) = self.boards.get(&workspace) {
            board.update(cx, |board, cx| board.place(id, &to, cx));
        }
        let moving = cx.background_spawn(async move {
            provider::for_repo(&repo_path)?.move_to_column(id, &from, &to)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = moving.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => then(this, window, cx),
                Err(err) => {
                    notify_error(format!("Could not move issue #{id}: {err:#}"), window, cx);
                    this.refresh_board(workspace, window, cx);
                }
            });
        })
        .detach();
    }

    fn create_issue_task(
        &mut self,
        workspace: WorkspaceId,
        title: String,
        description: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        let creation = cx.background_spawn(async move {
            provider::for_repo(&repo_path)?.create_issue(&title, &description)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = creation.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(issue) => {
                    this.start_issue_task(workspace, issue, Claim::AssignAndMove, window, cx);
                    this.refresh_board(workspace, window, cx);
                }
                Err(err) => {
                    notify_error(format!("Could not create the issue: {err:#}"), window, cx)
                }
            });
        })
        .detach();
    }

    fn claim_issue(
        &mut self,
        workspace: WorkspaceId,
        id: u64,
        claim: Claim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        let claiming = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo_path)?;
            provider.assign_to_me(id)?;
            if claim == Claim::AssignAndMove {
                provider.move_issue(id, BoardMove::InProgress)?;
            }
            anyhow::Ok(())
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = claiming.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.refresh_board(workspace, window, cx),
                Err(err) => {
                    let message = match claim {
                        Claim::AssignAndMove => {
                            format!("Could not assign issue #{id} and move it to in progress")
                        }
                        Claim::Assign | Claim::AssignAndShow => {
                            format!("Could not assign issue #{id}")
                        }
                    };
                    notify_error(format!("{message}: {err:#}"), window, cx);
                    this.refresh_board(workspace, window, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_board(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(board) = self.boards.get(&workspace) {
            board.update(cx, |board, cx| board.refresh(window, cx));
        }
    }

    pub(super) fn address_comments(
        &mut self,
        workspace: WorkspaceId,
        mr: MergeRequest,
        threads: Vec<ReviewThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = provider::task_prompt_for_threads(&mr, &threads);
        self.prompt_on_branch(workspace, mr, prompt, window, cx);
    }

    pub(super) fn resolve_conflicts(
        &mut self,
        workspace: WorkspaceId,
        mr: MergeRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = match provider::resolve_conflicts_prompt(&mr) {
            Ok(prompt) => prompt,
            Err(err) => {
                notify_error(format!("{err:#}"), window, cx);
                return;
            }
        };
        if let Some(task) = state::task_for_branch(&self.state, workspace, &mr.source_branch)
            && self.agent_running(task, &mr.source_branch, window, cx)
        {
            return;
        }
        self.prompt_on_branch(workspace, mr, prompt, window, cx);
    }

    pub(super) fn resolve_local_conflicts(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(branch) = state::find_task(&self.state, task).map(|(_, target)| {
            target
                .branch
                .clone()
                .unwrap_or_else(|| target.title.clone())
        }) else {
            return;
        };
        if self.agent_running(task, &branch, window, cx) {
            return;
        }
        let prompt = provider::resolve_local_conflicts_prompt();
        self.prompt_new_thread(workspace, task, prompt, window, cx);
    }

    fn agent_running(
        &self,
        task: TaskId,
        branch: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .hub
            .read(cx)
            .task_status(task, cx)
            .is_some_and(TaskAgentStatus::is_active)
        {
            return false;
        }
        window.push_notification(
            Notification::info(format!("An agent is already working on {branch}")),
            cx,
        );
        true
    }

    fn prompt_on_branch(
        &mut self,
        workspace: WorkspaceId,
        mr: MergeRequest,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(task) = state::task_for_branch(&self.state, workspace, &mr.source_branch) {
            self.prompt_new_thread(workspace, task, prompt, window, cx);
            return;
        }
        let Some((repo_path, repo)) = self.workspace_repo(workspace) else {
            return;
        };
        let branch = mr.source_branch;
        let path = worktree::feature_worktree_path(&paths::worktrees_root(), &repo, &branch);
        let task = state::new_feature_task(mr.title, branch.clone(), path.clone(), None);
        self.add_task_in_background(
            workspace,
            task,
            move || worktree::create_branch_worktree(&repo_path, &branch, &path).map(|()| false),
            move |this, task, window, cx| {
                this.prompt_new_thread(workspace, task, prompt, window, cx)
            },
            window,
            cx,
        );
    }

    fn prompt_new_thread(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo, target)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.name.clone(), target.clone()))
        else {
            return;
        };
        let Some(agent) = self.hub.read(cx).agents().first().map(|a| a.name.clone()) else {
            notify_error(
                "No agent is configured in agents.toml".to_string(),
                window,
                cx,
            );
            return;
        };
        let thread = self
            .hub
            .update(cx, |hub, cx| hub.new_thread(&target, &repo, &agent, cx));
        thread.update(cx, |thread, cx| thread.send_prompt(prompt, cx));
        self.state.selection = Some(Selection::Task(workspace, task));
        state::set_selected_view(&mut self.state, View::Agent);
        if let Some(agent) = self.selected_agent(window, cx) {
            agent.update(cx, |agent, cx| agent.show_thread(&thread, cx));
        }
        self.changed(window, cx);
    }

    pub(super) fn check_merged_at_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for workspace in &self.state.workspaces {
            let has_branches = workspace
                .tasks
                .iter()
                .any(|t| t.kind == TaskKind::Feature && !t.archived && t.branch.is_some());
            if !has_branches {
                continue;
            }
            let (id, repo_path) = (workspace.id, workspace.repo_path.clone());
            let lookup = cx.background_spawn(async move {
                let provider = provider::for_repo(&repo_path)?;
                anyhow::Ok((provider.recently_merged()?, provider.merge_requests()?))
            });
            cx.spawn_in(window, async move |this, cx| match lookup.await {
                Ok((merged, open)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.offer_merged_cleanup(id, &merged, &open, window, cx)
                    });
                }
                Err(err) => log::warn!("could not look up merged merge requests: {err:#}"),
            })
            .detach();
        }
    }

    pub(super) fn offer_merged_cleanup(
        &mut self,
        workspace: WorkspaceId,
        merged: &[MergeRequest],
        open: &[MergeRequest],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = state::workspace(&self.state, workspace) else {
            return;
        };
        let branches = provider::merged_task_branches(&state::task_branches(target), merged, open);
        let offered = &mut self.merged_offered;
        let tasks: Vec<TaskId> = branches
            .iter()
            .filter_map(|branch| state::task_for_branch(&self.state, workspace, branch))
            .filter(|task| offered.insert(*task))
            .collect();
        for task in tasks {
            self.open_archive(workspace, task, window, cx);
        }
    }

    pub fn open_new_task(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, _)) = self.workspace_repo(workspace) else {
            return;
        };
        let lookup = cx.background_spawn(async move { provider::for_repo(&repo_path).is_ok() });
        cx.spawn_in(window, async move |this, cx| {
            let has_provider = lookup.await;
            let _ = this.update_in(cx, |_, window, cx| {
                let view = cx.entity();
                if has_provider {
                    dialogs::open_issue_dialog(
                        window,
                        cx,
                        move |title, description, window, cx| {
                            view.update(cx, |this, cx| {
                                this.create_issue_task(workspace, title, description, window, cx)
                            });
                        },
                    );
                    return;
                }
                let prompt = TextPrompt {
                    title: "New task",
                    placeholder: "Task title",
                    action: "Create task",
                };
                dialogs::open_text_dialog(prompt, window, cx, move |title, window, cx| {
                    view.update(cx, |this, cx| {
                        this.create_task(workspace, title, window, cx)
                    });
                });
            });
        })
        .detach();
    }

    fn create_task(
        &mut self,
        workspace: WorkspaceId,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slug = worktree::slugify(&title);
        if slug.is_empty() {
            notify_error(
                format!("\u{201c}{title}\u{201d} gives an empty branch name"),
                window,
                cx,
            );
            return;
        }
        self.create_feature_task(workspace, title, format!("feat/{slug}"), None, window, cx);
    }

    fn create_feature_task(
        &mut self,
        workspace: WorkspaceId,
        title: String,
        branch: String,
        issue: Option<(u64, Claim)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((repo_path, repo)) = self.workspace_repo(workspace) else {
            return;
        };
        let path = worktree::feature_worktree_path(&paths::worktrees_root(), &repo, &branch);
        let task =
            state::new_feature_task(title, branch.clone(), path.clone(), issue.map(|(id, _)| id));
        self.add_task_in_background(
            workspace,
            task,
            move || {
                worktree::create_feature_worktree(&repo_path, &branch, &path)
                    .map(worktree::FeatureWorktree::runs_setup)
            },
            move |this, task, window, cx| {
                if let Some((id, claim)) = issue {
                    this.claim_issue(workspace, id, claim, window, cx);
                    if claim == Claim::AssignAndShow {
                        this.select(Selection::Task(workspace, task), window, cx);
                        this.set_view(View::Agent, window, cx);
                    }
                    this.start_stage(workspace, task, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn add_task_in_background(
        &mut self,
        workspace: WorkspaceId,
        task: Task,
        create_worktree: impl FnOnce() -> Result<bool> + Send + 'static,
        then: impl FnOnce(&mut Self, TaskId, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = task.worktree.clone();
        if !self.worktree_busy.insert(path.clone()) {
            self.refresh_board(workspace, window, cx);
            return;
        }
        let creation = cx.background_spawn(async move { create_worktree() });
        cx.spawn_in(window, async move |this, cx| {
            let result = creation.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.worktree_busy.remove(&path);
                match result {
                    Ok(run_setup) => {
                        let task_id = task.id;
                        this.add_task(workspace, task, run_setup, window, cx);
                        then(this, task_id, window, cx);
                    }
                    Err(err) => {
                        notify_error(format!("Could not create the task: {err:#}"), window, cx);
                        this.refresh_board(workspace, window, cx);
                    }
                }
            });
        })
        .detach();
    }
}
