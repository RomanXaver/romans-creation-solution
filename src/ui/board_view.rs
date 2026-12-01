use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Rgba, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div, px,
};

use crate::paths;
use crate::provider::{
    self, BoardSetup, Column, Issue, IssueDetail, Label, cache, fill_label_colors,
};
use crate::theme::black_or_white_on;
use crate::ui::{Glow as _, dialogs, error_banner, muted, show_error};

const ISSUES_KEY: &str = "issues";
const PANEL_WIDTH: f32 = 420.;

#[derive(Debug, Clone, PartialEq)]
pub enum BoardEvent {
    StartTask(Issue),
    NewTask,
}

pub struct BoardView {
    repo_path: PathBuf,
    repo: String,
    issues: Vec<Issue>,
    missing_labels: bool,
    loading: bool,
    fetched: bool,
    error: Option<SharedString>,
    selected: Option<u64>,
    detail: Option<IssueDetail>,
    focus_handle: FocusHandle,
    _cache_task: Task<()>,
    refresh_task: Task<()>,
    detail_task: Task<()>,
    labels_task: Task<()>,
}

impl BoardView {
    pub fn new(
        repo_path: PathBuf,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dir = paths::provider_cache_dir(&repo);
        let cached =
            cx.background_spawn(async move { cache::load::<Vec<Issue>>(&dir, ISSUES_KEY) });
        let cache_task = cx.spawn_in(window, async move |this, cx| {
            let issues = cached.await;
            let _ = this.update(cx, |this, cx| {
                if this.fetched {
                    return;
                }
                this.issues = issues.unwrap_or_default();
                cx.notify();
            });
        });
        let mut view = Self {
            repo_path,
            repo,
            issues: Vec::new(),
            missing_labels: false,
            loading: false,
            fetched: false,
            error: None,
            selected: None,
            detail: None,
            focus_handle: cx.focus_handle(),
            _cache_task: cache_task,
            refresh_task: Task::ready(()),
            detail_task: Task::ready(()),
            labels_task: Task::ready(()),
        };
        view.refresh(window, cx);
        view
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let repo = self.repo_path.clone();
        let dir = paths::provider_cache_dir(&self.repo);
        let fetch = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo)?;
            let setup = provider.board_setup()?;
            let issues = provider.issues()?;
            if let Err(err) = cache::save(&dir, ISSUES_KEY, &issues) {
                log::warn!("could not cache the issues: {err:#}");
            }
            anyhow::Ok((setup, issues))
        });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((setup, issues)) => this.install(setup, issues),
                    Err(err) => show_error(
                        &mut this.error,
                        format!("Could not load the board: {err:#}"),
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        });
    }

    fn install(&mut self, setup: BoardSetup, issues: Vec<Issue>) {
        self.fetched = true;
        self.error = None;
        self.missing_labels = matches!(setup, BoardSetup::MissingLabels(_));
        self.issues = issues;
        if self.selected_issue().is_none() {
            self.close_issue();
        }
    }

    fn confirm_create_labels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        dialogs::open_confirm_dialog(
            "Create workflow labels?".into(),
            "This adds the labels for the six board columns to the GitLab project.",
            "Create labels",
            window,
            cx,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| this.create_labels(window, cx));
            },
        );
    }

    fn create_labels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.repo_path.clone();
        let creation =
            cx.background_spawn(async move { provider::for_repo(&repo)?.create_board_labels() });
        self.labels_task = cx.spawn_in(window, async move |this, cx| {
            let result = creation.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.refresh(window, cx),
                Err(err) => show_error(
                    &mut this.error,
                    format!("Could not create the labels: {err:#}"),
                    window,
                    cx,
                ),
            });
        });
    }

    fn selected_issue(&self) -> Option<&Issue> {
        let id = self.selected?;
        self.issues.iter().find(|issue| issue.id == id)
    }

    fn open_issue(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.detail = None;
        cx.notify();
        let repo = self.repo_path.clone();
        let load = cx.background_spawn(async move { provider::for_repo(&repo)?.issue(id) });
        self.detail_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.selected != Some(id) {
                    return;
                }
                match result {
                    Ok(mut detail) => {
                        if let Some(listed) = this.issues.iter().find(|issue| issue.id == id) {
                            detail.issue.labels =
                                fill_label_colors(detail.issue.labels, &listed.labels);
                        }
                        this.detail = Some(detail);
                        cx.notify();
                    }
                    Err(err) => show_error(
                        &mut this.error,
                        format!("Could not load issue #{id}: {err:#}"),
                        window,
                        cx,
                    ),
                }
            });
        });
    }

    fn close_issue(&mut self) {
        self.selected = None;
        self.detail = None;
        self.detail_task = Task::ready(());
    }

    fn render_card(&self, issue: &Issue, cx: &Context<Self>) -> AnyElement {
        let id = issue.id;
        let selected = self.selected == Some(id);
        v_flex()
            .id(("issue-card", id))
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if selected {
                cx.theme().ring
            } else {
                cx.theme().border
            })
            .bg(cx.theme().background)
            .cursor_pointer()
            .hover(|this| this.bg(cx.theme().accent))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("#{id}")),
            )
            .child(div().text_sm().child(issue.title.clone()))
            .children(label_chips(&issue.labels, cx))
            .when(!issue.assignees.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(cx.theme().muted_foreground)
                        .child(issue.assignees.join(", ")),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| this.open_issue(id, window, cx)))
            .into_any_element()
    }

    fn render_column(&self, column: Column, cx: &Context<Self>) -> AnyElement {
        let cards = self
            .issues
            .iter()
            .filter(|issue| issue.column == column)
            .map(|issue| self.render_card(issue, cx))
            .collect::<Vec<_>>();
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded_md()
            .bg(cx.theme().secondary)
            .child(
                h_flex()
                    .flex_none()
                    .h_8()
                    .px_2()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(column.title()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(cards.len().to_string()),
                    ),
            )
            .child(
                v_flex()
                    .id(column.title())
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .pb_2()
                    .gap_2()
                    .overflow_y_scroll()
                    .children(cards),
            )
            .into_any_element()
    }

    fn render_panel(&self, issue: &Issue, cx: &Context<Self>) -> AnyElement {
        let start = issue.clone();
        let detail = self
            .detail
            .as_ref()
            .filter(|detail| detail.issue.id == issue.id);
        let issue = detail.map_or(issue, |detail| &detail.issue);
        let header = v_flex()
            .flex_none()
            .p_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("#{} {}", issue.id, issue.title)),
                    )
                    .child(
                        Button::new("close-issue")
                            .label("Close")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_issue();
                                cx.notify();
                            })),
                    ),
            )
            .when(!issue.assignees.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("Assigned to {}", issue.assignees.join(", "))),
                )
            })
            .children(label_chips(&issue.labels, cx))
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("start-task")
                            .label("Start task")
                            .small()
                            .primary()
                            .glow(cx)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(BoardEvent::StartTask(start.clone()))
                            })),
                    ),
            );
        let description = if issue.body.trim().is_empty() {
            muted("No description", cx)
        } else {
            TextView::markdown(("issue-body", issue.id), issue.body.clone()).into_any_element()
        };
        let extra = match detail {
            None => muted("Loading comments\u{2026}", cx),
            Some(detail) => render_discussion(detail, cx),
        };
        v_flex()
            .flex_none()
            .w(px(PANEL_WIDTH))
            .h_full()
            .border_l_1()
            .border_color(cx.theme().border)
            .child(header)
            .child(
                v_flex()
                    .id("issue-panel-body")
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .gap_3()
                    .overflow_y_scroll()
                    .text_sm()
                    .child(description)
                    .child(extra),
            )
            .into_any_element()
    }
}

fn heading(text: &'static str, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().muted_foreground)
        .child(text)
        .into_any_element()
}

fn label_chips(labels: &[Label], cx: &App) -> Option<AnyElement> {
    let chips: Vec<AnyElement> = labels
        .iter()
        .filter(|label| !label.is_workflow())
        .map(|label| label_chip(label, cx))
        .collect();
    if chips.is_empty() {
        return None;
    }
    Some(
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(chips)
            .into_any_element(),
    )
}

fn label_chip(label: &Label, cx: &App) -> AnyElement {
    let chip = div()
        .px_1p5()
        .py_0p5()
        .rounded(cx.theme().radius)
        .text_xs()
        .child(label.name.clone());
    let Some(color) = label
        .color
        .as_deref()
        .and_then(|color| Rgba::try_from(color).ok())
    else {
        return chip
            .bg(cx.theme().muted)
            .text_color(cx.theme().muted_foreground)
            .into_any_element();
    };
    chip.bg(color)
        .text_color(black_or_white_on(color))
        .into_any_element()
}

fn render_discussion(detail: &IssueDetail, cx: &App) -> AnyElement {
    let linked = detail
        .linked_mrs
        .iter()
        .map(|number| format!("#{number}"))
        .collect::<Vec<_>>()
        .join(", ");
    let comments = detail.comments.iter().enumerate().map(|(ix, comment)| {
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} \u{b7} {}", comment.author, comment.created_at)),
            )
            .child(TextView::markdown(
                ("issue-comment", ix),
                comment.body.clone(),
            ))
    });
    v_flex()
        .gap_3()
        .when(!detail.linked_mrs.is_empty(), |this| {
            this.child(heading("Linked merge requests", cx))
                .child(div().child(linked))
        })
        .child(heading("Comments", cx))
        .when(detail.comments.is_empty(), |this| {
            this.child(muted("No comments", cx))
        })
        .children(comments)
        .into_any_element()
}

impl EventEmitter<BoardEvent> for BoardView {}

impl Focusable for BoardView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BoardView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = h_flex()
            .flex_none()
            .h_10()
            .px_4()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::MEDIUM)
                    .truncate()
                    .child(format!("Board \u{2014} {}", self.repo)),
            )
            .child(
                Button::new("refresh-board")
                    .label("Refresh")
                    .small()
                    .outline()
                    .loading(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .child(
                Button::new("board-new-task")
                    .label("New task")
                    .small()
                    .primary()
                    .glow(cx)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BoardEvent::NewTask))),
            );
        let columns = Column::ALL.map(|column| self.render_column(column, cx));
        let panel = self
            .selected_issue()
            .map(|issue| self.render_panel(issue, cx));
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .child(toolbar)
            .when_some(self.error.clone(), |this, error| {
                this.child(error_banner(error, cx))
            })
            .when(self.missing_labels, |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .px_4()
                        .py_2()
                        .gap_3()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .text_sm()
                        .child(div().flex_1().child("This project has no workflow labels"))
                        .child(
                            Button::new("create-labels")
                                .label("Create labels")
                                .small()
                                .primary()
                                .glow(cx)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_create_labels(window, cx)
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p_2()
                            .gap_2()
                            .children(columns),
                    )
                    .children(panel),
            )
    }
}
