mod board_flow;

use board_flow::Claim;
mod review_flow;
mod stage_flow;
mod update_flow;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, TitleBar, WindowExt as _, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, Image, ImageFormat,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, Styled as _, Subscription, Window, WindowBounds, WindowOptions, div, img, point,
    px, size,
};

use crate::actions::{
    AddWorkspace, NewTask, OpenSettings, ShowAgent, ShowBoard, ShowEditor, ShowGit,
    ShowMergeRequests, ShowNeedsYou, ShowTerminal, ShowWorkflow,
};
use crate::agents::connection::AgentThread;
use crate::agents::hub::{AgentHub, AgentHubEvent};
use crate::cleanup;
use crate::env::task_env;
use crate::model::{
    AppState, Selection, Task, TaskId, View, WindowGeometry, WorkspaceId, unix_now,
};
use crate::stages::checks::{CheckRuns, ChecksStatus};
use crate::stages::flow::{self, PendingAuto, TaskFiles};
use crate::stages::workflow::{Workflow, default_workflow, load_workflow};
use crate::stages::{active_stage, diagram};
use crate::terminal::TerminalPanel;
use crate::ui::agent_view::AgentView;
use crate::ui::board_view::{BoardEvent, BoardView};
use crate::ui::dialogs::{self, ArchiveChoice};
use crate::ui::editor_view::{EditorView, KeptEdits};
use crate::ui::git_view::{GitEvent, GitView};
use crate::ui::inbox_view::{InboxEvent, InboxView};
use crate::ui::mr_view::{MergeRequestsView, MrEvent};
use crate::ui::panes::{self, Pane, PaneSizes};
use crate::ui::settings_view::{SettingsEvent, SettingsView};
use crate::ui::stage_panel::{StageEvent, StagePanel};
use crate::ui::status_bar::UpdateStatus;
use crate::ui::workflow_view::WorkflowView;
use crate::ui::{notify_error, sidebar, state, status_bar, task_view};
use crate::worktree;
use crate::{paths, store, theme};

const LOGO_SIZE: f32 = 16.;
static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Svg,
        include_bytes!("../../assets/rcs-logo.svg").to_vec(),
    ))
});
const DEFAULT_WINDOW_SIZE: (f32, f32) = (1280., 820.);
const QUIT_GRACE: Duration = Duration::from_millis(150);
const STATUS_REFRESH: Duration = Duration::from_secs(30);

pub struct AppView {
    state: AppState,
    hub: Entity<AgentHub>,
    agents: HashMap<TaskId, Entity<AgentView>>,
    stage_panels: HashMap<TaskId, Entity<StagePanel>>,
    workflows: HashMap<TaskId, Entity<WorkflowView>>,
    gits: HashMap<TaskId, Entity<GitView>>,
    editors: HashMap<TaskId, Entity<EditorView>>,
    terminals: HashMap<TaskId, Entity<TerminalPanel>>,
    home_terminal: Option<Entity<TerminalPanel>>,
    boards: HashMap<WorkspaceId, Entity<BoardView>>,
    merge_requests: HashMap<WorkspaceId, Entity<MergeRequestsView>>,
    settings: Option<Entity<SettingsView>>,
    inbox: Option<Entity<InboxView>>,
    workflow: Workflow,
    stage_files: HashMap<TaskId, TaskFiles>,
    stage_start_files: HashMap<TaskId, TaskFiles>,
    checks_status: HashMap<TaskId, ChecksStatus>,
    check_runs: CheckRuns,
    pending_auto: PendingAuto,
    auto_checks: PendingAuto,
    starting: HashSet<TaskId>,
    merged_offered: HashSet<TaskId>,
    review_busy: HashSet<(WorkspaceId, u64)>,
    worktree_busy: HashSet<PathBuf>,
    update_status: UpdateStatus,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _status_refresh: gpui_kit::Task<()>,
}

pub fn open_main_window(initial_folder: Option<PathBuf>, cx: &mut App) {
    let state = load_state();
    let options = WindowOptions {
        window_bounds: Some(initial_bounds(state.window.as_ref(), cx)),
        ..TitleBar::window_options()
    };
    let result = gpui_kit::open_window(options, cx, |window, cx| {
        theme::apply(state.theme.as_deref(), Some(window), cx);
        cx.new(|cx| AppView::new(state, initial_folder, window, cx))
    });
    if let Err(err) = result {
        log::error!("failed to open main window: {err:#}");
    }
}

fn load_state() -> AppState {
    let mut state = store::load(&paths::state_file()).unwrap_or_else(|err| {
        log::error!("failed to load state: {err:#}");
        AppState::default()
    });
    state::fix_selection(&mut state);
    state
}

fn initial_bounds(geometry: Option<&WindowGeometry>, cx: &App) -> WindowBounds {
    match geometry {
        Some(g) => WindowBounds::Windowed(Bounds::new(
            point(px(g.x), px(g.y)),
            size(px(g.width), px(g.height)),
        )),
        None => {
            let (width, height) = DEFAULT_WINDOW_SIZE;
            WindowBounds::centered(None, size(px(width), px(height)), cx)
        }
    }
}

fn window_geometry(window: &Window) -> WindowGeometry {
    let bounds = window.window_bounds().get_bounds();
    WindowGeometry {
        x: bounds.origin.x.as_f32(),
        y: bounds.origin.y.as_f32(),
        width: bounds.size.width.as_f32(),
        height: bounds.size.height.as_f32(),
    }
}

impl AppView {
    fn new(
        state: AppState,
        initial_folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.set_global(PaneSizes(state.pane_sizes.clone()));
        let hub = cx.new(AgentHub::new);
        hub.update(cx, |hub, cx| {
            for workspace in &state.workspaces {
                for task in &workspace.tasks {
                    hub.attach_task(task, &workspace.name, cx);
                }
            }
        });
        let subscriptions = vec![
            cx.subscribe_in(&hub, window, |this, _, event, window, cx| match event {
                AgentHubEvent::Changed => {
                    this.push_stage_snapshots(cx);
                    this.refresh_inbox(cx);
                    cx.notify();
                }
                AgentHubEvent::TurnEnded { task, thread } => {
                    this.on_stage_turn_ended(*task, *thread, window, cx)
                }
            }),
            cx.observe_window_bounds(window, |this, window, _| {
                this.state.window = Some(window_geometry(window));
                this.save();
            }),
            cx.observe_global::<PaneSizes>(|this, cx| {
                let sizes = &cx.global::<PaneSizes>().0;
                if this.state.pane_sizes == *sizes {
                    return;
                }
                this.state.pane_sizes = sizes.clone();
                this.save();
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                theme::apply(this.state.theme.as_deref(), Some(window), cx);
            }),
            cx.on_app_quit(|this, cx| {
                this.hub.update(cx, |hub, cx| hub.stop_all(cx));
                for editor in this.editors.values() {
                    editor.update(cx, |editor, cx| editor.shutdown(cx));
                }
                this.editors.clear();
                this.gits.clear();
                this.terminals.clear();
                this.home_terminal = None;
                cx.background_executor().timer(QUIT_GRACE)
            }),
        ];
        let status_refresh = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STATUS_REFRESH).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });
        let (workflow, workflow_error) = match load_workflow(&paths::workflow_file()) {
            Ok(workflow) => (workflow, None),
            Err(err) => (
                default_workflow(),
                Some(format!(
                    "Could not load workflow.toml, using the default stages: {err:#}"
                )),
            ),
        };
        cx.defer_in(window, move |this, window, cx| {
            if let Some(error) = this.hub.read(cx).config_error() {
                notify_error(error.to_string(), window, cx);
            }
            if let Some(error) = workflow_error {
                notify_error(error, window, cx);
            }
            this.refresh_all_stage_files(window, cx);
            if let Some(folder) = initial_folder {
                this.add_workspace(&folder, window, cx);
            }
            this.check_merged_at_start(window, cx);
            this.check_for_update(cx);
            this.focus_content(window, cx);
        });
        Self {
            state,
            hub,
            agents: HashMap::new(),
            stage_panels: HashMap::new(),
            workflows: HashMap::new(),
            gits: HashMap::new(),
            editors: HashMap::new(),
            terminals: HashMap::new(),
            home_terminal: None,
            boards: HashMap::new(),
            merge_requests: HashMap::new(),
            settings: None,
            inbox: None,
            workflow,
            stage_files: HashMap::new(),
            stage_start_files: HashMap::new(),
            checks_status: HashMap::new(),
            check_runs: CheckRuns::default(),
            pending_auto: PendingAuto::default(),
            auto_checks: PendingAuto::default(),
            starting: HashSet::new(),
            merged_offered: HashSet::new(),
            review_busy: HashSet::new(),
            worktree_busy: HashSet::new(),
            update_status: UpdateStatus::Idle,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            _status_refresh: status_refresh,
        }
    }

    fn save(&self) {
        if let Err(err) = store::save(&paths::state_file(), &self.state) {
            log::error!("failed to save state: {err:#}");
        }
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save();
        self.push_stage_snapshots(cx);
        self.refresh_inbox(cx);
        self.focus_content(window, cx);
        cx.notify();
    }

    fn focus_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self
            .selected_focus_handle(window, cx)
            .unwrap_or_else(|| self.focus_handle.clone());
        handle.focus(window, cx);
    }

    fn selected_focus_handle(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<FocusHandle> {
        match self.state.selection.clone()? {
            Selection::Terminal => return Some(self.home_terminal(window, cx).focus_handle(cx)),
            Selection::Settings => return Some(self.settings(window, cx).focus_handle(cx)),
            Selection::Board(workspace) => {
                return Some(self.board(workspace, window, cx)?.focus_handle(cx));
            }
            Selection::MergeRequests(workspace) => {
                return Some(self.merge_requests(workspace, window, cx)?.focus_handle(cx));
            }
            Selection::NeedsYou => return Some(self.inbox(window, cx).focus_handle(cx)),
            Selection::Task(..) => {}
        }
        let (_, task) = state::selected_task(&self.state)?;
        Some(match task.view {
            View::Agent => self.selected_agent(window, cx)?.focus_handle(cx),
            View::Workflow => self.selected_workflow(window, cx)?.focus_handle(cx),
            View::Git => self.selected_git(window, cx)?.focus_handle(cx),
            View::Editor => self.selected_editor(window, cx)?.focus_handle(cx),
            View::Terminal => self.selected_terminal(window, cx)?.focus_handle(cx),
        })
    }

    fn selected_agent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<AgentView>> {
        let (workspace, task) = state::selected_task(&self.state)?;
        if task.view != View::Agent {
            return None;
        }
        if let Some(agent) = self.agents.get(&task.id) {
            return Some(agent.clone());
        }
        let (workspace, task, repo) = (workspace.id, task.clone(), workspace.name.clone());
        let stage_panel = self.stage_panel(workspace, &task, window, cx);
        let hub = self.hub.clone();
        let task_id = task.id;
        let agent = cx.new(|cx| AgentView::new(hub, task, repo, stage_panel, window, cx));
        self.agents.insert(task_id, agent.clone());
        self.push_review(task_id, cx);
        Some(agent)
    }

    fn selected_workflow(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<WorkflowView>> {
        let (workspace, task) = state::selected_task(&self.state)?;
        if task.view != View::Workflow || !diagram::has_workflow(task) {
            return None;
        }
        if let Some(workflow) = self.workflows.get(&task.id) {
            return Some(workflow.clone());
        }
        let (workspace, task) = (workspace.id, task.clone());
        let stage_panel = self.stage_panel(workspace, &task, window, cx);
        let workflow = cx.new(|cx| WorkflowView::new(stage_panel, cx));
        self.workflows.insert(task.id, workflow.clone());
        Some(workflow)
    }

    fn stage_panel(
        &mut self,
        workspace: WorkspaceId,
        task: &Task,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<StagePanel> {
        if let Some(panel) = self.stage_panels.get(&task.id) {
            return panel.clone();
        }
        let task_id = task.id;
        let workflow = self.workflow.clone();
        let panel = cx.new(|cx| StagePanel::new(task, window, cx).with_workflow(workflow));
        cx.subscribe_in(&panel, window, move |this, _, event, window, cx| {
            this.on_stage_event(workspace, task_id, event.clone(), window, cx)
        })
        .detach();
        self.stage_panels.insert(task_id, panel.clone());
        self.push_stage_snapshots(cx);
        self.refresh_stage_files(task_id, window, cx);
        panel
    }

    fn on_stage_event(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        event: StageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            StageEvent::Approve => self.approve_stage(workspace, task, window, cx),
            StageEvent::RerunReview => self.rerun_review(workspace, task, window, cx),
            StageEvent::Move(step) => self.move_stage(workspace, task, step, window, cx),
            StageEvent::StartStage => self.start_stage(workspace, task, window, cx),
            StageEvent::RunChecks => {
                self.auto_checks.clear(task);
                self.update_task(
                    workspace,
                    task,
                    |task| flow::checks_started_by_hand(&mut task.stage_state),
                    cx,
                );
                self.run_checks(workspace, task, window, cx)
            }
            StageEvent::StartDocker => self.start_docker(task, window, cx),
            StageEvent::GoBackTo(stage) => self.go_back_to(workspace, task, stage, window, cx),
            StageEvent::Fix(finding) => self.fix_finding(workspace, task, finding, window, cx),
            StageEvent::Skip(finding) => self.skip_finding(workspace, task, finding, cx),
            StageEvent::Ask(finding, question) => {
                self.ask_finding(workspace, task, finding, question, window, cx)
            }
            StageEvent::AcceptMemory => self.accept_memory(workspace, task, window, cx),
            StageEvent::DropMemory => self.drop_memory(workspace, task, window, cx),
            StageEvent::EditDraft(index, body) => {
                self.edit_review_draft(workspace, task, index, body, cx)
            }
            StageEvent::DropDraft(index) => self.drop_review_draft(workspace, task, index, cx),
            StageEvent::EditSummary(summary) => self.update_task(
                workspace,
                task,
                |task| task.stage_state.review_summary = summary,
                cx,
            ),
            StageEvent::AskDraft(index, question) => {
                self.ask_review_draft(task, index, question, window, cx)
            }
            StageEvent::SubmitReview(verdict, summary) => {
                self.submit_review(workspace, task, verdict, summary, window, cx)
            }
        }
    }

    fn inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InboxView> {
        if let Some(inbox) = &self.inbox {
            return inbox.clone();
        }
        let inbox = cx.new(InboxView::new);
        cx.subscribe_in(&inbox, window, |this, _, event, window, cx| match event {
            InboxEvent::Open(workspace, task) => {
                this.select(Selection::Task(*workspace, *task), window, cx)
            }
        })
        .detach();
        self.inbox = Some(inbox.clone());
        self.refresh_inbox(cx);
        inbox
    }

    fn home_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalPanel> {
        self.home_terminal
            .get_or_insert_with(|| {
                cx.new(|cx| TerminalPanel::new(paths::home_dir(), HashMap::new(), window, cx))
            })
            .clone()
    }

    fn settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<SettingsView> {
        if let Some(settings) = &self.settings {
            return settings.clone();
        }
        let settings = cx.new(|cx| SettingsView::new(window, cx));
        cx.subscribe_in(
            &settings,
            window,
            |this, _, event, window, cx| match event {
                SettingsEvent::ThemeChosen(choice) => this.choose_theme(choice.clone(), window, cx),
                SettingsEvent::Update => this.confirm_update(window, cx),
            },
        )
        .detach();
        self.settings = Some(settings.clone());
        settings
    }

    fn choose_theme(
        &mut self,
        choice: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.theme = choice;
        self.save();
        theme::apply(self.state.theme.as_deref(), Some(window), cx);
        cx.notify();
    }

    fn workspace_repo(&self, workspace: WorkspaceId) -> Option<(PathBuf, String)> {
        state::workspace(&self.state, workspace).map(|w| (w.repo_path.clone(), w.name.clone()))
    }

    fn board(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<BoardView>> {
        if let Some(board) = self.boards.get(&workspace) {
            return Some(board.clone());
        }
        let (repo_path, repo) = self.workspace_repo(workspace)?;
        let board = cx.new(|cx| BoardView::new(repo_path, repo, window, cx));
        cx.subscribe_in(
            &board,
            window,
            move |this, _, event, window, cx| match event {
                BoardEvent::StartTask(issue) => this.start_issue_task(
                    workspace,
                    issue.clone(),
                    Claim::AssignAndMove,
                    window,
                    cx,
                ),
                BoardEvent::NewTask => this.open_new_task(workspace, window, cx),
                BoardEvent::Move { issue, to, columns } => {
                    this.drop_issue(workspace, issue.clone(), to.clone(), columns, window, cx)
                }
            },
        )
        .detach();
        self.boards.insert(workspace, board.clone());
        Some(board)
    }

    fn merge_requests(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<MergeRequestsView>> {
        if let Some(view) = self.merge_requests.get(&workspace) {
            return Some(view.clone());
        }
        let (repo_path, repo) = self.workspace_repo(workspace)?;
        let view = cx.new(|cx| MergeRequestsView::new(repo_path, repo, window, cx));
        cx.subscribe_in(
            &view,
            window,
            move |this, _, event, window, cx| match event {
                MrEvent::AddressComments { mr, threads } => {
                    this.address_comments(workspace, mr.clone(), threads.clone(), window, cx)
                }
                MrEvent::Merged { merged, open } => {
                    this.offer_merged_cleanup(workspace, merged, open, window, cx)
                }
                MrEvent::Review(mr) => this.start_review_task(workspace, mr.clone(), window, cx),
                MrEvent::ResolveConflicts(mr) => {
                    this.resolve_conflicts(workspace, mr.clone(), window, cx)
                }
                MrEvent::MarkedReady(mr) => {
                    if let Some(id) = state::issue_for_mr(&this.state, workspace, mr) {
                        this.move_issue_to_review(workspace, id, window, cx)
                    }
                }
            },
        )
        .detach();
        self.merge_requests.insert(workspace, view.clone());
        Some(view)
    }

    fn attach_tasks(&self, workspace: WorkspaceId, cx: &mut Context<Self>) {
        let Some(workspace) = state::workspace(&self.state, workspace) else {
            return;
        };
        self.hub.update(cx, |hub, cx| {
            for task in &workspace.tasks {
                hub.attach_task(task, &workspace.name, cx);
            }
        });
    }

    fn selected_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalPanel>> {
        let (workspace, task) = state::selected_task(&self.state)?;
        if task.view != View::Terminal {
            return None;
        }
        let (repo, task, worktree) = (workspace.name.clone(), task.id, task.worktree.clone());
        Some(self.terminal(task, worktree, &repo, window, cx))
    }

    fn terminal(
        &mut self,
        task: TaskId,
        worktree: PathBuf,
        repo: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalPanel> {
        self.terminals
            .entry(task)
            .or_insert_with(|| {
                cx.new(|cx| TerminalPanel::new(worktree, task_env(repo), window, cx))
            })
            .clone()
    }

    fn selected_git(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<GitView>> {
        let (workspace, task) = state::selected_task(&self.state)?;
        if task.view != View::Git {
            return None;
        }
        let (workspace, task, worktree) = (workspace.id, task.id, task.worktree.clone());
        if let Some(git) = self.gits.get(&task) {
            return Some(git.clone());
        }
        let hub = self.hub.clone();
        let git = cx.new(|cx| GitView::new(worktree, task, hub, window, cx));
        cx.subscribe_in(
            &git,
            window,
            move |this, _, event, window, cx| match event {
                GitEvent::ResolveConflicts => {
                    this.resolve_local_conflicts(workspace, task, window, cx)
                }
            },
        )
        .detach();
        self.gits.insert(task, git.clone());
        Some(git)
    }

    fn selected_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<EditorView>> {
        let (workspace, task) = state::selected_task(&self.state)?;
        if task.view != View::Editor {
            return None;
        }
        let (repo, task, worktree) = (workspace.name.clone(), task.id, task.worktree.clone());
        let hub = self.hub.clone();
        Some(
            self.editors
                .entry(task)
                .or_insert_with(|| {
                    cx.new(|cx| EditorView::new(worktree, task, task_env(&repo), hub, window, cx))
                })
                .clone(),
        )
    }

    fn drop_task_views(&mut self, task: TaskId, cx: &mut Context<Self>) -> Option<KeptEdits> {
        self.agents.remove(&task);
        self.stage_panels.remove(&task);
        self.workflows.remove(&task);
        self.stage_files.remove(&task);
        self.stage_start_files.remove(&task);
        self.checks_status.remove(&task);
        self.check_runs.forget(task);
        self.pending_auto.clear(task);
        self.auto_checks.clear(task);
        self.gits.remove(&task);
        let editor = self.editors.remove(&task)?;
        editor.update(cx, |editor, cx| editor.shutdown(cx))
    }

    fn drop_views_of(&mut self, workspace: WorkspaceId, cx: &mut Context<Self>) {
        self.boards.remove(&workspace);
        self.merge_requests.remove(&workspace);
        let Some(workspace) = state::workspace(&self.state, workspace) else {
            return;
        };
        let tasks: Vec<TaskId> = workspace.tasks.iter().map(|task| task.id).collect();
        for task in tasks {
            self.terminals.remove(&task);
            self.drop_task_views(task, cx);
        }
    }

    pub fn select(&mut self, selection: Selection, window: &mut Window, cx: &mut Context<Self>) {
        match &selection {
            Selection::Board(workspace) => self.refresh_board(*workspace, window, cx),
            Selection::MergeRequests(workspace) => {
                if let Some(view) = self.merge_requests.get(workspace) {
                    view.update(cx, |view, cx| view.refresh(window, cx));
                }
            }
            _ => {}
        }
        self.state.selection = Some(selection);
        self.changed(window, cx);
    }

    fn set_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        if state::set_selected_view(&mut self.state, view) {
            self.changed(window, cx);
        }
    }

    pub fn toggle_expanded(&mut self, workspace: WorkspaceId, cx: &mut Context<Self>) {
        if let Some(target) = state::workspace_mut(&mut self.state, workspace) {
            target.expanded = !target.expanded;
            self.save();
            cx.notify();
        }
    }

    pub fn prompt_add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add workspace".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = paths
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .and_then(|paths| paths.into_iter().next())
            else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| this.add_workspace(&path, window, cx));
        })
        .detach();
    }

    fn add_workspace(&mut self, folder: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let resolved = folder
            .canonicalize()
            .with_context(|| format!("{} does not exist", folder.display()))
            .and_then(|path| {
                let name = worktree::repo_name(&path)
                    .with_context(|| format!("{} is not a git repository", path.display()))?;
                Ok((path, name))
            });
        match resolved {
            Ok((path, name)) => {
                let workspace = state::add_workspace(&mut self.state, path, name);
                self.attach_tasks(workspace, cx);
                self.changed(window, cx);
            }
            Err(err) => notify_error(format!("{err:#}"), window, cx),
        }
    }

    pub fn remove_workspace(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = state::workspace(&self.state, workspace) {
            let tasks: Vec<TaskId> = target.tasks.iter().map(|task| task.id).collect();
            self.hub.update(cx, |hub, cx| {
                for task in tasks {
                    hub.drop_task(task, cx);
                }
            });
        }
        self.drop_views_of(workspace, cx);
        state::remove_workspace(&mut self.state, workspace);
        self.changed(window, cx);
    }

    fn add_task(
        &mut self,
        workspace: WorkspaceId,
        task: Task,
        run_setup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = state::workspace(&self.state, workspace).map(|w| w.name.clone()) else {
            return;
        };
        let (task_id, worktree) = (task.id, task.worktree.clone());
        self.hub
            .update(cx, |hub, cx| hub.attach_task(&task, &repo, cx));
        state::add_task(&mut self.state, workspace, task);
        if let Some(script) = worktree::setup_script(&worktree).filter(|_| run_setup) {
            let command = format!(
                "bash '{}'",
                script.display().to_string().replace('\'', "'\\''")
            );
            let terminal = self.terminal(task_id, worktree, &repo, window, cx);
            terminal.update(cx, |terminal, cx| {
                terminal.run_in_new_tab("setup".to_string(), command, window, cx);
            });
        }
        self.changed(window, cx);
    }

    pub fn open_archive(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let view = cx.entity();
        dialogs::open_archive_dialog(
            target.title.clone(),
            window,
            cx,
            move |choice, window, cx| {
                view.update(cx, |this, cx| match choice {
                    ArchiveChoice::KeepFiles => this.archive(workspace, task, window, cx),
                    ArchiveChoice::RemoveFiles => {
                        this.remove_and_archive(workspace, task, window, cx)
                    }
                });
            },
        );
    }

    fn remove_and_archive(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_task_files(
            task,
            worktree::remove_worktree,
            window,
            cx,
            move |this, window, cx| this.archive(workspace, task, window, cx),
            notify_removal_failed,
        );
    }

    pub fn open_delete(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, target)) = state::find_task(&self.state, task) else {
            return;
        };
        let view = cx.entity();
        dialogs::open_delete_dialog(target.title.clone(), window, cx, move |window, cx| {
            view.update(cx, |this, cx| {
                this.delete(
                    workspace,
                    task,
                    window,
                    cx,
                    |_, _, _| {},
                    notify_removal_failed,
                )
            });
        });
    }

    pub(super) fn delete(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_deleted: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        on_failed: impl FnOnce(&mut Self, anyhow::Error, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.remove_task_files(
            task,
            worktree::force_remove_worktree,
            window,
            cx,
            move |this, window, cx| {
                let deletion = this
                    .hub
                    .update(cx, |hub, cx| hub.delete_task_threads(task, cx));
                cx.spawn_in(window, async move |_, cx| {
                    if let Err(err) = deletion.await {
                        let _ = cx.update(|window, cx| {
                            notify_error(
                                format!("Could not delete the agent threads: {err:#}"),
                                window,
                                cx,
                            );
                        });
                    }
                })
                .detach();
                state::delete_task(&mut this.state, workspace, task);
                this.changed(window, cx);
                on_deleted(this, window, cx);
            },
            on_failed,
        );
    }

    fn remove_task_files(
        &mut self,
        task: TaskId,
        remove: fn(&Path, &Path, Option<&str>) -> Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_removed: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        on_failed: impl FnOnce(&mut Self, anyhow::Error, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some((repo_path, target)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.repo_path.clone(), target))
        else {
            return;
        };
        let (worktree, branch) = (target.worktree.clone(), target.branch.clone());
        self.hub.update(cx, |hub, cx| hub.drop_task(task, cx));
        self.terminals.remove(&task);
        let kept = self.drop_task_views(task, cx);
        let removal =
            cx.background_spawn(async move { remove(&repo_path, &worktree, branch.as_deref()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = removal.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    on_removed(this, window, cx);
                    if let Some(kept) = kept {
                        show_kept_edits(&kept, window, cx);
                    }
                }
                Err(err) => {
                    this.reattach_task(task, cx);
                    on_failed(this, err, window, cx);
                }
            });
        })
        .detach();
    }

    fn archive(
        &mut self,
        workspace: WorkspaceId,
        task: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hub.update(cx, |hub, cx| hub.drop_task(task, cx));
        self.terminals.remove(&task);
        let kept = self.drop_task_views(task, cx);
        state::archive_task(&mut self.state, workspace, task);
        self.changed(window, cx);
        if let Some(kept) = kept {
            show_kept_edits(&kept, window, cx);
        }
    }

    fn reattach_task(&mut self, task: TaskId, cx: &mut Context<Self>) {
        self.drop_task_views(task, cx);
        let Some((repo, target)) = state::find_task(&self.state, task)
            .map(|(workspace, target)| (workspace.name.clone(), target))
        else {
            return;
        };
        self.hub
            .update(cx, |hub, cx| hub.attach_task(target, &repo, cx));
        cx.notify();
    }

    pub fn open_cleanup(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = state::workspace(&self.state, workspace) else {
            return;
        };
        let name = target.name.clone();
        let repo_path = target.repo_path.clone();
        let script = cleanup::script_path();
        let lookup = cx.background_spawn({
            let repo_path = repo_path.clone();
            async move { cleanup::run(&script, &repo_path, cleanup::Mode::DryRun) }
        });
        cx.spawn_in(window, async move |_, cx| {
            let result = lookup.await;
            let _ = cx.update(|window, cx| match result {
                Ok(report) if report.removed.is_empty() => {
                    window.push_notification(
                        Notification::info(format!("Nothing to clean up in {name}")),
                        cx,
                    );
                }
                Ok(report) => {
                    dialogs::open_cleanup_dialog(name, report, window, cx, move |window, cx| {
                        run_cleanup(repo_path.clone(), window, cx);
                    })
                }
                Err(err) => notify_error(format!("{err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn on_show_needs_you(&mut self, _: &ShowNeedsYou, window: &mut Window, cx: &mut Context<Self>) {
        self.select(Selection::NeedsYou, window, cx);
    }

    fn on_show_board(&mut self, _: &ShowBoard, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = state::workspace_for_selection(&self.state) {
            self.select(Selection::Board(workspace), window, cx);
        }
    }

    fn on_show_merge_requests(
        &mut self,
        _: &ShowMergeRequests,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = state::workspace_for_selection(&self.state) {
            self.select(Selection::MergeRequests(workspace), window, cx);
        }
    }

    fn on_open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.select(Selection::Settings, window, cx);
    }

    fn on_new_task(&mut self, _: &NewTask, window: &mut Window, cx: &mut Context<Self>) {
        match state::workspace_for_selection(&self.state) {
            Some(workspace) => self.open_new_task(workspace, window, cx),
            None => notify_error("Add a workspace first (\u{2318}O)".to_string(), window, cx),
        }
    }

    fn on_add_workspace(&mut self, _: &AddWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_add_workspace(window, cx);
    }

    fn on_show_agent(&mut self, _: &ShowAgent, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::Agent, window, cx);
    }

    fn on_show_workflow(&mut self, _: &ShowWorkflow, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::Workflow, window, cx);
    }

    fn on_show_git(&mut self, _: &ShowGit, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::Git, window, cx);
    }

    fn on_show_editor(&mut self, _: &ShowEditor, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::Editor, window, cx);
    }

    fn on_show_terminal(&mut self, _: &ShowTerminal, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::Terminal, window, cx);
    }

    fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        match self.state.selection.clone() {
            Some(Selection::Terminal) => self.home_terminal(window, cx).into_any_element(),
            Some(Selection::NeedsYou) => self.inbox(window, cx).into_any_element(),
            Some(Selection::Board(workspace)) => self.board(workspace, window, cx).map_or_else(
                || task_view::placeholder("", cx),
                IntoElement::into_any_element,
            ),
            Some(Selection::MergeRequests(workspace)) => {
                self.merge_requests(workspace, window, cx).map_or_else(
                    || task_view::placeholder("", cx),
                    IntoElement::into_any_element,
                )
            }
            Some(Selection::Settings) => self.settings(window, cx).into_any_element(),
            Some(Selection::Task(..)) => {
                let views = task_view::TaskViews {
                    agent: self.selected_agent(window, cx),
                    workflow: self.selected_workflow(window, cx),
                    git: self.selected_git(window, cx),
                    editor: self.selected_editor(window, cx),
                    terminal: self.selected_terminal(window, cx),
                };
                let Some((_, task)) = state::selected_task(&self.state) else {
                    return task_view::placeholder("", cx);
                };
                let view = cx.entity();
                task_view::render_task_view(
                    task,
                    views,
                    move |selected, window, cx| {
                        view.update(cx, |this, cx| this.set_view(selected, window, cx));
                    },
                    cx,
                )
            }
            None => task_view::placeholder("Add a workspace with \u{2318}O", cx),
        }
    }

    fn status_thread(&self, task: &Task, cx: &App) -> Option<Entity<AgentThread>> {
        self.agents
            .get(&task.id)
            .and_then(|agent| agent.read(cx).active_thread(cx))
            .or_else(|| open_thread(self.hub.read(cx), task.id, cx))
    }

    fn probe_status_settings(&self, cx: &mut Context<Self>) {
        let Some((workspace, task)) = state::selected_task(&self.state) else {
            return;
        };
        let thread = self.status_thread(task, cx);
        let record = thread.as_ref().map(|thread| thread.read(cx).record());
        if record.is_some_and(|record| !record.settings.is_empty()) {
            return;
        }
        let Some(agent) = status_bar::shown_agent(
            record,
            active_stage(&self.workflow, task),
            self.hub.read(cx).agents(),
        )
        .map(ToString::to_string) else {
            return;
        };
        self.hub.update(cx, |hub, cx| {
            hub.probe_settings(&agent, &workspace.repo_path, &workspace.name, cx)
        });
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let task = state::selected_task(&self.state);
        let hub = self.hub.read(cx);
        let thread = task.and_then(|(_, task)| self.status_thread(task, cx));
        let view = cx.entity();
        let update = status_bar::update_segment(
            self.update_status,
            move |window, cx| view.update(cx, |this, cx| this.confirm_update(window, cx)),
            cx,
        );
        let record = thread.as_ref().map(|thread| thread.read(cx).record());
        let agent = task
            .and_then(|(_, task)| {
                status_bar::shown_agent(record, active_stage(&self.workflow, task), hub.agents())
            })
            .map(ToString::to_string);
        let remembered = agent
            .as_deref()
            .map(|agent| hub.offered(agent))
            .unwrap_or_default();
        let (picked, hub_entity) = (thread.clone(), self.hub.clone());
        let settings = status_bar::setting_segments(
            record,
            remembered,
            move |kind, value, _, cx| {
                if let Some(thread) = &picked {
                    thread.update(cx, |thread, cx| thread.set_setting(kind, value, cx));
                    return;
                }
                let Some(agent) = &agent else {
                    return;
                };
                hub_entity.update(cx, |hub, cx| hub.record_default(agent, kind, value, cx));
            },
            cx,
        );
        status_bar::render_status_bar(task, record, settings, hub.limits(), unix_now(), update, cx)
    }
}

fn open_thread(hub: &AgentHub, task: TaskId, cx: &App) -> Option<Entity<AgentThread>> {
    hub.threads_for(task)
        .into_iter()
        .max_by_key(|thread| thread.read(cx).record().created_at)
}

fn kept_edits_message(kept: &KeptEdits) -> String {
    let files = kept
        .files
        .iter()
        .map(|file| file.to_string_lossy())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{files} changed on disk, so your edits were not saved. They are kept in {}.",
        kept.dir.display()
    )
}

fn show_kept_edits(kept: &KeptEdits, window: &mut Window, cx: &mut App) {
    let message = SharedString::from(kept_edits_message(kept));
    log::warn!("{message}");
    window.open_alert_dialog(cx, move |alert, _, _| {
        alert
            .title("Unsaved edits were kept")
            .description(message.clone())
    });
}

fn run_cleanup(repo_path: PathBuf, window: &mut Window, cx: &mut App) {
    let script = cleanup::script_path();
    let removal = cx
        .background_spawn(async move { cleanup::run(&script, &repo_path, cleanup::Mode::Remove) });
    window
        .spawn(cx, async move |cx| {
            let result = removal.await;
            let _ = cx.update(|window, cx| match result {
                Ok(report) if report.summary.is_empty() => {
                    window.push_notification(Notification::success("Clean-up finished"), cx)
                }
                Ok(report) => window.push_notification(Notification::success(report.summary), cx),
                Err(err) => notify_error(format!("{err:#}"), window, cx),
            });
        })
        .detach();
}

impl Focusable for AppView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let content = self.render_content(window, cx);
        let needs_you = self.inbox_items(cx).len();
        let sidebar = sidebar::render_sidebar(&self.state, needs_you, &self.hub, &view, window, cx);
        self.probe_status_settings(cx);
        let status_bar = self.render_status_bar(cx);
        v_flex()
            .id("rcs-app")
            .key_context("RcsApp")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::on_show_needs_you))
            .on_action(cx.listener(Self::on_show_board))
            .on_action(cx.listener(Self::on_show_merge_requests))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_new_task))
            .on_action(cx.listener(Self::on_add_workspace))
            .on_action(cx.listener(Self::on_show_agent))
            .on_action(cx.listener(Self::on_show_workflow))
            .on_action(cx.listener(Self::on_show_git))
            .on_action(cx.listener(Self::on_show_editor))
            .on_action(cx.listener(Self::on_show_terminal))
            .child(TitleBar::new().child(img(LOGO.clone()).size(px(LOGO_SIZE))))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("app-layout")
                        .on_resize(panes::save_on_resize(Pane::Sidebar, 0))
                        .child(panes::saved_panel(Pane::Sidebar, cx).child(sidebar))
                        .child(resizable_panel().child(div().size_full().child(content))),
                ),
            )
            .child(status_bar)
    }
}

fn notify_removal_failed(
    _: &mut AppView,
    err: anyhow::Error,
    window: &mut Window,
    cx: &mut Context<AppView>,
) {
    notify_error(
        format!("Could not remove the worktree: {err:#}"),
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kept_edits_message_names_the_files_and_the_folder() {
        let kept = KeptEdits {
            dir: PathBuf::from("/home/me/.rcs/unsaved/task-1"),
            files: vec![PathBuf::from("a.rs"), PathBuf::from("src/b.rs")],
        };

        assert_eq!(
            kept_edits_message(&kept),
            "a.rs, src/b.rs changed on disk, so your edits were not saved. \
             They are kept in /home/me/.rcs/unsaved/task-1."
        );
    }
}
