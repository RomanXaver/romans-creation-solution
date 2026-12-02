mod panels;

use std::path::PathBuf;

use anyhow::Result;
use gpui_kit::component::button::Button;
use gpui_kit::component::diff::DiffSide;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollStrategy, SharedString,
    Styled as _, Subscription, Task, UniformListScrollHandle, Window, div, px,
};

use self::panels::{GLOBAL_HINT, PANELS, Panel, PanelView, render_panel};
use crate::actions::{
    GitBack, GitBranches, GitCommit, GitCommits, GitDiscard, GitDown, GitFetch, GitFiles, GitMerge,
    GitNewBranch, GitNextPanel, GitOpen, GitPop, GitPrevPanel, GitPull, GitPush, GitRename,
    GitRevert, GitStageAll, GitStageToggle, GitStash, GitStashes, GitSwitchSide, GitUp,
};
use crate::agents::hub::{AgentHub, AgentHubEvent, TaskAgentStatus, turn_ended};
use crate::git::parse::{Branch, Change, Commit, FileStatus, Stash};
use crate::git::patch::{FilePatch, Side, parse_patch, staging_patch};
use crate::git::{BranchDelete, Repo};
use crate::model::TaskId;
use crate::ui::dialogs::{TextPrompt, open_confirm_dialog, open_text_dialog};
use crate::ui::diff_pane::DiffPane;
use crate::ui::panes::{self, Pane};

const LOG_LIMIT: usize = 200;
const RENAME_NOTICE: &str = "Line staging is not supported for renamed files; press space in Files";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitEvent {
    ResolveConflicts,
}

#[derive(Default)]
struct Snapshot {
    files: Vec<FileStatus>,
    branches: Vec<Branch>,
    commits: Vec<Commit>,
    stashes: Vec<Stash>,
}

impl Snapshot {
    fn load(repo: &Repo) -> Result<Self> {
        Ok(Self {
            files: repo.status()?,
            branches: repo.branches()?,
            commits: repo.log(LOG_LIMIT)?,
            stashes: repo.stashes()?,
        })
    }

    fn len(&self, panel: Panel) -> usize {
        match panel {
            Panel::Files => self.files.len(),
            Panel::Branches => self.branches.len(),
            Panel::Commits => self.commits.len(),
            Panel::Stashes => self.stashes.len(),
        }
    }
}

enum DiffSource {
    File { file: FileStatus, staged: bool },
    Commit(String),
    Stash(usize),
}

impl DiffSource {
    fn load(&self, repo: &Repo) -> Result<String> {
        match self {
            DiffSource::File { file, staged } => repo.diff(file, *staged),
            DiffSource::Commit(rev) => repo.show(rev),
            DiffSource::Stash(index) => repo.stash_show(*index),
        }
    }
}

fn preferred_side(file: &FileStatus, staged: bool) -> bool {
    let has_staged = file.staged != Change::None;
    let has_unstaged = file.unstaged != Change::None;
    if staged {
        has_staged || !has_unstaged
    } else {
        has_staged && !has_unstaged
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileToggle {
    Stage,
    Unstage,
}

fn file_toggle(file: &FileStatus) -> FileToggle {
    if file.unstaged == Change::None {
        FileToggle::Unstage
    } else {
        FileToggle::Stage
    }
}

struct Confirm {
    title: String,
    body: String,
    action: &'static str,
    failure: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionState {
    Idle,
    Running,
    Refreshing,
}

fn patch_side(side: DiffSide) -> Side {
    match side {
        DiffSide::Original => Side::Old,
        DiffSide::Modified => Side::New,
    }
}

pub struct GitView {
    repo: Repo,
    task: TaskId,
    hub: Entity<AgentHub>,
    focus_handle: FocusHandle,
    diff: Entity<DiffPane>,
    data: Snapshot,
    panel: Panel,
    selected: [usize; 4],
    scrolls: [UniformListScrollHandle; 4],
    staged: bool,
    patch: Option<FilePatch>,
    diff_text: Option<String>,
    agent_status: Option<TaskAgentStatus>,
    action: ActionState,
    refresh_task: Task<()>,
    diff_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl GitView {
    pub fn new(
        worktree: PathBuf,
        task: TaskId,
        hub: Entity<AgentHub>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let diff = cx.new(DiffPane::new);
        let subscriptions = vec![
            cx.on_focus_in(&focus_handle, window, |this, window, cx| {
                this.refresh(window, cx)
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.refresh_if_shown(window, cx);
                }
            }),
            cx.subscribe_in(&hub, window, |this, _, event, window, cx| match event {
                AgentHubEvent::Changed => this.agent_changed(window, cx),
                AgentHubEvent::TurnEnded { .. } => {}
            }),
        ];
        let agent_status = hub.read(cx).task_status(task, cx);
        let mut view = Self {
            repo: Repo::new(worktree),
            task,
            hub,
            focus_handle,
            diff,
            data: Snapshot::default(),
            panel: Panel::Files,
            selected: [0; 4],
            scrolls: Default::default(),
            staged: false,
            patch: None,
            diff_text: None,
            agent_status,
            action: ActionState::Idle,
            refresh_task: Task::ready(()),
            diff_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.refresh(window, cx);
        view
    }

    fn agent_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.hub.read(cx).task_status(self.task, cx);
        let ended = turn_ended(self.agent_status, status);
        self.agent_status = status;
        if ended {
            self.refresh_if_shown(window, cx);
        }
    }

    fn is_shown(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    fn is_idle(&self) -> bool {
        self.action == ActionState::Idle
    }

    fn report(&self, level: log::Level, message: String, window: &mut Window, cx: &mut App) {
        log::log!(level, "{message}");
        if self.is_shown(window, cx) {
            window.push_notification(Notification::error(message), cx);
        }
    }

    fn refresh_if_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_shown(window, cx) {
            self.refresh(window, cx);
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.repo.clone();
        let load = cx.background_spawn(async move { Snapshot::load(&repo) });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.action == ActionState::Refreshing {
                    this.action = ActionState::Idle;
                }
                match result {
                    Ok(data) => this.install(data, window, cx),
                    Err(err) => this.report(
                        log::Level::Error,
                        format!("Could not read git status: {err:#}"),
                        window,
                        cx,
                    ),
                }
            });
        });
    }

    fn install(&mut self, data: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        let file = self.selected_file().map(|file| file.path.clone());
        let branch = self.selected_branch().map(|branch| branch.name.clone());
        let commit = self.selected_commit().map(|commit| commit.hash.clone());
        let found = [
            data.files
                .iter()
                .position(|f| Some(&f.path) == file.as_ref()),
            data.branches
                .iter()
                .position(|b| Some(&b.name) == branch.as_ref()),
            data.commits
                .iter()
                .position(|c| Some(&c.hash) == commit.as_ref()),
            None,
        ];
        self.data = data;
        for panel in PANELS {
            let ix = panel.index();
            let len = self.data.len(panel);
            self.selected[ix] = found[ix]
                .unwrap_or(self.selected[ix])
                .min(len.saturating_sub(1));
        }
        if let Some(file) = self.selected_file() {
            self.staged = preferred_side(file, self.staged);
        }
        self.load_diff(window, cx);
        cx.notify();
    }

    fn selected_file(&self) -> Option<&FileStatus> {
        self.data.files.get(self.selected[Panel::Files.index()])
    }

    fn selected_branch(&self) -> Option<&Branch> {
        self.data
            .branches
            .get(self.selected[Panel::Branches.index()])
    }

    fn selected_commit(&self) -> Option<&Commit> {
        self.data.commits.get(self.selected[Panel::Commits.index()])
    }

    fn selected_stash(&self) -> Option<&Stash> {
        self.data.stashes.get(self.selected[Panel::Stashes.index()])
    }

    fn diff_source(&self) -> Option<DiffSource> {
        match self.panel {
            Panel::Files => self.selected_file().map(|file| DiffSource::File {
                file: file.clone(),
                staged: self.staged,
            }),
            Panel::Branches => self
                .selected_branch()
                .map(|branch| DiffSource::Commit(format!("refs/heads/{}", branch.name))),
            Panel::Commits => self
                .selected_commit()
                .map(|commit| DiffSource::Commit(commit.hash.clone())),
            Panel::Stashes => self
                .selected_stash()
                .map(|stash| DiffSource::Stash(stash.index)),
        }
    }

    fn load_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.diff_source() else {
            self.show_patch(None, cx);
            self.diff_task = Task::ready(());
            return;
        };
        let stageable = matches!(source, DiffSource::File { .. });
        let repo = self.repo.clone();
        let load = cx.background_spawn(async move { source.load(&repo) });
        self.diff_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(text) => {
                    this.patch = stageable.then(|| parse_patch(&text).ok()).flatten();
                    this.show_patch(Some(text), cx);
                }
                Err(err) => {
                    this.show_patch(None, cx);
                    this.report(
                        log::Level::Error,
                        format!("Could not load the diff: {err:#}"),
                        window,
                        cx,
                    );
                }
            });
        });
    }

    fn show_patch(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        if self.diff_text == text {
            return;
        }
        if text.is_none() {
            self.patch = None;
        }
        self.diff.update(cx, |diff, cx| match &text {
            Some(text) => diff.set_patch(text, cx),
            None => diff.clear(cx),
        });
        self.diff_text = text;
    }

    fn run_git(
        &mut self,
        failure: &'static str,
        op: impl FnOnce(&Repo) -> Result<()> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_git_then(failure, op, |_, (), _, _| {}, window, cx);
    }

    fn run_git_then<T: Send + 'static>(
        &mut self,
        failure: &'static str,
        op: impl FnOnce(&Repo) -> Result<T> + Send + 'static,
        on_success: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.action = ActionState::Running;
        let repo = self.repo.clone();
        let job = cx.background_spawn(async move { op(&repo) });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(value) => on_success(this, value, window, cx),
                    Err(err) => {
                        this.report(log::Level::Warn, format!("{failure}: {err:#}"), window, cx)
                    }
                }
                this.action = ActionState::Refreshing;
                this.refresh(window, cx);
            });
        })
        .detach();
    }

    fn run_remote(
        &mut self,
        failure: &'static str,
        done: &'static str,
        op: impl FnOnce(&Repo) -> Result<()> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_git_then(
            failure,
            op,
            move |_, (), window, cx| window.push_notification(Notification::info(done), cx),
            window,
            cx,
        );
    }

    fn diff_focused(&self, window: &Window, cx: &App) -> bool {
        self.diff
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx)
    }

    fn select(&mut self, panel: Panel, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.data.len(panel);
        let ix = ix.min(len.saturating_sub(1));
        let changed = self.panel != panel || self.selected[panel.index()] != ix;
        self.panel = panel;
        self.selected[panel.index()] = ix;
        self.scrolls[panel.index()].scroll_to_item(ix, ScrollStrategy::Nearest);
        if !changed {
            return;
        }
        if let Some(file) = self.selected_file().filter(|_| panel == Panel::Files) {
            self.staged = preferred_side(file, self.staged);
        }
        self.load_diff(window, cx);
        cx.notify();
    }

    fn click_row(&mut self, panel: Panel, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.select(panel, ix, window, cx);
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_focused(window, cx) {
            return;
        }
        let ix = self.selected[self.panel.index()].saturating_add_signed(delta);
        self.select(self.panel, ix, window, cx);
    }

    fn show_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        let ix = self.selected[panel.index()];
        self.select(panel, ix, window, cx);
    }

    fn step_panel(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_focused(window, cx) {
            return;
        }
        let ix = (self.panel.index() as isize + delta).rem_euclid(PANELS.len() as isize);
        self.show_panel(PANELS[ix as usize], window, cx);
    }

    fn open_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_text.as_ref().is_some_and(|text| !text.is_empty()) {
            self.diff.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.diff_focused(window, cx) {
            cx.propagate();
            return;
        }
        if self.diff.read(cx).selected_lines(cx).is_some() {
            self.diff.update(cx, |diff, cx| diff.clear_selection(cx));
            return;
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn switch_side(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Files {
            return;
        }
        self.staged = !self.staged;
        self.load_diff(window, cx);
        cx.notify();
    }

    fn stage_toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.panel {
            Panel::Files if self.diff_focused(window, cx) => self.stage_from_diff(window, cx),
            Panel::Files => self.toggle_file(window, cx),
            Panel::Branches => self.checkout(window, cx),
            Panel::Commits => {}
            Panel::Stashes => {
                let Some(index) = self.selected_stash().map(|stash| stash.index) else {
                    return;
                };
                self.run_git(
                    "Could not apply the stash",
                    move |repo| repo.stash_apply(index),
                    window,
                    cx,
                );
            }
        }
    }

    fn toggle_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.selected_file().cloned() else {
            return;
        };
        if file_toggle(&file) == FileToggle::Stage {
            self.run_git(
                "Could not stage the file",
                move |repo| repo.stage(&[file.path]),
                window,
                cx,
            );
            return;
        }
        let mut paths = vec![file.path];
        paths.extend(file.orig_path);
        self.run_git(
            "Could not unstage the file",
            move |repo| repo.unstage(&paths),
            window,
            cx,
        );
    }

    fn selection_patch(&self, cx: &App) -> Option<String> {
        let patch = self.patch.as_ref()?;
        let diff = self.diff.read(cx);
        let selection = diff.selected_lines(cx).map(|range| {
            (
                (patch_side(range.side()), range.start()),
                (patch_side(range.end_side()), range.end()),
            )
        });
        let clicked = diff
            .last_clicked()
            .map(|position| (patch_side(position.side()), position.line()));
        staging_patch(patch, selection, clicked, self.staged)
    }

    fn stage_from_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.selected_file().cloned() else {
            return;
        };
        if self.staged && file.orig_path.is_some() {
            window.push_notification(Notification::info(RENAME_NOTICE), cx);
            return;
        }
        let Some(patch) = self.selection_patch(cx) else {
            return;
        };
        let reverse = self.staged;
        let untracked = file.unstaged == Change::Untracked && !reverse;
        self.diff.update(cx, |diff, cx| diff.clear_selection(cx));
        let failure = if reverse {
            "Could not unstage the lines"
        } else {
            "Could not stage the lines"
        };
        self.run_git(
            failure,
            move |repo| {
                if untracked {
                    repo.intent_to_add(&file.path)?;
                }
                repo.apply_cached(&patch, reverse)
            },
            window,
            cx,
        );
    }

    fn stage_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Files {
            return;
        }
        self.run_git(
            "Could not stage all files",
            |repo| repo.stage_all(),
            window,
            cx,
        );
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        match self.panel {
            Panel::Files => {
                let Some(file) = self.selected_file().cloned() else {
                    return;
                };
                open_confirm_dialog(
                    format!("Discard all changes to {}?", file.path).into(),
                    "Staged and unstaged changes are lost. A new file is deleted.",
                    "Discard",
                    window,
                    cx,
                    move |window, cx| {
                        let file = file.clone();
                        let _ = view.update(cx, |this, cx| {
                            this.run_git(
                                "Could not discard the changes",
                                move |repo| repo.discard(&file),
                                window,
                                cx,
                            )
                        });
                    },
                );
            }
            Panel::Stashes => {
                let Some(stash) = self.selected_stash().cloned() else {
                    return;
                };
                open_confirm_dialog(
                    format!("Drop stash@{{{}}}?", stash.index).into(),
                    "The stashed changes are lost.",
                    "Drop",
                    window,
                    cx,
                    move |window, cx| {
                        let index = stash.index;
                        let _ = view.update(cx, |this, cx| {
                            this.run_git(
                                "Could not drop the stash",
                                move |repo| repo.stash_drop(index),
                                window,
                                cx,
                            )
                        });
                    },
                );
            }
            Panel::Branches => self.delete_branch(window, cx),
            Panel::Commits => {}
        }
    }

    fn delete_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(branch) = self.selected_branch() else {
            return;
        };
        if branch.current {
            window.push_notification(Notification::info("Cannot delete the current branch"), cx);
            return;
        }
        let name = branch.name.clone();
        let view = cx.entity().downgrade();
        open_confirm_dialog(
            format!("Delete branch {name}?").into(),
            "The local branch is deleted. The remote branch is not touched.",
            "Delete",
            window,
            cx,
            move |window, cx| {
                let name = name.clone();
                let _ = view.update(cx, |this, cx| {
                    let target = name.clone();
                    this.run_git_then(
                        "Could not delete the branch",
                        move |repo| repo.delete_branch(&target),
                        move |this, outcome, window, cx| {
                            if outcome == BranchDelete::NotMerged {
                                this.confirm_force_delete(name, window, cx);
                            }
                        },
                        window,
                        cx,
                    )
                });
            },
        );
    }

    fn confirm_force_delete(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let confirm = Confirm {
            title: format!("{name} is not fully merged. Delete anyway?"),
            body: "Commits that are only on this branch are lost.".to_string(),
            action: "Delete anyway",
            failure: "Could not delete the branch",
        };
        self.confirm_git(
            confirm,
            move |repo| repo.force_delete_branch(&name),
            window,
            cx,
        );
    }

    fn rename_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Branches {
            return;
        }
        let Some(old) = self.selected_branch().map(|branch| branch.name.clone()) else {
            return;
        };
        let view = cx.entity().downgrade();
        let prompt = TextPrompt {
            title: "Rename branch",
            placeholder: "New branch name",
            action: "Rename branch",
        };
        open_text_dialog(prompt, window, cx, move |new, window, cx| {
            let old = old.clone();
            let _ = view.update(cx, |this, cx| {
                this.run_git(
                    "Could not rename the branch",
                    move |repo| repo.rename_branch(&old, &new),
                    window,
                    cx,
                )
            });
        });
    }

    fn merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Branches {
            return;
        }
        let Some(branch) = self.selected_branch() else {
            return;
        };
        if branch.current {
            window.push_notification(Notification::info("Cannot merge a branch into itself"), cx);
            return;
        }
        let name = branch.name.clone();
        let current = self
            .data
            .branches
            .iter()
            .find(|branch| branch.current)
            .map_or("HEAD", |branch| branch.name.as_str());
        let confirm = Confirm {
            title: format!("Merge {name} into {current}?"),
            body: "Conflicts are left in the working tree for you to resolve.".to_string(),
            action: "Merge",
            failure: "Could not merge the branch",
        };
        self.confirm_git(confirm, move |repo| repo.merge(&name), window, cx);
    }

    fn revert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Commits {
            return;
        }
        let Some(commit) = self.selected_commit().cloned() else {
            return;
        };
        let confirm = Confirm {
            title: format!("Revert {}?", commit.short),
            body: format!(
                "A new commit undoes \u{201c}{}\u{201d}. A merge commit is reverted against its first parent.",
                commit.subject
            ),
            action: "Revert",
            failure: "Could not revert the commit",
        };
        self.confirm_git(confirm, move |repo| repo.revert(&commit.hash), window, cx);
    }

    fn confirm_git(
        &mut self,
        confirm: Confirm,
        op: impl Fn(&Repo) -> Result<()> + Clone + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        let failure = confirm.failure;
        open_confirm_dialog(
            confirm.title.into(),
            confirm.body,
            confirm.action,
            window,
            cx,
            move |window, cx| {
                let op = op.clone();
                let _ = view.update(cx, |this, cx| this.run_git(failure, op, window, cx));
            },
        );
    }

    fn pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_remote("Could not pull", "Pulled", |repo| repo.pull(), window, cx);
    }

    fn push(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_remote("Could not push", "Pushed", |repo| repo.push(), window, cx);
    }

    fn fetch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_remote(
            "Could not fetch",
            "Fetched",
            |repo| repo.fetch(),
            window,
            cx,
        );
    }

    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Files {
            return;
        }
        let view = cx.entity().downgrade();
        let prompt = TextPrompt {
            title: "Commit",
            placeholder: "Commit message",
            action: "Commit",
        };
        open_text_dialog(prompt, window, cx, move |message, window, cx| {
            let _ = view.update(cx, |this, cx| {
                this.run_git(
                    "Could not commit",
                    move |repo| repo.commit(&message),
                    window,
                    cx,
                )
            });
        });
    }

    fn checkout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(branch) = self.selected_branch().filter(|branch| !branch.current) else {
            return;
        };
        let name = branch.name.clone();
        self.run_git(
            "Could not check out the branch",
            move |repo| repo.checkout(&name),
            window,
            cx,
        );
    }

    fn new_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Branches {
            return;
        }
        let view = cx.entity().downgrade();
        let prompt = TextPrompt {
            title: "New branch",
            placeholder: "Branch name",
            action: "Create branch",
        };
        open_text_dialog(prompt, window, cx, move |name, window, cx| {
            let _ = view.update(cx, |this, cx| {
                this.run_git(
                    "Could not create the branch",
                    move |repo| repo.create_branch(&name),
                    window,
                    cx,
                )
            });
        });
    }

    fn stash(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Stashes {
            return;
        }
        self.run_git("Could not stash", |repo| repo.stash_push(), window, cx);
    }

    fn pop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Stashes {
            return;
        }
        let Some(index) = self.selected_stash().map(|stash| stash.index) else {
            return;
        };
        self.run_git(
            "Could not pop the stash",
            move |repo| repo.stash_pop(index),
            window,
            cx,
        );
    }

    fn panel_view(&self, panel: Panel, cx: &App) -> PanelView {
        let rows = match panel {
            Panel::Files => self
                .data
                .files
                .iter()
                .map(|file| panels::file_row(file, cx))
                .collect(),
            Panel::Branches => self
                .data
                .branches
                .iter()
                .map(|branch| panels::branch_row(branch, cx))
                .collect(),
            Panel::Commits => self.data.commits.iter().map(panels::commit_row).collect(),
            Panel::Stashes => self.data.stashes.iter().map(panels::stash_row).collect(),
        };
        PanelView {
            panel,
            rows,
            selected: self.selected[panel.index()],
            active: self.panel == panel,
            scroll: self.scrolls[panel.index()].clone(),
        }
    }

    fn diff_title(&self) -> SharedString {
        match self.panel {
            Panel::Files => match self.selected_file() {
                Some(file) if self.staged => format!("{}  \u{2014}  staged changes", file.path),
                Some(file) => format!("{}  \u{2014}  unstaged changes", file.path),
                None => "No changes".to_string(),
            },
            Panel::Branches => self
                .selected_branch()
                .map(|branch| format!("{}  \u{2014}  latest commit", branch.name))
                .unwrap_or_default(),
            Panel::Commits => self
                .selected_commit()
                .map(|commit| format!("{}  {}", commit.short, commit.subject))
                .unwrap_or_default(),
            Panel::Stashes => self
                .selected_stash()
                .map(|stash| format!("stash@{{{}}}  {}", stash.index, stash.message))
                .unwrap_or_default(),
        }
        .into()
    }
}

impl EventEmitter<GitEvent> for GitView {}

impl Focusable for GitView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let panels = PANELS.map(|panel| {
            let view = view.clone();
            render_panel(
                self.panel_view(panel, cx),
                move |panel, ix, window, cx| {
                    let _ = view.update(cx, |this, cx| this.click_row(panel, ix, window, cx));
                },
                cx,
            )
        });
        let hint = v_flex()
            .flex_none()
            .px_3()
            .py_2()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(self.panel.hint())
            .child(GLOBAL_HINT);
        let diff_header = h_flex()
            .flex_none()
            .h_8()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_sm()
            .child(div().flex_1().min_w_0().truncate().child(self.diff_title()))
            .when(
                self.data.files.iter().any(FileStatus::is_conflicted),
                |this| {
                    this.child(
                        Button::new("resolve-conflicts")
                            .label("Resolve conflicts")
                            .small()
                            .outline()
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(GitEvent::ResolveConflicts)),
                            ),
                    )
                },
            );
        let root = h_flex()
            .key_context("GitView")
            .track_focus(&self.focus_handle)
            .size_full();
        let range = Pane::GitPanel.size_range();
        wire_actions(root, cx).child(
            h_resizable("git-layout")
                .on_resize(|state, _, cx| {
                    if let Some(size) = panes::group_size(state.read(cx).sizes(), 0) {
                        panes::set_size(Pane::GitPanel, px(size), cx);
                    }
                })
                .child(
                    resizable_panel()
                        .size(panes::size(Pane::GitPanel, cx))
                        .size_range(px(range.start)..px(range.end))
                        .fixed()
                        .child(v_flex().size_full().children(panels).child(hint)),
                )
                .child(
                    resizable_panel().child(
                        v_flex()
                            .size_full()
                            .child(diff_header)
                            .child(div().flex_1().min_h_0().child(self.diff.clone())),
                    ),
                ),
        )
    }
}

fn when_idle<A: Action>(
    cx: &Context<GitView>,
    handler: fn(&mut GitView, &mut Window, &mut Context<GitView>),
) -> impl Fn(&A, &mut Window, &mut App) + 'static {
    cx.listener(move |this, _: &A, window, cx| {
        if this.is_idle() {
            handler(this, window, cx);
        }
    })
}

fn wire_actions(root: Div, cx: &Context<GitView>) -> Div {
    root.on_action(when_idle::<GitStageToggle>(cx, GitView::stage_toggle))
        .on_action(when_idle::<GitStageAll>(cx, GitView::stage_all))
        .on_action(when_idle::<GitDiscard>(cx, GitView::discard))
        .on_action(when_idle::<GitCommit>(cx, GitView::commit))
        .on_action(when_idle::<GitNewBranch>(cx, GitView::new_branch))
        .on_action(when_idle::<GitStash>(cx, GitView::stash))
        .on_action(when_idle::<GitPop>(cx, GitView::pop))
        .on_action(when_idle::<GitPull>(cx, GitView::pull))
        .on_action(when_idle::<GitPush>(cx, GitView::push))
        .on_action(when_idle::<GitFetch>(cx, GitView::fetch))
        .on_action(when_idle::<GitRename>(cx, GitView::rename_branch))
        .on_action(when_idle::<GitMerge>(cx, GitView::merge))
        .on_action(when_idle::<GitRevert>(cx, GitView::revert))
        .on_action(cx.listener(|this, _: &GitOpen, window, cx| this.open_diff(window, cx)))
        .on_action(cx.listener(|this, _: &GitBack, window, cx| this.back(window, cx)))
        .on_action(cx.listener(|this, _: &GitSwitchSide, window, cx| this.switch_side(window, cx)))
        .on_action(cx.listener(|this, _: &GitUp, window, cx| this.move_selection(-1, window, cx)))
        .on_action(cx.listener(|this, _: &GitDown, window, cx| this.move_selection(1, window, cx)))
        .on_action(
            cx.listener(|this, _: &GitPrevPanel, window, cx| this.step_panel(-1, window, cx)),
        )
        .on_action(cx.listener(|this, _: &GitNextPanel, window, cx| this.step_panel(1, window, cx)))
        .on_action(
            cx.listener(|this, _: &GitFiles, window, cx| this.show_panel(Panel::Files, window, cx)),
        )
        .on_action(cx.listener(|this, _: &GitBranches, window, cx| {
            this.show_panel(Panel::Branches, window, cx)
        }))
        .on_action(cx.listener(|this, _: &GitCommits, window, cx| {
            this.show_panel(Panel::Commits, window, cx)
        }))
        .on_action(cx.listener(|this, _: &GitStashes, window, cx| {
            this.show_panel(Panel::Stashes, window, cx)
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(staged: Change, unstaged: Change) -> FileStatus {
        FileStatus {
            path: "f".to_string(),
            orig_path: None,
            staged,
            unstaged,
        }
    }

    #[test]
    fn keeps_the_shown_side_while_it_has_changes() {
        let both = file(Change::Modified, Change::Modified);

        assert!(preferred_side(&both, true));
        assert!(!preferred_side(&both, false));
    }

    #[test]
    fn switches_to_the_side_that_has_changes() {
        assert!(preferred_side(&file(Change::Added, Change::None), false));
        assert!(!preferred_side(
            &file(Change::None, Change::Untracked),
            true
        ));
    }

    #[test]
    fn space_stages_unless_only_staged_changes_are_left() {
        let cases = [
            (
                "partly staged",
                Change::Modified,
                Change::Modified,
                FileToggle::Stage,
            ),
            (
                "only staged",
                Change::Modified,
                Change::None,
                FileToggle::Unstage,
            ),
            (
                "only unstaged",
                Change::None,
                Change::Modified,
                FileToggle::Stage,
            ),
            (
                "untracked",
                Change::None,
                Change::Untracked,
                FileToggle::Stage,
            ),
            (
                "conflicted",
                Change::Conflicted,
                Change::Conflicted,
                FileToggle::Stage,
            ),
        ];

        for (name, staged, unstaged, expected) in cases {
            assert_eq!(file_toggle(&file(staged, unstaged)), expected, "{name}");
        }
    }
}
