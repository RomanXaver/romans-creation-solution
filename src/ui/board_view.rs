use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, h_flex, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, Rgba,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
};

use crate::paths;
use crate::provider::{self, Board, Issue, IssueDetail, Label, cache, fill_label_colors};
use crate::theme::black_or_white_on;
use crate::ui::comment_box::{self, COMMENT_PLACEHOLDER, CommentBox, CommentBoxEvent};
use crate::ui::panes::{self, Pane};
use crate::ui::{error_banner, muted, show_error};

const BOARD_KEY: &str = "board";

#[derive(Debug, Clone, PartialEq)]
pub enum BoardEvent {
    StartTask(Issue),
    NewTask,
    Move {
        issue: Issue,
        to: String,
        columns: Vec<String>,
    },
}

pub struct BoardView {
    repo_path: PathBuf,
    repo: String,
    board: Board,
    loading: bool,
    fetched: bool,
    error: Option<SharedString>,
    selected: Option<u64>,
    detail: Option<IssueDetail>,
    comment_box: Entity<CommentBox>,
    focus_handle: FocusHandle,
    _cache_task: Task<()>,
    refresh_task: Task<()>,
    detail_task: Task<()>,
    comment_task: Task<()>,
    _comment_subscription: Subscription,
}

impl BoardView {
    pub fn new(
        repo_path: PathBuf,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dir = paths::provider_cache_dir(&repo);
        let cached = cx.background_spawn(async move { cache::load::<Board>(&dir, BOARD_KEY) });
        let cache_task = cx.spawn_in(window, async move |this, cx| {
            let board = cached.await;
            let _ = this.update(cx, |this, cx| {
                if this.fetched {
                    return;
                }
                this.board = board.unwrap_or_default();
                cx.notify();
            });
        });
        let comment_box = cx.new(|cx| CommentBox::new(COMMENT_PLACEHOLDER, window, cx));
        let comment_subscription =
            cx.subscribe_in(&comment_box, window, |this, _, event, window, cx| {
                let CommentBoxEvent::Submit(body) = event;
                this.post_comment(body.clone(), window, cx);
            });
        let mut view = Self {
            repo_path,
            repo,
            board: Board::default(),
            loading: false,
            fetched: false,
            error: None,
            selected: None,
            detail: None,
            comment_box,
            focus_handle: cx.focus_handle(),
            _cache_task: cache_task,
            refresh_task: Task::ready(()),
            detail_task: Task::ready(()),
            comment_task: Task::ready(()),
            _comment_subscription: comment_subscription,
        };
        view.refresh(window, cx);
        view
    }

    pub fn place(&mut self, id: u64, column: &str, cx: &mut Context<Self>) {
        let Some(issue) = self.board.issues.iter_mut().find(|issue| issue.id == id) else {
            return;
        };
        issue.column = column.to_string();
        cx.notify();
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let repo = self.repo_path.clone();
        let dir = paths::provider_cache_dir(&self.repo);
        let fetch = cx.background_spawn(async move {
            let board = provider::for_repo(&repo)?.board()?;
            if let Err(err) = cache::save(&dir, BOARD_KEY, &board) {
                log::warn!("could not cache the board: {err:#}");
            }
            anyhow::Ok(board)
        });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(board) => this.install(board),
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

    fn install(&mut self, board: Board) {
        self.fetched = true;
        self.error = None;
        self.board = board;
        if self.selected_issue().is_none() {
            self.close_issue();
        }
    }

    fn selected_issue(&self) -> Option<&Issue> {
        let id = self.selected?;
        self.board.issues.iter().find(|issue| issue.id == id)
    }

    fn open_issue(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected != Some(id) {
            self.comment_box
                .update(cx, |comment_box, cx| comment_box.clear(window, cx));
        }
        self.selected = Some(id);
        self.detail = None;
        cx.notify();
        self.load_detail(id, window, cx);
    }

    fn load_detail(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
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
                        if let Some(listed) = this.board.issues.iter().find(|issue| issue.id == id)
                        {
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

    fn post_comment(&mut self, body: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected else {
            return;
        };
        let repo = self.repo_path.clone();
        self.comment_task = comment_box::post_comment(
            self.comment_box.clone(),
            move || provider::for_repo(&repo)?.comment_on_issue(id, &body),
            move |this: &mut Self, result, window, cx| match result {
                Ok(()) => {
                    if this.selected == Some(id) {
                        this.comment_box
                            .update(cx, |comment_box, cx| comment_box.clear(window, cx));
                        this.load_detail(id, window, cx);
                    }
                }
                Err(err) => show_error(
                    &mut this.error,
                    format!("Could not comment on issue #{id}: {err:#}"),
                    window,
                    cx,
                ),
            },
            window,
            cx,
        );
    }

    fn close_issue(&mut self) {
        self.selected = None;
        self.detail = None;
        self.detail_task = Task::ready(());
    }

    fn render_card(&self, issue: &Issue, cx: &Context<Self>) -> AnyElement {
        let id = issue.id;
        let selected = self.selected == Some(id);
        ListItem::new(("issue-card", id))
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .selected(selected)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("#{id}")),
                    )
                    .child(div().text_sm().underline().child(issue.title.clone()))
                    .children(label_chips(issue, cx))
                    .when(!issue.assignees.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(cx.theme().muted_foreground)
                                .child(issue.assignees.join(", ")),
                        )
                    }),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.open_issue(id, window, cx)))
            .on_drag(DraggedIssue(issue.clone()), |drag, _, _, cx| {
                cx.new(|_| drag.clone())
            })
            .into_any_element()
    }

    fn render_column(&self, index: usize, column: &str, cx: &Context<Self>) -> AnyElement {
        let cards = self
            .board
            .issues
            .iter()
            .filter(|issue| issue.column == column)
            .map(|issue| self.render_card(issue, cx))
            .collect::<Vec<_>>();
        let to = column.to_string();
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded(cx.theme().radius)
            .bg(cx.theme().secondary)
            .drag_over::<DraggedIssue>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(move |this, dragged: &DraggedIssue, _, cx| {
                cx.emit(BoardEvent::Move {
                    issue: dragged.0.clone(),
                    to: to.clone(),
                    columns: this.board.columns.clone(),
                })
            }))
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
                            .child(column.to_string()),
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
                    .id(("board-column", index))
                    .flex_1()
                    .min_h_0()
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
            .children(label_chips(issue, cx))
            .when(provider::can_start_task(&issue.column), |this| {
                this.child(
                    h_flex()
                        .pt_2()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(
                            Button::new("start-task")
                                .label("Start task")
                                .small()
                                .primary()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(BoardEvent::StartTask(start.clone()))
                                })),
                        ),
                )
            });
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
            .size_full()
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
                    .child(extra)
                    .child(self.comment_box.clone()),
            )
            .into_any_element()
    }
}

#[derive(Clone)]
struct DraggedIssue(Issue);

impl Render for DraggedIssue {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w_64()
            .px_3()
            .py_1()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_sm()
            .truncate()
            .child(format!("#{} {}", self.0.id, self.0.title))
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

fn shown_labels(issue: &Issue) -> impl Iterator<Item = &Label> {
    issue
        .labels
        .iter()
        .filter(|label| label.name != issue.column)
}

fn label_chips(issue: &Issue, cx: &App) -> Option<AnyElement> {
    let chips: Vec<AnyElement> = shown_labels(issue)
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
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BoardEvent::NewTask))),
            );
        let columns: Vec<AnyElement> = self
            .board
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| self.render_column(index, column, cx))
            .collect();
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
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("board-layout")
                        .on_resize(panes::save_on_resize(Pane::BoardPanel, 1))
                        .child(
                            resizable_panel()
                                .child(h_flex().size_full().p_2().gap_2().children(columns)),
                        )
                        .child(
                            panes::saved_panel(Pane::BoardPanel, cx)
                                .visible(panel.is_some())
                                .children(panel),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str) -> Label {
        Label {
            name: name.to_string(),
            color: None,
        }
    }

    #[test]
    fn only_the_label_named_exactly_like_the_issue_column_is_hidden() {
        let issue = Issue {
            id: 1,
            title: "Add cart".to_string(),
            body: String::new(),
            column: "Doing".to_string(),
            assignees: Vec::new(),
            labels: vec![label("bug"), label("Doing"), label("doing"), label("web")],
            url: String::new(),
        };

        let names: Vec<&str> = shown_labels(&issue)
            .map(|label| label.name.as_str())
            .collect();

        assert_eq!(names, ["bug", "doing", "web"]);
    }
}
