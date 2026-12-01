use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};

use super::panels::label;
use super::{Asking, SAVE_DELAY, StageEvent, StagePanel};
use crate::provider::{DraftComment, ReviewVerdict};
use crate::ui::{Glow as _, muted};

pub(super) struct ReviewInputs {
    drafts: Vec<Entity<TextareaState>>,
    places: Vec<(String, u32)>,
    summary: Entity<TextareaState>,
    save: gpui_kit::Task<()>,
    subscriptions: Vec<Subscription>,
    _summary_subscription: Subscription,
}

impl ReviewInputs {
    pub(super) fn new(summary: String, window: &mut Window, cx: &mut Context<StagePanel>) -> Self {
        let summary = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("Summary (optional)")
                .default_value(summary)
        });
        let summary_subscription = cx.subscribe(&summary, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.schedule_drafts_save(cx);
            }
        });
        Self {
            drafts: Vec::new(),
            places: Vec::new(),
            summary,
            save: gpui_kit::Task::ready(()),
            subscriptions: Vec::new(),
            _summary_subscription: summary_subscription,
        }
    }
}

fn places(drafts: &[DraftComment]) -> Vec<(String, u32)> {
    drafts
        .iter()
        .map(|draft| (draft.path.clone(), draft.line))
        .collect()
}

impl StagePanel {
    fn sync_draft_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let drafts = &self.task.stage_state.review_drafts;
        let places = places(drafts);
        if places == self.review_inputs.places {
            return;
        }
        let inputs: Vec<Entity<TextareaState>> = drafts
            .iter()
            .map(|draft| {
                let body = draft.body.clone();
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(2, 8)
                        .default_value(body)
                })
            })
            .collect();
        let inputs_state = &mut self.review_inputs;
        inputs_state.subscriptions = inputs
            .iter()
            .map(|input| {
                cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_drafts_save(cx);
                    }
                })
            })
            .collect();
        inputs_state.drafts = inputs;
        inputs_state.places = places;
        if matches!(self.asking, Some(Asking::Draft(_))) {
            self.asking = None;
        }
    }

    fn schedule_drafts_save(&mut self, cx: &mut Context<Self>) {
        self.review_inputs.save = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| this.flush_drafts(cx));
        });
    }

    fn flush_drafts(&mut self, cx: &mut Context<Self>) {
        self.review_inputs.save = gpui_kit::Task::ready(());
        let drafts = &mut self.task.stage_state.review_drafts;
        for (index, input) in self.review_inputs.drafts.iter().enumerate() {
            let value = input.read(cx).value().to_string();
            let Some(draft) = drafts.get_mut(index) else {
                continue;
            };
            if draft.body == value {
                continue;
            }
            draft.body = value.clone();
            cx.emit(StageEvent::EditDraft(index, value));
        }
        let summary = self.review_inputs.summary.read(cx).value().to_string();
        if self.task.stage_state.review_summary != summary {
            self.task.stage_state.review_summary = summary.clone();
            cx.emit(StageEvent::EditSummary(summary));
        }
    }

    fn drop_draft(&mut self, index: usize, cx: &mut Context<Self>) {
        self.flush_drafts(cx);
        cx.emit(StageEvent::DropDraft(index));
    }

    fn submit_review(&mut self, verdict: ReviewVerdict, cx: &mut Context<Self>) {
        self.flush_drafts(cx);
        let summary = self.review_inputs.summary.read(cx).value().to_string();
        cx.emit(StageEvent::SubmitReview(verdict, summary));
    }

    pub(super) fn render_review_task(
        &mut self,
        number: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_draft_inputs(window, cx);
        let state = &self.task.stage_state;
        let body = if state.review_posted {
            muted("Review posted", cx)
        } else if let Some(Err(error)) = &self.files.findings {
            muted(format!("Could not read the review file: {error}"), cx)
        } else if self.files.findings.is_none() && state.review_drafts.is_empty() {
            muted("Waiting for the review\u{2026}", cx)
        } else {
            self.render_drafts(window, cx)
        };
        v_flex()
            .size_full()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(format!("Review of !{number}")),
            )
            .child(
                v_flex()
                    .id("review-body")
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_drafts(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let drafts = &self.task.stage_state.review_drafts;
        let verdict = |id: &'static str, text: &'static str, verdict: ReviewVerdict| {
            Button::new(id)
                .label(text)
                .small()
                .on_click(cx.listener(move |this, _, _, cx| this.submit_review(verdict, cx)))
        };
        let summary = &self.review_inputs.summary;
        v_flex()
            .gap_2()
            .when(drafts.is_empty(), |this| {
                this.child(muted("No comments to post", cx))
            })
            .children(
                drafts
                    .iter()
                    .zip(&self.review_inputs.drafts)
                    .enumerate()
                    .map(|(index, (draft, input))| {
                        self.render_draft(index, draft, input, window, cx)
                    }),
            )
            .child(label("Summary", cx))
            .child(Textarea::new(summary).focus_glow(&summary.focus_handle(cx), window, cx))
            .child(
                verdict("review-approve", "Approve", ReviewVerdict::Approve)
                    .primary()
                    .glow(cx),
            )
            .child(
                verdict(
                    "review-request-changes",
                    "Request changes",
                    ReviewVerdict::RequestChanges,
                )
                .outline(),
            )
            .child(verdict("review-comment", "Comment", ReviewVerdict::Comment).outline())
            .into_any_element()
    }

    fn render_draft(
        &self,
        index: usize,
        draft: &DraftComment,
        input: &Entity<TextareaState>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let asking = self.asking == Some(Asking::Draft(index));
        v_flex()
            .gap_1()
            .p_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                div()
                    .truncate()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{}:{}", draft.path, draft.line)),
            )
            .child(Textarea::new(input).focus_glow(&input.focus_handle(cx), window, cx))
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(("draft-ask", index))
                            .label("Ask")
                            .xsmall()
                            .outline()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask(Asking::Draft(index), window, cx)
                            })),
                    )
                    .child(
                        Button::new(("draft-drop", index))
                            .label("Drop")
                            .xsmall()
                            .ghost()
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.drop_draft(index, cx)),
                            ),
                    ),
            )
            .when(asking, |this| {
                this.child(self.render_ask_row(("draft-send", index), window, cx))
            })
            .into_any_element()
    }
}
