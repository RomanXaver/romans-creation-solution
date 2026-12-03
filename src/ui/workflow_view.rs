use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px,
};

use crate::agents::thread::ThreadStatus;
use crate::stages::diagram::{self, DiagramStage, GateMark};
use crate::stages::flow::StageMark;
use crate::theme;
use crate::ui::stage_panel::{StagePanel, stage_controls};

const BOX_WIDTH: f32 = 180.;
const ARROW_WIDTH: f32 = 28.;

pub struct WorkflowView {
    panel: Entity<StagePanel>,
    focus_handle: FocusHandle,
    _observe: Subscription,
}

impl WorkflowView {
    pub fn new(panel: Entity<StagePanel>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            focus_handle: cx.focus_handle(),
            _observe: observe,
        }
    }

    fn render_diagram(
        &self,
        stages: &[DiagramStage],
        finished: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let mut row = h_flex()
            .id("workflow-diagram")
            .w_full()
            .p_4()
            .items_center()
            .overflow_x_scroll()
            .child(render_event(false, finished, cx));
        for stage in stages {
            row = row
                .child(render_arrow(cx))
                .child(render_stage(stage, cx))
                .child(render_arrow(cx))
                .child(render_gate(stage, cx));
        }
        row.child(render_arrow(cx))
            .child(render_event(true, finished, cx))
    }

    fn render_actions(&self, cx: &Context<Self>) -> impl IntoElement {
        let panel = self.panel.read(cx);
        let entity = self.panel.clone();
        let controls = stage_controls(
            "workflow",
            panel.workflow(),
            panel.task(),
            panel.threads(),
            panel.files(),
            panel.checks_status(),
            move |event, window, cx| {
                entity.update(cx, |panel, cx| panel.request(event, window, cx))
            },
        );
        h_flex()
            .px_4()
            .gap_1()
            .child(controls.next)
            .children(controls.skip)
    }
}

pub fn status_text(status: &ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Idle => "Not started",
        ThreadStatus::Queued => "Waiting for a free slot",
        ThreadStatus::Working => "Working\u{2026}",
        ThreadStatus::WaitingForInput => "Waiting for you",
        ThreadStatus::Done => "Done",
        ThreadStatus::Failed(_) => "Failed",
    }
}

fn render_event(end: bool, finished: bool, cx: &App) -> AnyElement {
    let circle = div()
        .flex_none()
        .size_8()
        .rounded_full()
        .border_color(cx.theme().muted_foreground);
    if !end {
        return circle.border_1().into_any_element();
    }
    circle
        .border_4()
        .when(finished, |this| {
            this.border_color(cx.theme().success).bg(cx.theme().success)
        })
        .into_any_element()
}

fn render_arrow(cx: &App) -> AnyElement {
    h_flex()
        .flex_none()
        .items_center()
        .text_color(cx.theme().muted_foreground)
        .child(
            div()
                .w(px(ARROW_WIDTH))
                .h(px(1.))
                .bg(cx.theme().muted_foreground),
        )
        .child(div().text_xs().child("\u{25B6}"))
        .into_any_element()
}

fn render_stage(stage: &DiagramStage, cx: &App) -> AnyElement {
    let palette = theme::current(cx);
    let detail = match &stage.model {
        Some(model) => format!("{} \u{b7} {model}", stage.skill),
        None => stage.skill.clone(),
    };
    let card = v_flex()
        .flex_none()
        .w(px(BOX_WIDTH))
        .px_3()
        .py_2()
        .gap_0p5()
        .rounded(cx.theme().radius)
        .border_1()
        .text_sm();
    let card = match stage.mark {
        StageMark::Active => card
            .bg(palette.accent)
            .border_color(palette.accent)
            .text_color(palette.on_accent)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate()
                    .child(stage.name.clone()),
            )
            .child(div().text_xs().truncate().child(detail)),
        StageMark::Done => card
            .border_color(cx.theme().success)
            .text_color(cx.theme().success)
            .child(div().truncate().child(format!("\u{2713} {}", stage.name)))
            .child(div().text_xs().truncate().child(detail)),
        StageMark::Pending => card
            .border_color(cx.theme().border)
            .text_color(cx.theme().muted_foreground)
            .child(div().truncate().child(stage.name.clone()))
            .child(div().text_xs().truncate().child(detail)),
    };
    card.when_some(stage.status.as_ref(), |this, status| {
        this.child(
            div()
                .text_xs()
                .when(matches!(status, ThreadStatus::Failed(_)), |this| {
                    this.text_color(cx.theme().danger)
                })
                .child(status_text(status)),
        )
    })
    .into_any_element()
}

fn render_gate(stage: &DiagramStage, cx: &App) -> AnyElement {
    let (glyph, color) = match stage.gate_mark {
        GateMark::Open => ("\u{25C6}", cx.theme().success),
        GateMark::Closed => ("\u{25C7}", cx.theme().muted_foreground),
    };
    v_flex()
        .flex_none()
        .items_center()
        .child(div().text_2xl().text_color(color).child(glyph))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(diagram::gate_label(stage.gate)),
        )
        .into_any_element()
}

impl Focusable for WorkflowView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkflowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.panel.read(cx);
        let stages = diagram::diagram(
            panel.workflow(),
            panel.task(),
            panel.threads(),
            panel.files(),
        );
        let finished = diagram::finished(panel.task());
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .py_4()
            .gap_2()
            .child(self.render_diagram(&stages, finished, cx))
            .child(self.render_actions(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_thread_status_has_its_own_wording() {
        let wording = [
            ThreadStatus::Idle,
            ThreadStatus::Queued,
            ThreadStatus::Working,
            ThreadStatus::WaitingForInput,
            ThreadStatus::Done,
            ThreadStatus::Failed("boom".to_string()),
        ]
        .map(|status| status_text(&status));

        assert_eq!(
            wording,
            [
                "Not started",
                "Waiting for a free slot",
                "Working\u{2026}",
                "Waiting for you",
                "Done",
                "Failed",
            ]
        );
    }
}
