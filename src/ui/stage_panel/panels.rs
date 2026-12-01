use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Focusable as _, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use super::{Asking, ChecksStatus, StageEvent, StagePanel};
use crate::stages::checks::CheckResult;
use crate::stages::findings::{Finding, Severity, Triage};
use crate::stages::flow;
use crate::stages::workflow::StageConfig;
use crate::stages::{MemoryStep, gate_open};
use crate::ui::{Glow as _, muted};

const PLAN_HEIGHT: f32 = 420.;
const CHECK_OUTPUT_HEIGHT: f32 = 240.;

pub(super) fn label(text: &'static str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn status_dot(color: Hsla) -> impl IntoElement {
    div().flex_shrink_0().size_2().rounded_full().bg(color)
}

fn severity_color(severity: Severity, cx: &App) -> Hsla {
    match severity {
        Severity::Red => cx.theme().danger,
        Severity::Yellow => cx.theme().warning,
        Severity::Green => cx.theme().success,
    }
}

fn triage_text(triage: Triage) -> &'static str {
    match triage {
        Triage::Fix => "Sent to TDD",
        Triage::Skip => "Skipped",
        Triage::Asked => "Asked",
    }
}

impl StagePanel {
    pub(super) fn render_plan(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        if self.files.plan.is_none() {
            return muted("Waiting for the plan\u{2026}", cx);
        }
        v_flex()
            .gap_2()
            .child(
                Textarea::new(&self.plan_input)
                    .h(px(PLAN_HEIGHT))
                    .focus_glow(&self.plan_input.focus_handle(cx), window, cx),
            )
            .child(
                Button::new("approve-plan")
                    .label("Approve")
                    .small()
                    .primary()
                    .glow(cx)
                    .on_click(cx.listener(|this, _, window, cx| this.approve(window, cx))),
            )
            .into_any_element()
    }

    pub(super) fn render_tdd(&self, stage: &StageConfig, cx: &Context<Self>) -> AnyElement {
        let state = &self.task.stage_state;
        let running = self.checks_status == ChecksStatus::Running;
        let checks = match &state.checks {
            None => muted("No checks have run yet", cx),
            Some(checks) if checks.is_empty() => muted("No checks found for this repo", cx),
            Some(checks) => v_flex()
                .gap_1()
                .children(
                    checks
                        .iter()
                        .enumerate()
                        .map(|(index, check)| self.render_check(index, check, cx)),
                )
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(
                Button::new("run-checks")
                    .label("Run checks")
                    .small()
                    .outline()
                    .loading(running)
                    .disabled(running)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(StageEvent::RunChecks))),
            )
            .when(self.checks_status == ChecksStatus::DockerDown, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(cx.theme().danger)
                                .child("Docker is not running"),
                        )
                        .child(
                            Button::new("start-docker")
                                .label("Start Docker")
                                .xsmall()
                                .primary()
                                .glow(cx)
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(StageEvent::StartDocker)),
                                ),
                        ),
                )
            })
            .child(checks)
            .when(!gate_open(stage, state, None), |this| {
                this.child(muted("Next unlocks when all checks pass", cx))
            })
            .into_any_element()
    }

    fn render_check(&self, index: usize, check: &CheckResult, cx: &Context<Self>) -> AnyElement {
        let color = if check.passed {
            cx.theme().success
        } else {
            cx.theme().danger
        };
        let expanded = self.expanded_checks.contains(&index);
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .id(("check", index))
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_check(index, cx)))
                    .child(status_dot(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(check.command.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if expanded { "Hide" } else { "Output" }),
                    ),
            )
            .when(expanded, |this| {
                this.child(
                    div()
                        .id(("check-output", index))
                        .max_h(px(CHECK_OUTPUT_HEIGHT))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().secondary)
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(check.output.clone()),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_review(
        &self,
        stage: &StageConfig,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .gap_2()
            .child(
                Button::new("rerun-review")
                    .label("Re-run review")
                    .small()
                    .outline()
                    .disabled(!flow::can_rerun_review(
                        &self.task.stage_state,
                        &stage.name,
                        &self.threads,
                    ))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(StageEvent::RerunReview))),
            )
            .child(self.render_findings(stage, window, cx))
            .into_any_element()
    }

    fn render_findings(
        &self,
        stage: &StageConfig,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let findings = match &self.files.findings {
            None => return muted("Waiting for the review\u{2026}", cx),
            Some(Err(error)) => {
                return muted(format!("Could not read the review file: {error}"), cx);
            }
            Some(Ok(findings)) => findings,
        };
        if findings.is_empty() {
            return muted("No findings", cx);
        }
        let state = &self.task.stage_state;
        v_flex()
            .gap_2()
            .children(
                findings
                    .iter()
                    .enumerate()
                    .map(|(index, finding)| self.render_finding(index, finding, window, cx)),
            )
            .when(!gate_open(stage, state, Some(findings)), |this| {
                this.child(muted("Next unlocks when every finding is triaged", cx))
            })
            .into_any_element()
    }

    fn render_finding(
        &self,
        index: usize,
        finding: &Finding,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let asking = self.asking == Some(Asking::Finding(finding.id.clone()));
        v_flex()
            .gap_1()
            .p_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(self.render_finding_place(finding, cx))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(finding.title.clone()),
            )
            .child(div().text_sm().child(finding.body.clone()))
            .child(render_finding_buttons(index, &finding.id, cx))
            .when(asking, |this| {
                this.child(self.render_ask_row(("finding-send", index), window, cx))
            })
            .into_any_element()
    }

    fn render_finding_place(&self, finding: &Finding, cx: &Context<Self>) -> impl IntoElement {
        let triage = self.task.stage_state.triage.get(&finding.id).copied();
        h_flex()
            .gap_2()
            .child(status_dot(severity_color(finding.severity, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{}:{}", finding.file, finding.line)),
            )
            .when_some(triage, |this, triage| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(triage_text(triage)),
                )
            })
    }

    pub(super) fn render_ask_row(
        &self,
        send_id: (&'static str, usize),
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        h_flex()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.ask_input).small().focus_glow(
                        &self.ask_input.focus_handle(cx),
                        window,
                        cx,
                    )),
            )
            .child(
                Button::new(send_id)
                    .label("Send")
                    .xsmall()
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| this.send_question(cx))),
            )
            .into_any_element()
    }

    pub(super) fn render_mr(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        match &self.files.mr_draft {
            None => return muted("Waiting for the MR draft\u{2026}", cx),
            Some(Err(error)) => return muted(format!("Could not read the MR draft: {error}"), cx),
            Some(Ok(_)) => {}
        }
        v_flex()
            .gap_2()
            .child(self.render_mr_inputs(window, cx))
            .child(self.render_open_mr(cx))
            .children(self.mr_status().map(|status| muted(status, cx)))
            .children(self.render_memory(cx))
            .into_any_element()
    }

    fn render_mr_inputs(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let inputs = &self.mr_inputs;
        v_flex()
            .gap_2()
            .child(label("Commit message", cx))
            .child(Textarea::new(&inputs.commit_message).focus_glow(
                &inputs.commit_message.focus_handle(cx),
                window,
                cx,
            ))
            .child(label("Title", cx))
            .child(Input::new(&inputs.title).focus_glow(&inputs.title.focus_handle(cx), window, cx))
            .child(label("Description", cx))
            .child(Textarea::new(&inputs.body).focus_glow(
                &inputs.body.focus_handle(cx),
                window,
                cx,
            ))
    }

    fn render_open_mr(&self, cx: &Context<Self>) -> impl IntoElement {
        let sent = self.task.stage_state.mr_sent;
        Button::new("open-mr")
            .label("Commit & open MR")
            .small()
            .primary()
            .when(!sent, |button| button.glow(cx))
            .disabled(sent)
            .on_click(cx.listener(|this, _, _, cx| this.open_mr(cx)))
    }

    fn mr_status(&self) -> Option<String> {
        let state = &self.task.stage_state;
        match (state.mr_sent, state.mr_number) {
            (_, Some(number)) => Some(format!("Merge request !{number} is open")),
            (true, None) => Some("Waiting for the merge request\u{2026}".to_string()),
            (false, None) => None,
        }
    }

    fn render_memory(&self, cx: &Context<Self>) -> Option<AnyElement> {
        match self.task.stage_state.memory {
            MemoryStep::None => None,
            MemoryStep::Accepted => Some(muted("Memory saved", cx)),
            MemoryStep::Dropped => Some(muted("Memory dropped", cx)),
            MemoryStep::Proposed => {
                let draft = self.files.memory.as_ref()?;
                Some(render_memory_proposal(&draft.text, cx))
            }
        }
    }
}

fn render_finding_buttons(index: usize, id: &str, cx: &Context<StagePanel>) -> impl IntoElement {
    let button = |name: &'static str, text: &'static str| {
        Button::new((name, index)).label(text).xsmall().outline()
    };
    let (fix_id, skip_id, ask_id) = (id.to_string(), id.to_string(), id.to_string());
    h_flex()
        .gap_1()
        .child(
            button("finding-fix", "Fix")
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(StageEvent::Fix(fix_id.clone())))),
        )
        .child(
            button("finding-skip", "Skip").on_click(
                cx.listener(move |_, _, _, cx| cx.emit(StageEvent::Skip(skip_id.clone()))),
            ),
        )
        .child(
            button("finding-ask", "Ask").on_click(cx.listener(move |this, _, window, cx| {
                this.ask(Asking::Finding(ask_id.clone()), window, cx)
            })),
        )
}

fn render_memory_proposal(text: &str, cx: &Context<StagePanel>) -> AnyElement {
    v_flex()
        .gap_2()
        .child(label("Memory proposal", cx))
        .child(
            div()
                .p_2()
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .text_sm()
                .child(TextView::markdown("memory-proposal", text.to_string())),
        )
        .child(render_memory_buttons(cx))
        .into_any_element()
}

fn render_memory_buttons(cx: &Context<StagePanel>) -> impl IntoElement {
    h_flex()
        .gap_1()
        .child(
            Button::new("accept-memory")
                .label("Accept")
                .xsmall()
                .primary()
                .glow(cx)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(StageEvent::AcceptMemory))),
        )
        .child(
            Button::new("drop-memory")
                .label("Drop")
                .xsmall()
                .ghost()
                .on_click(cx.listener(|_, _, _, cx| cx.emit(StageEvent::DropMemory))),
        )
}
