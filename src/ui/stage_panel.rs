mod panels;
mod review;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};

use crate::agents::thread::{ThreadId, ThreadStatus};
use crate::model::{Task, TaskKind};
use crate::provider::ReviewVerdict;
use crate::stages::checks::ChecksStatus;
use crate::stages::flow::{self, StageMark, StagePaths, StepAction, TaskFiles};
use crate::stages::workflow::{StageConfig, Workflow};
use crate::stages::{StageKind, StageMove, active_stage, stage_kind};
use crate::theme;
use crate::ui::{muted, notify_error};

const SAVE_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq)]
pub enum StageEvent {
    Approve,
    RerunReview,
    Move(StageMove),
    StartStage,
    RunChecks,
    StartDocker,
    GoBackTo(String),
    Fix(String),
    Skip(String),
    Ask(String, String),
    AcceptMemory,
    DropMemory,
    EditDraft(usize, String),
    EditSummary(String),
    DropDraft(usize),
    AskDraft(usize, String),
    SubmitReview(ReviewVerdict, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Asking {
    Finding(String),
    Draft(usize),
}

pub struct StagePanel {
    task: Task,
    threads: HashMap<ThreadId, ThreadStatus>,
    workflow: Workflow,
    paths: Option<StagePaths>,
    files: TaskFiles,
    checks_status: ChecksStatus,
    viewing: Option<String>,
    expanded_checks: HashSet<usize>,
    plan_input: Entity<TextareaState>,
    plan_loaded: Option<String>,
    plan_save: gpui_kit::Task<()>,
    asking: Option<Asking>,
    ask_input: Entity<InputState>,
    review_inputs: review::ReviewInputs,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<StageEvent> for StagePanel {}

impl StagePanel {
    pub fn new(task: &Task, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let plan_input = cx.new(|cx| TextareaState::new(window, cx));
        let ask_input = cx.new(|cx| InputState::new(window, cx).placeholder("Your question"));
        let subscriptions = vec![
            cx.subscribe_in(&plan_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.schedule_plan_save(window, cx);
                }
            }),
            cx.subscribe(&ask_input, |this, _, event, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.send_question(cx);
                }
            }),
        ];
        let review_inputs =
            review::ReviewInputs::new(task.stage_state.review_summary.clone(), window, cx);
        Self {
            task: task.clone(),
            threads: HashMap::new(),
            workflow: Workflow { stages: Vec::new() },
            paths: None,
            files: TaskFiles::default(),
            checks_status: ChecksStatus::Idle,
            viewing: None,
            expanded_checks: HashSet::new(),
            plan_input,
            plan_loaded: None,
            plan_save: gpui_kit::Task::ready(()),
            asking: None,
            ask_input,
            review_inputs,
            _subscriptions: subscriptions,
        }
    }

    pub fn with_workflow(mut self, workflow: Workflow) -> Self {
        self.workflow = workflow;
        self
    }

    pub fn set_task(
        &mut self,
        task: &Task,
        threads: HashMap<ThreadId, ThreadStatus>,
        cx: &mut Context<Self>,
    ) {
        if self.task.stage_state.checks != task.stage_state.checks {
            self.expanded_checks.clear();
        }
        self.task = task.clone();
        self.threads = threads;
        cx.notify();
    }

    pub fn set_files(
        &mut self,
        paths: StagePaths,
        files: TaskFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if files.plan != self.plan_loaded {
            let text = files.plan.clone().unwrap_or_default();
            self.plan_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
            self.plan_loaded = files.plan.clone();
        }
        self.paths = Some(paths);
        self.files = files;
        cx.notify();
    }

    pub fn set_checks_status(&mut self, status: ChecksStatus, cx: &mut Context<Self>) {
        self.checks_status = status;
        cx.notify();
    }

    pub fn view_stage(&mut self, stage: Option<String>, cx: &mut Context<Self>) {
        if self.viewing == stage {
            return;
        }
        self.viewing = stage;
        cx.notify();
    }

    pub fn task(&self) -> &Task {
        &self.task
    }

    pub fn workflow(&self) -> &Workflow {
        &self.workflow
    }

    pub fn threads(&self) -> &HashMap<ThreadId, ThreadStatus> {
        &self.threads
    }

    pub fn files(&self) -> &TaskFiles {
        &self.files
    }

    pub fn checks_status(&self) -> ChecksStatus {
        self.checks_status
    }

    pub fn request(&mut self, event: StageEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event == StageEvent::Approve {
            self.plan_save = gpui_kit::Task::ready(());
            self.save_plan(window, cx);
        }
        cx.emit(event);
    }

    fn schedule_plan_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.plan_save = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update_in(cx, |this, window, cx| this.save_plan(window, cx));
        });
    }

    fn save_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.paths.as_ref().and_then(|paths| paths.plan.clone()) else {
            return;
        };
        let text = self.plan_input.read(cx).value().to_string();
        if self.plan_loaded.as_deref() == Some(text.as_str()) {
            return;
        }
        self.plan_loaded = Some(text.clone());
        let write = cx.background_spawn(async move { std::fs::write(&path, text) });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = write.await {
                let _ = cx.update(|window, cx| {
                    notify_error(format!("Could not save the plan: {err}"), window, cx)
                });
            }
        })
        .detach();
    }

    fn go_back_to(&mut self, stage: String, cx: &mut Context<Self>) {
        self.viewing = None;
        cx.emit(StageEvent::GoBackTo(stage));
        cx.notify();
    }

    fn ask(&mut self, asking: Asking, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = Some(asking);
        self.ask_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn send_question(&mut self, cx: &mut Context<Self>) {
        let question = self.ask_input.read(cx).value().trim().to_string();
        if question.is_empty() {
            return;
        }
        let Some(asking) = self.asking.take() else {
            return;
        };
        cx.emit(match asking {
            Asking::Finding(finding) => StageEvent::Ask(finding, question),
            Asking::Draft(index) => StageEvent::AskDraft(index, question),
        });
        cx.notify();
    }

    fn toggle_check(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.expanded_checks.remove(&index) {
            self.expanded_checks.insert(index);
        }
        cx.notify();
    }

    fn render_stage_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let palette = theme::current(cx);
        let marks = flow::stage_marks(&self.workflow, &self.task);
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(self.workflow.stages.iter().zip(marks).map(|(stage, mark)| {
                let chip = div()
                    .px_2()
                    .py_0p5()
                    .rounded(cx.theme().radius)
                    .text_xs()
                    .border_1();
                match mark {
                    StageMark::Active => chip
                        .bg(palette.accent)
                        .border_color(palette.accent)
                        .text_color(palette.on_accent)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(stage.name.clone()),
                    StageMark::Done => chip
                        .border_color(cx.theme().success)
                        .text_color(cx.theme().success)
                        .child(format!("\u{2713} {}", stage.name)),
                    StageMark::Pending => chip
                        .border_color(cx.theme().border)
                        .text_color(cx.theme().muted_foreground)
                        .child(stage.name.clone()),
                }
            }))
    }

    fn viewed_stage(&self) -> Option<&StageConfig> {
        let name = self.viewing.as_deref()?;
        if self.task.stage.as_deref() == Some(name) {
            return None;
        }
        self.workflow.stages.iter().find(|stage| stage.name == name)
    }

    fn render_stage_body(&self, stage: &StageConfig, cx: &Context<Self>) -> AnyElement {
        match stage_kind(stage) {
            StageKind::Plan => self.render_plan(cx),
            StageKind::Tdd => self.render_tdd(cx),
            StageKind::Review => self.render_review(stage, cx),
            StageKind::Mr => self.render_mr(cx),
        }
    }

    fn render_controls(&self, cx: &Context<Self>) -> AnyElement {
        let panel = cx.entity();
        let controls = stage_controls(
            "stage",
            &self.workflow,
            &self.task,
            &self.threads,
            &self.files,
            self.checks_status,
            move |event, window, cx| panel.update(cx, |panel, cx| panel.request(event, window, cx)),
        );
        h_flex()
            .gap_1()
            .child(controls.next)
            .children(controls.skip)
            .into_any_element()
    }

    fn render_looking_at(&self, stage: &StageConfig, cx: &Context<Self>) -> AnyElement {
        let name = stage.name.clone();
        let position = |name: &str| {
            self.workflow
                .stages
                .iter()
                .position(|step| step.name == name)
        };
        let earlier = matches!(
            (position(&stage.name), self.task.stage.as_deref().and_then(position)),
            (Some(viewed), Some(active)) if viewed < active
        );
        h_flex()
            .gap_2()
            .child(muted(format!("Looking at {}", stage.name), cx))
            .child(
                Button::new("go-back-to-stage")
                    .label("Go back to this step")
                    .small()
                    .outline()
                    .disabled(!earlier)
                    .on_click(cx.listener(move |this, _, _, cx| this.go_back_to(name.clone(), cx))),
            )
            .into_any_element()
    }

    fn render_feature(&self, cx: &Context<Self>) -> AnyElement {
        let viewed = self.viewed_stage();
        let header = match viewed {
            Some(stage) => self.render_looking_at(stage, cx),
            None => self.render_controls(cx),
        };
        let body = viewed
            .or_else(|| active_stage(&self.workflow, &self.task))
            .map(|stage| self.render_stage_body(stage, cx));
        v_flex()
            .size_full()
            .gap_3()
            .child(self.render_stage_bar(cx))
            .child(header)
            .child(
                v_flex()
                    .id("stage-body")
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_y_scroll()
                    .children(body),
            )
            .into_any_element()
    }
}

pub struct StageControls {
    pub next: AnyElement,
    pub skip: Option<AnyElement>,
}

pub fn stage_controls(
    id: &str,
    workflow: &Workflow,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
    files: &TaskFiles,
    checks: ChecksStatus,
    on_event: impl Fn(StageEvent, &mut Window, &mut App) + Clone + 'static,
) -> StageControls {
    let step = flow::next_step(workflow, task, files, threads, checks);
    let next = {
        let on_event = on_event.clone();
        Button::new(SharedString::from(format!("{id}-next")))
            .label(step.label)
            .small()
            .primary()
            .disabled(step.action.is_none())
            .on_click(move |_, window, cx| {
                if let Some(action) = step.action {
                    on_event(step_event(action), window, cx);
                }
            })
            .into_any_element()
    };
    let skip = flow::skip_label(workflow, task).map(|label| {
        Button::new(SharedString::from(format!("{id}-skip")))
            .label(label)
            .xsmall()
            .outline()
            .on_click(move |_, window, cx| on_event(StageEvent::Move(StageMove::Skip), window, cx))
            .into_any_element()
    });
    StageControls { next, skip }
}

fn step_event(action: StepAction) -> StageEvent {
    match action {
        StepAction::Start => StageEvent::StartStage,
        StepAction::Approve => StageEvent::Approve,
        StepAction::RunChecks => StageEvent::RunChecks,
        StepAction::StartDocker => StageEvent::StartDocker,
        StepAction::Next => StageEvent::Move(StageMove::Next),
    }
}

impl Render for StagePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.task.kind {
            TaskKind::Review { number } => self.render_review_task(number, window, cx),
            TaskKind::Feature | TaskKind::Main => self.render_feature(cx),
        }
    }
}
