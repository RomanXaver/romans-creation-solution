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
use crate::stages::drafts::MrDraft;
use crate::stages::findings::Finding;
use crate::stages::flow::{self, StageMark, StagePaths, TaskFiles};
use crate::stages::workflow::Workflow;
use crate::stages::{StageKind, StageMove, active_stage, stage_kind};
use crate::theme;
use crate::ui::notify_error;

const SAVE_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq)]
pub enum StageEvent {
    Approve,
    RerunReview,
    Move(StageMove),
    StartStage,
    RunChecks,
    StartDocker,
    Fix(String),
    Skip(String),
    Ask(String, String),
    SaveMrDraft(MrDraft),
    OpenMr,
    AcceptMemory,
    DropMemory,
    EditDraft(usize, String),
    EditSummary(String),
    DropDraft(usize),
    AskDraft(usize, String),
    SubmitReview(ReviewVerdict, String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksStatus {
    #[default]
    Idle,
    Running,
    DockerDown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Asking {
    Finding(String),
    Draft(usize),
}

struct MrInputs {
    commit_message: Entity<TextareaState>,
    title: Entity<InputState>,
    body: Entity<TextareaState>,
}

pub struct StagePanel {
    task: Task,
    threads: HashMap<ThreadId, ThreadStatus>,
    workflow: Workflow,
    paths: Option<StagePaths>,
    files: TaskFiles,
    checks_status: ChecksStatus,
    expanded_checks: HashSet<usize>,
    plan_input: Entity<TextareaState>,
    plan_loaded: Option<String>,
    plan_save: gpui_kit::Task<()>,
    mr_inputs: MrInputs,
    mr_loaded: Option<MrDraft>,
    mr_save: gpui_kit::Task<()>,
    asking: Option<Asking>,
    ask_input: Entity<InputState>,
    review_inputs: review::ReviewInputs,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<StageEvent> for StagePanel {}

impl StagePanel {
    pub fn new(task: &Task, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let plan_input = cx.new(|cx| TextareaState::new(window, cx));
        let mr_inputs = MrInputs {
            commit_message: cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 6)),
            title: cx.new(|cx| InputState::new(window, cx)),
            body: cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 12)),
        };
        let ask_input = cx.new(|cx| InputState::new(window, cx).placeholder("Your question"));
        let on_mr_change = |this: &mut Self, event: &InputEvent, cx: &mut Context<Self>| {
            if matches!(event, InputEvent::Change) {
                this.schedule_mr_save(cx);
            }
        };
        let subscriptions = vec![
            cx.subscribe_in(&plan_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.schedule_plan_save(window, cx);
                }
            }),
            cx.subscribe(&mr_inputs.commit_message, move |this, _, event, cx| {
                on_mr_change(this, event, cx)
            }),
            cx.subscribe(&mr_inputs.title, move |this, _, event, cx| {
                on_mr_change(this, event, cx)
            }),
            cx.subscribe(&mr_inputs.body, move |this, _, event, cx| {
                on_mr_change(this, event, cx)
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
            expanded_checks: HashSet::new(),
            plan_input,
            plan_loaded: None,
            plan_save: gpui_kit::Task::ready(()),
            mr_inputs,
            mr_loaded: None,
            mr_save: gpui_kit::Task::ready(()),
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
        if files.mr_draft() != self.mr_loaded.as_ref() {
            if let Some(draft) = files.mr_draft() {
                self.fill_mr_inputs(draft, window, cx);
            }
            self.mr_loaded = files.mr_draft().cloned();
        }
        self.paths = Some(paths);
        self.files = files;
        cx.notify();
    }

    pub fn set_checks_status(&mut self, status: ChecksStatus, cx: &mut Context<Self>) {
        self.checks_status = status;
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

    pub fn request(&mut self, event: StageEvent, cx: &mut Context<Self>) {
        cx.emit(event);
    }

    fn fill_mr_inputs(&self, draft: &MrDraft, window: &mut Window, cx: &mut Context<Self>) {
        let inputs = &self.mr_inputs;
        inputs.commit_message.update(cx, |input, cx| {
            input.set_value(draft.commit_message.clone(), window, cx)
        });
        inputs.title.update(cx, |input, cx| {
            input.set_value(draft.title.clone(), window, cx)
        });
        inputs.body.update(cx, |input, cx| {
            input.set_value(draft.body.clone(), window, cx)
        });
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

    fn mr_draft(&self, cx: &Context<Self>) -> MrDraft {
        let inputs = &self.mr_inputs;
        MrDraft {
            commit_message: inputs.commit_message.read(cx).value().to_string(),
            title: inputs.title.read(cx).value().to_string(),
            body: inputs.body.read(cx).value().to_string(),
        }
    }

    fn schedule_mr_save(&mut self, cx: &mut Context<Self>) {
        self.mr_save = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| this.save_mr_draft(cx));
        });
    }

    fn save_mr_draft(&mut self, cx: &mut Context<Self>) {
        let draft = self.mr_draft(cx);
        if self.mr_loaded.as_ref() == Some(&draft) {
            return;
        }
        self.mr_loaded = Some(draft.clone());
        cx.emit(StageEvent::SaveMrDraft(draft));
    }

    fn approve(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.plan_save = gpui_kit::Task::ready(());
        self.save_plan(window, cx);
        cx.emit(StageEvent::Approve);
    }

    fn open_mr(&mut self, cx: &mut Context<Self>) {
        self.mr_save = gpui_kit::Task::ready(());
        self.save_mr_draft(cx);
        cx.emit(StageEvent::OpenMr);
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

    fn render_stage_body(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let stage = active_stage(&self.workflow, &self.task)?;
        Some(match stage_kind(stage) {
            StageKind::Plan => self.render_plan(cx),
            StageKind::Tdd => self.render_tdd(stage, cx),
            StageKind::Review => self.render_review(stage, cx),
            StageKind::Mr => self.render_mr(cx),
        })
    }

    fn render_feature(&self, cx: &Context<Self>) -> AnyElement {
        let panel = cx.entity();
        let controls = stage_controls(
            "stage",
            &self.workflow,
            &self.task,
            &self.threads,
            self.files.findings(),
            move |event, _, cx| panel.update(cx, |panel, cx| panel.request(event, cx)),
        );
        v_flex()
            .size_full()
            .gap_3()
            .child(self.render_stage_bar(cx))
            .child(controls.moves)
            .children(controls.start)
            .child(
                v_flex()
                    .id("stage-body")
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_y_scroll()
                    .children(self.render_stage_body(cx)),
            )
            .into_any_element()
    }
}

pub struct StageControls {
    pub moves: AnyElement,
    pub start: Option<AnyElement>,
}

pub fn stage_controls(
    id: &str,
    workflow: &Workflow,
    task: &Task,
    threads: &HashMap<ThreadId, ThreadStatus>,
    findings: Option<&[Finding]>,
    on_event: impl Fn(StageEvent, &mut Window, &mut App) + Clone + 'static,
) -> StageControls {
    let stage = active_stage(workflow, task);
    let button = |name: &str, label: &'static str, step: StageMove| {
        let on_event = on_event.clone();
        Button::new(SharedString::from(format!("{id}-{name}")))
            .label(label)
            .xsmall()
            .outline()
            .disabled(!flow::can_move(step, stage, &task.stage_state, findings))
            .on_click(move |_, window, cx| on_event(StageEvent::Move(step), window, cx))
    };
    let moves = h_flex()
        .gap_1()
        .child(button("back", "Back", StageMove::Back))
        .child(button("skip", "Skip", StageMove::Skip))
        .child(button("next", "Next", StageMove::Next))
        .into_any_element();
    let start = flow::stage_to_offer(workflow, task, threads).map(|stage| {
        let on_event = on_event.clone();
        Button::new(SharedString::from(format!("{id}-start")))
            .label(format!("Start {}", stage.name))
            .small()
            .primary()
            .on_click(move |_, window, cx| on_event(StageEvent::StartStage, window, cx))
            .into_any_element()
    });
    StageControls { moves, start }
}

impl Render for StagePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.task.kind {
            TaskKind::Review { number } => self.render_review_task(number, window, cx),
            TaskKind::Feature | TaskKind::Main => self.render_feature(cx),
        }
    }
}
