use std::collections::HashMap;
use std::path::PathBuf;

use gpui_kit::component::button::Button;
use gpui_kit::component::diff::{DiffLinePosition, DiffSide as PaneSide};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, h_resizable,
    resizable_panel, resize_handle, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Axis, Context, Div, DragMoveEvent, ElementId, Empty,
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, px, relative,
};

use crate::paths;
use crate::provider::{
    self, Comment, DiffSide, DraftComment, MergeRequest, Pipeline, Provider, ReviewThread, cache,
};
use crate::ui::comment_box::{self, COMMENT_PLACEHOLDER, CommentBox, CommentBoxEvent};
use crate::ui::diff_pane::{DiffNote, DiffPane, DiffPaneEvent};
use crate::ui::panes::{self, Pane};
use crate::ui::{error_banner, show_error, task_view};

const CACHE_KEY: &str = "merge-requests-open";
const LIST_TITLE: &str = "Open";
const CONVERSATION_HEIGHT: f32 = 300.;
const DETAIL_TOP_SHARE: f32 = 0.5;
const REPLY_PLACEHOLDER: &str = "Reply (Markdown, Cmd+Enter to post)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStep {
    MarkReady,
    Merge,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MrEvent {
    FixComments {
        mr: MergeRequest,
        prompt: String,
    },
    Merged {
        merged: Vec<MergeRequest>,
        open: Vec<MergeRequest>,
    },
    Review(MergeRequest),
    ResolveConflicts(MergeRequest),
    MarkedReady(MergeRequest),
}

pub struct MergeRequestsView {
    repo_path: PathBuf,
    repo: String,
    open: Vec<MergeRequest>,
    selected: Option<u64>,
    loading: bool,
    fetched: bool,
    marking_ready: Option<u64>,
    fixing: Option<u64>,
    merging: Option<u64>,
    error: Option<SharedString>,
    diff: Entity<DiffPane>,
    conversation: Vec<Comment>,
    conversation_box: Entity<CommentBox>,
    line_box: Entity<CommentBox>,
    line_draft: Option<DiffLinePosition>,
    reply_boxes: HashMap<SharedString, (Entity<CommentBox>, Subscription)>,
    focus_handle: FocusHandle,
    _cache_task: Task<()>,
    refresh_task: Task<()>,
    detail_task: Task<()>,
    fix_task: Task<()>,
    ready_task: Task<()>,
    merge_task: Task<()>,
    comments_task: Task<()>,
    description_drag: Option<Pixels>,
    _subscriptions: Vec<Subscription>,
}

fn pipeline_label(pipeline: Pipeline) -> Option<&'static str> {
    match pipeline {
        Pipeline::None => None,
        Pipeline::Pending => Some("pipeline pending"),
        Pipeline::Running => Some("pipeline running"),
        Pipeline::Passed => Some("pipeline passed"),
        Pipeline::Failed => Some("pipeline failed"),
        Pipeline::Canceled => Some("pipeline canceled"),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn mr_summary(mr: &MergeRequest) -> String {
    let mut parts = vec![format!("#{}", mr.number), mr.author.clone()];
    parts.extend(pipeline_label(mr.pipeline).map(str::to_string));
    if mr.has_conflicts {
        parts.push("conflicts".to_string());
    }
    parts.push(format!("{} unresolved", mr.unresolved_threads));
    parts.push(plural(mr.approved_by.len(), "approval", "approvals"));
    parts.join(" \u{b7} ")
}

fn can_resolve_conflicts(mr: &MergeRequest) -> bool {
    mr.has_conflicts && !mr.from_fork
}

pub fn merge_blocked(mr: &MergeRequest) -> bool {
    mr.has_conflicts || mr.pipeline == Pipeline::Failed
}

pub fn merge_steps(mr: &MergeRequest) -> Vec<MergeStep> {
    if mr.draft {
        return vec![MergeStep::MarkReady, MergeStep::Merge];
    }
    vec![MergeStep::Merge]
}

struct MergeFailure {
    marked_ready: bool,
    error: anyhow::Error,
}

fn run_merge_steps(
    provider: &dyn Provider,
    number: u64,
    steps: &[MergeStep],
) -> Result<(), MergeFailure> {
    let mut marked_ready = false;
    for step in steps {
        let done = match step {
            MergeStep::MarkReady => provider.mark_ready(number),
            MergeStep::Merge => provider.merge(number),
        };
        done.map_err(|error| MergeFailure {
            marked_ready,
            error,
        })?;
        marked_ready |= *step == MergeStep::MarkReady;
    }
    Ok(())
}

fn merge_error(number: u64, failure: &MergeFailure) -> String {
    let error = &failure.error;
    if failure.marked_ready {
        return format!("#{number} was marked ready, but the merge failed: {error:#}");
    }
    format!("Could not merge #{number}: {error:#}")
}

fn pane_side(side: DiffSide) -> PaneSide {
    match side {
        DiffSide::Old => PaneSide::Original,
        DiffSide::New => PaneSide::Modified,
    }
}

fn thread_note(thread: &ReviewThread) -> Option<DiffNote> {
    let (path, line) = (thread.path.as_ref()?, thread.line?);
    let (first, replies) = thread.comments.split_first()?;
    let title = if thread.resolved {
        format!("{} \u{b7} resolved", first.author)
    } else {
        first.author.clone()
    };
    let body = std::iter::once(first.body.clone())
        .chain(
            replies
                .iter()
                .map(|reply| format!("{}: {}", reply.author, reply.body)),
        )
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(DiffNote {
        id: thread.id.clone().into(),
        position: DiffLinePosition::new(path.clone(), pane_side(thread.side), line as usize),
        title: title.into(),
        body: body.into(),
    })
}

fn thread_notes(threads: &[ReviewThread]) -> Vec<DiffNote> {
    threads.iter().filter_map(thread_note).collect()
}

fn load_comments(
    provider: &dyn Provider,
    number: u64,
) -> anyhow::Result<(Vec<ReviewThread>, Vec<Comment>)> {
    Ok((provider.threads(number)?, provider.conversation(number)?))
}

pub(crate) fn line_comment_draft(position: &DiffLinePosition, body: &str) -> DraftComment {
    DraftComment {
        path: position.path().to_string(),
        line: position.line() as u32,
        old_line: None,
        side: match position.side() {
            PaneSide::Original => DiffSide::Old,
            PaneSide::Modified => DiffSide::New,
        },
        body: body.to_string(),
    }
}

impl MergeRequestsView {
    pub fn new(
        repo_path: PathBuf,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dir = paths::provider_cache_dir(&repo);
        let cached =
            cx.background_spawn(async move { cache::load::<Vec<MergeRequest>>(&dir, CACHE_KEY) });
        let cache_task = cx.spawn_in(window, async move |this, cx| {
            let open = cached.await;
            let _ = this.update(cx, |this, cx| {
                if this.fetched {
                    return;
                }
                this.open = open.unwrap_or_default();
                cx.notify();
            });
        });
        let diff = cx.new(DiffPane::new);
        let conversation_box = cx.new(|cx| CommentBox::new(COMMENT_PLACEHOLDER, window, cx));
        let line_box = cx.new(|cx| CommentBox::new(COMMENT_PLACEHOLDER, window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&diff, window, |this, _, event, window, cx| {
                if let DiffPaneEvent::LineClicked(position) = event {
                    this.toggle_line_draft(position.clone(), window, cx);
                }
            }),
            cx.subscribe_in(&conversation_box, window, |this, _, event, window, cx| {
                let CommentBoxEvent::Submit(body) = event;
                this.post_conversation_comment(body.clone(), window, cx);
            }),
            cx.subscribe_in(&line_box, window, |this, _, event, window, cx| {
                let CommentBoxEvent::Submit(body) = event;
                this.post_line_comment(body.clone(), window, cx);
            }),
        ];
        let mut view = Self {
            repo_path,
            repo,
            open: Vec::new(),
            selected: None,
            loading: false,
            fetched: false,
            marking_ready: None,
            fixing: None,
            merging: None,
            error: None,
            diff,
            conversation: Vec::new(),
            conversation_box,
            line_box,
            line_draft: None,
            reply_boxes: HashMap::new(),
            focus_handle: cx.focus_handle(),
            _cache_task: cache_task,
            refresh_task: Task::ready(()),
            detail_task: Task::ready(()),
            fix_task: Task::ready(()),
            ready_task: Task::ready(()),
            merge_task: Task::ready(()),
            comments_task: Task::ready(()),
            description_drag: None,
            _subscriptions: subscriptions,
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
            let open = provider.merge_requests()?;
            let merged = provider.recently_merged()?;
            if let Err(err) = cache::save(&dir, CACHE_KEY, &open) {
                log::warn!("could not cache merge requests: {err:#}");
            }
            anyhow::Ok((open, merged))
        });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((open, merged)) => {
                        this.install(open.clone(), cx);
                        cx.emit(MrEvent::Merged { merged, open });
                    }
                    Err(err) => show_error(
                        &mut this.error,
                        format!("Could not load merge requests: {err:#}"),
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        });
    }

    fn install(&mut self, open: Vec<MergeRequest>, cx: &mut Context<Self>) {
        self.fetched = true;
        self.error = None;
        self.open = open;
        if self.selected_mr().is_none() {
            self.selected = None;
            self.detail_task = Task::ready(());
            self.diff.update(cx, |diff, cx| diff.clear(cx));
        }
    }

    fn find(&self, number: u64) -> Option<&MergeRequest> {
        self.open.iter().find(|mr| mr.number == number)
    }

    fn selected_mr(&self) -> Option<&MergeRequest> {
        self.find(self.selected?)
    }

    fn select(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == Some(number) {
            return;
        }
        self.selected = Some(number);
        self.reset_comments(window, cx);
        self.diff.update(cx, |diff, cx| diff.clear(cx));
        cx.notify();
        let repo = self.repo_path.clone();
        let load = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo)?;
            let patch = provider.diff(number)?;
            anyhow::Ok((patch, load_comments(&*provider, number)?))
        });
        self.detail_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((patch, (threads, conversation))) => {
                    this.diff.update(cx, |diff, cx| diff.set_patch(&patch, cx));
                    this.install_comments(&threads, conversation, window, cx);
                }
                Err(err) => {
                    this.selected = None;
                    show_error(
                        &mut this.error,
                        format!("Could not load merge request #{number}: {err:#}"),
                        window,
                        cx,
                    );
                }
            });
        });
    }

    fn reset_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.conversation.clear();
        self.line_draft = None;
        self.reply_boxes.clear();
        for comment_box in [&self.conversation_box, &self.line_box] {
            comment_box.update(cx, |comment_box, cx| comment_box.clear(window, cx));
        }
        self.diff.update(cx, |diff, cx| {
            diff.set_notes(Vec::new(), cx);
            diff.set_note_footers(HashMap::new(), cx);
            diff.set_draft_box(None, cx);
        });
    }

    fn install_comments(
        &mut self,
        threads: &[ReviewThread],
        conversation: Vec<Comment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conversation = conversation;
        let notes = thread_notes(threads);
        let mut previous = std::mem::take(&mut self.reply_boxes);
        for note in &notes {
            let reply = previous
                .remove(&note.id)
                .unwrap_or_else(|| self.reply_box(note.id.clone(), window, cx));
            self.reply_boxes.insert(note.id.clone(), reply);
        }
        let footers = self
            .reply_boxes
            .iter()
            .map(|(id, (reply, _))| (id.clone(), AnyView::from(reply.clone())))
            .collect();
        self.diff.update(cx, |diff, cx| {
            diff.set_notes(notes, cx);
            diff.set_note_footers(footers, cx);
        });
        cx.notify();
    }

    fn reply_box(
        &mut self,
        thread_id: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<CommentBox>, Subscription) {
        let reply = cx.new(|cx| CommentBox::new(REPLY_PLACEHOLDER, window, cx));
        let subscription =
            cx.subscribe_in(&reply, window, move |this, reply, event, window, cx| {
                let CommentBoxEvent::Submit(body) = event;
                let (thread_id, body) = (thread_id.to_string(), body.clone());
                this.post_comment(
                    reply.clone(),
                    move |provider, number| provider.reply_to_thread(number, &thread_id, &body),
                    window,
                    cx,
                );
            });
        (reply, subscription)
    }

    fn reload_comments(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.repo_path.clone();
        let load =
            cx.background_spawn(async move { load_comments(&*provider::for_repo(&repo)?, number) });
        self.comments_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.selected != Some(number) {
                    return;
                }
                match result {
                    Ok((threads, conversation)) => {
                        this.install_comments(&threads, conversation, window, cx)
                    }
                    Err(err) => show_error(
                        &mut this.error,
                        format!("Could not load the comments of #{number}: {err:#}"),
                        window,
                        cx,
                    ),
                }
            });
        });
    }

    fn toggle_line_draft(
        &mut self,
        position: DiffLinePosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.is_none() {
            return;
        }
        self.line_draft = if self.line_draft.as_ref() == Some(&position) {
            None
        } else {
            Some(position)
        };
        let view = AnyView::from(self.line_box.clone());
        let draft = self.line_draft.clone().map(|position| (position, view));
        self.diff
            .update(cx, |diff, cx| diff.set_draft_box(draft, cx));
        if self.line_draft.is_some() {
            self.line_box
                .update(cx, |line_box, cx| line_box.focus(window, cx));
        }
    }

    fn post_conversation_comment(
        &mut self,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.post_comment(
            self.conversation_box.clone(),
            move |provider, number| provider.comment_on_merge_request(number, &body),
            window,
            cx,
        );
    }

    fn post_line_comment(&mut self, body: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(position) = self.line_draft.clone() else {
            return;
        };
        self.post_comment(
            self.line_box.clone(),
            move |provider, number| {
                let diff = provider.diff(number)?;
                let mut drafts = [line_comment_draft(&position, &body)];
                provider::fill_context_lines(&diff, &mut drafts);
                provider.comment_on_line(number, &drafts[0])
            },
            window,
            cx,
        );
    }

    fn post_comment(
        &mut self,
        comment_box: Entity<CommentBox>,
        post: impl FnOnce(&dyn Provider, u64) -> anyhow::Result<()> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.selected else {
            return;
        };
        let repo = self.repo_path.clone();
        let posted_box = comment_box.clone();
        comment_box::post_comment(
            comment_box,
            move || post(&*provider::for_repo(&repo)?, number),
            move |this: &mut Self, result, window, cx| match result {
                Ok(()) => {
                    if this.selected != Some(number) {
                        return;
                    }
                    posted_box.update(cx, |comment_box, cx| comment_box.clear(window, cx));
                    if posted_box == this.line_box {
                        this.line_draft = None;
                        this.diff
                            .update(cx, |diff, cx| diff.set_draft_box(None, cx));
                    }
                    this.reload_comments(number, window, cx);
                }
                Err(err) => show_error(
                    &mut this.error,
                    format!("Could not post the comment on #{number}: {err:#}"),
                    window,
                    cx,
                ),
            },
            window,
            cx,
        )
        .detach();
    }

    fn fix_comments(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mr) = self.find(number).cloned() else {
            return;
        };
        self.fixing = Some(number);
        cx.notify();
        let repo = self.repo_path.clone();
        let load =
            cx.background_spawn(async move { provider::for_repo(&repo)?.comments_to_fix(number) });
        self.fix_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.fixing = None;
                cx.notify();
                let (threads, conversation) = match result {
                    Ok(comments) => comments,
                    Err(err) => {
                        show_error(
                            &mut this.error,
                            format!("Could not load the comments of #{number}: {err:#}"),
                            window,
                            cx,
                        );
                        return;
                    }
                };
                let Some(prompt) = provider::fix_comments_prompt(&mr, &threads, &conversation)
                else {
                    window.push_notification(
                        Notification::info(format!("#{number} has no comments")),
                        cx,
                    );
                    return;
                };
                cx.emit(MrEvent::FixComments { mr, prompt });
            });
        });
    }

    fn mark_ready(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mr) = self.find(number).cloned() else {
            return;
        };
        self.marking_ready = Some(number);
        cx.notify();
        let repo = self.repo_path.clone();
        let update =
            cx.background_spawn(async move { provider::for_repo(&repo)?.mark_ready(number) });
        self.ready_task = cx.spawn_in(window, async move |this, cx| {
            let result = update.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.marking_ready = None;
                match result {
                    Ok(()) => {
                        window.push_notification(
                            Notification::success(format!("#{number} is ready for review")),
                            cx,
                        );
                        this.refresh(window, cx);
                        cx.emit(MrEvent::MarkedReady(mr));
                    }
                    Err(err) => show_error(
                        &mut this.error,
                        format!("Could not mark #{number} as ready: {err:#}"),
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        });
    }

    fn merge(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mr) = self.find(number) else {
            return;
        };
        let steps = merge_steps(mr);
        self.merging = Some(number);
        cx.notify();
        let repo = self.repo_path.clone();
        let merge = cx.background_spawn(async move {
            let provider = provider::for_repo(&repo).map_err(|error| MergeFailure {
                marked_ready: false,
                error,
            })?;
            run_merge_steps(provider.as_ref(), number, &steps)
        });
        self.merge_task = cx.spawn_in(window, async move |this, cx| {
            let result = merge.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.merging = None;
                match result {
                    Ok(()) => {
                        window.push_notification(
                            Notification::success(format!("#{number} merged")),
                            cx,
                        );
                        this.refresh(window, cx);
                    }
                    Err(failure) => {
                        show_error(&mut this.error, merge_error(number, &failure), window, cx);
                        this.refresh(window, cx);
                    }
                }
                cx.notify();
            });
        });
    }

    fn render_row(&self, ix: usize, mr: &MergeRequest, cx: &Context<Self>) -> AnyElement {
        let number = mr.number;
        ListItem::new((LIST_TITLE, ix))
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .selected(self.selected == Some(number))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .when(mr.draft, |this| {
                                this.child(Tag::secondary().small().child("Draft"))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .underline()
                                    .child(mr.title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(cx.theme().muted_foreground)
                            .child(mr_summary(mr)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(self.review_button(("review", number), mr, cx))
                            .child(self.fix_button(("fix", number), number, cx))
                            .when(can_resolve_conflicts(mr), |this| {
                                this.child(self.resolve_button(("resolve", number), mr, cx))
                            })
                            .when(mr.draft, |this| {
                                this.child(self.ready_button(("ready", number), number, cx))
                            })
                            .child(self.merge_button(("merge", number), mr, cx)),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.select(number, window, cx)))
            .into_any_element()
    }

    fn render_list(&self, cx: &Context<Self>) -> AnyElement {
        let rows = self
            .open
            .iter()
            .enumerate()
            .map(|(ix, mr)| self.render_row(ix, mr, cx))
            .collect::<Vec<_>>();
        v_flex()
            .flex_1()
            .min_h_0()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .flex_none()
                    .h_8()
                    .px_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_sm()
                    .child(div().font_weight(FontWeight::MEDIUM).child(LIST_TITLE))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.open.len().to_string()),
                    ),
            )
            .child(
                div()
                    .id(LIST_TITLE)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows),
            )
            .into_any_element()
    }

    fn review_button(
        &self,
        id: impl Into<ElementId>,
        mr: &MergeRequest,
        cx: &Context<Self>,
    ) -> Button {
        let mr = mr.clone();
        Button::new(id)
            .label("Review")
            .small()
            .outline()
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(MrEvent::Review(mr.clone()))))
    }

    fn resolve_button(
        &self,
        id: impl Into<ElementId>,
        mr: &MergeRequest,
        cx: &Context<Self>,
    ) -> Button {
        let mr = mr.clone();
        Button::new(id)
            .label("Resolve conflicts")
            .small()
            .outline()
            .on_click(
                cx.listener(move |_, _, _, cx| cx.emit(MrEvent::ResolveConflicts(mr.clone()))),
            )
    }

    fn fix_button(&self, id: impl Into<ElementId>, number: u64, cx: &Context<Self>) -> Button {
        Button::new(id)
            .label("Fix comments")
            .small()
            .outline()
            .loading(self.fixing == Some(number))
            .on_click(cx.listener(move |this, _, window, cx| this.fix_comments(number, window, cx)))
    }

    fn ready_button(&self, id: impl Into<ElementId>, number: u64, cx: &Context<Self>) -> Button {
        Button::new(id)
            .label("Mark ready")
            .small()
            .outline()
            .loading(self.marking_ready == Some(number))
            .on_click(cx.listener(move |this, _, window, cx| this.mark_ready(number, window, cx)))
    }

    fn merge_button(
        &self,
        id: impl Into<ElementId>,
        mr: &MergeRequest,
        cx: &Context<Self>,
    ) -> Button {
        let number = mr.number;
        Button::new(id)
            .label("Merge")
            .small()
            .outline()
            .disabled(merge_blocked(mr))
            .loading(self.merging == Some(number))
            .on_click(cx.listener(move |this, _, window, cx| this.merge(number, window, cx)))
    }

    fn render_detail(&self, cx: &Context<Self>) -> AnyElement {
        let Some(mr) = self.selected_mr() else {
            return task_view::placeholder("Select a merge request", cx);
        };
        let details = v_flex()
            .px_3()
            .pt_1()
            .pb_3()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .when(mr.draft, |this| {
                        this.child(Tag::secondary().small().child("Draft"))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(mr.title.clone()),
                    )
                    .when(mr.draft, |this| {
                        this.child(self.ready_button("ready-selected", mr.number, cx))
                    })
                    .when(can_resolve_conflicts(mr), |this| {
                        this.child(self.resolve_button("resolve-selected", mr, cx))
                    })
                    .child(self.merge_button("merge-selected", mr, cx))
                    .child(self.fix_button("fix-selected", mr.number, cx))
                    .child(self.review_button("review-selected", mr, cx)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "{} \u{b7} {} \u{2192} {}",
                        mr_summary(mr),
                        mr.source_branch,
                        mr.target_branch
                    )),
            );
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_none()
                    .max_h(relative(DETAIL_TOP_SHARE))
                    .overflow_hidden()
                    .child(
                        section("Details", cx)
                            .border_t_0()
                            .debug_selector(|| "mr-details".into())
                            .child(details),
                    )
                    .when(!mr.body.trim().is_empty(), |this| {
                        this.child(
                            shrinking_section("Description", cx)
                                .child(self.render_description(mr, cx)),
                        )
                    })
                    .child(self.render_conversation(mr.number, cx)),
            )
            .child(
                section("Changes", cx)
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_h_0().child(self.diff.clone())),
            )
            .into_any_element()
    }

    fn render_description(&self, mr: &MergeRequest, cx: &Context<Self>) -> AnyElement {
        let height = self
            .description_drag
            .unwrap_or_else(|| panes::size(Pane::MrDescription, cx));
        let description = div()
            .id("mr-description")
            .debug_selector(|| "mr-description".into())
            .min_h_0()
            .max_h(height)
            .overflow_y_scroll()
            .px_3()
            .pt_1()
            .pb_3()
            .text_sm()
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<ResizeDescription>, _, cx| {
                    let range = Pane::MrDescription.size_range();
                    let height = (event.event.position.y - event.bounds.top())
                        .as_f32()
                        .clamp(range.start, range.end);
                    this.description_drag = Some(px(height));
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.save_description_height(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.save_description_height(cx)),
            )
            .child(TextView::markdown(("mr-body", mr.number), mr.body.clone()));
        let bottom_edge = div().relative().h_0().child(
            resize_handle("mr-description-edge", Axis::Vertical).on_drag(
                ResizeDescription,
                |drag, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| drag.clone())
                },
            ),
        );
        v_flex()
            .min_h_0()
            .child(description)
            .child(bottom_edge)
            .into_any_element()
    }

    fn save_description_height(&mut self, cx: &mut Context<Self>) {
        let Some(height) = self.description_drag.take() else {
            return;
        };
        panes::set_size(Pane::MrDescription, height, cx);
        cx.notify();
    }

    fn render_conversation(&self, number: u64, cx: &Context<Self>) -> AnyElement {
        let comments = self.conversation.iter().enumerate().map(|(ix, comment)| {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("{} \u{b7} {}", comment.author, comment.created_at)),
                )
                .child(TextView::markdown(
                    ElementId::NamedInteger(format!("mr-comment-{number}").into(), ix as u64),
                    comment.body.clone(),
                ))
        });
        shrinking_section("Conversation", cx)
            .child(
                v_flex()
                    .id("mr-conversation")
                    .min_h_0()
                    .max_h(px(CONVERSATION_HEIGHT))
                    .overflow_y_scroll()
                    .px_3()
                    .pt_1()
                    .pb_3()
                    .gap_3()
                    .text_sm()
                    .children(comments)
                    .child(self.conversation_box.clone()),
            )
            .into_any_element()
    }
}

#[derive(Clone)]
struct ResizeDescription;

impl Render for ResizeDescription {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

fn section(title: &'static str, cx: &App) -> Div {
    v_flex()
        .flex_none()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .px_3()
                .pt_2()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(title),
        )
}

fn shrinking_section(title: &'static str, cx: &App) -> Div {
    section(title, cx).flex_shrink(1.).min_h_0()
}

impl EventEmitter<MrEvent> for MergeRequestsView {}

impl Focusable for MergeRequestsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MergeRequestsView {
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
                    .child(format!("Merge requests \u{2014} {}", self.repo)),
            )
            .child(
                Button::new("refresh-merge-requests")
                    .label("Refresh")
                    .small()
                    .outline()
                    .loading(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            );
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .child(toolbar)
            .when_some(self.error.clone(), |this, error| {
                this.child(error_banner(error, cx))
            })
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("mr-layout")
                        .on_resize(panes::save_on_resize(Pane::MrList, 0))
                        .child(
                            panes::saved_panel(Pane::MrList, cx)
                                .child(v_flex().size_full().child(self.render_list(cx))),
                        )
                        .child(
                            resizable_panel()
                                .child(div().size_full().child(self.render_detail(cx))),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Comment, DraftComment, MrState};

    fn comment(author: &str, body: &str) -> Comment {
        Comment {
            author: author.to_string(),
            body: body.to_string(),
            created_at: String::new(),
        }
    }

    fn thread(path: Option<&str>, line: Option<u32>, comments: Vec<Comment>) -> ReviewThread {
        ReviewThread {
            id: "t1".to_string(),
            path: path.map(str::to_string),
            line,
            side: DiffSide::Old,
            resolved: false,
            comments,
        }
    }

    fn merge_request() -> MergeRequest {
        MergeRequest {
            number: 12,
            title: "Add cart".to_string(),
            body: String::new(),
            author: "alice".to_string(),
            source_branch: "feat/12-add-cart".to_string(),
            target_branch: "main".to_string(),
            state: MrState::Open,
            draft: false,
            pipeline: Pipeline::Passed,
            approved_by: vec!["bob".to_string()],
            unresolved_threads: 2,
            url: String::new(),
            has_conflicts: false,
            from_fork: false,
        }
    }

    #[test]
    fn a_thread_on_a_line_becomes_a_note_on_that_line_and_side() {
        let threads = [thread(
            Some("src/cart.rs"),
            Some(7),
            vec![comment("bob", "Rename this"), comment("alice", "Done")],
        )];

        let notes = thread_notes(&threads);

        assert_eq!(
            notes,
            vec![DiffNote {
                id: "t1".into(),
                position: DiffLinePosition::new("src/cart.rs", PaneSide::Original, 7),
                title: "bob".into(),
                body: "Rename this\n\nalice: Done".into(),
            }]
        );
    }

    #[test]
    fn a_resolved_thread_says_so_in_its_title() {
        let mut resolved = thread(Some("a.rs"), Some(1), vec![comment("bob", "Ok")]);
        resolved.resolved = true;

        let notes = thread_notes(&[resolved]);

        assert_eq!(notes[0].title, "bob \u{b7} resolved");
    }

    #[test]
    fn threads_without_a_line_or_comments_get_no_note() {
        let threads = [
            thread(None, None, vec![comment("bob", "General remark")]),
            thread(Some("a.rs"), None, vec![comment("bob", "File remark")]),
            thread(Some("a.rs"), Some(3), Vec::new()),
        ];

        assert!(thread_notes(&threads).is_empty());
    }

    #[test]
    fn the_summary_lists_number_author_pipeline_threads_and_approvals() {
        assert_eq!(
            mr_summary(&merge_request()),
            "#12 \u{b7} alice \u{b7} pipeline passed \u{b7} 2 unresolved \u{b7} 1 approval"
        );
    }

    #[test]
    fn the_summary_leaves_out_a_missing_pipeline() {
        let mr = MergeRequest {
            pipeline: Pipeline::None,
            approved_by: Vec::new(),
            ..merge_request()
        };

        assert_eq!(
            mr_summary(&mr),
            "#12 \u{b7} alice \u{b7} 2 unresolved \u{b7} 0 approvals"
        );
    }

    #[test]
    fn the_summary_names_conflicts_after_the_pipeline() {
        let mr = MergeRequest {
            has_conflicts: true,
            from_fork: false,
            ..merge_request()
        };

        assert_eq!(
            mr_summary(&mr),
            "#12 \u{b7} alice \u{b7} pipeline passed \u{b7} conflicts \u{b7} 2 unresolved \u{b7} 1 approval"
        );
    }

    #[test]
    fn only_a_conflicted_merge_request_from_the_same_repo_can_resolve_conflicts() {
        let conflicted = MergeRequest {
            has_conflicts: true,
            ..merge_request()
        };
        let fork = MergeRequest {
            from_fork: true,
            ..conflicted.clone()
        };

        assert!(can_resolve_conflicts(&conflicted));
        assert!(!can_resolve_conflicts(&fork));
        assert!(!can_resolve_conflicts(&merge_request()));
    }

    #[test]
    fn a_line_click_becomes_a_comment_draft_on_that_side_and_line() {
        let old = DiffLinePosition::new("src/cart.rs", PaneSide::Original, 7);
        let new = DiffLinePosition::new("src/cart.rs", PaneSide::Modified, 9);

        let drafts = [
            line_comment_draft(&old, "Why removed?"),
            line_comment_draft(&new, "Rename this"),
        ];

        assert_eq!(
            drafts,
            [
                DraftComment {
                    path: "src/cart.rs".to_string(),
                    line: 7,
                    old_line: None,
                    side: DiffSide::Old,
                    body: "Why removed?".to_string(),
                },
                DraftComment {
                    path: "src/cart.rs".to_string(),
                    line: 9,
                    old_line: None,
                    side: DiffSide::New,
                    body: "Rename this".to_string(),
                },
            ]
        );
    }

    #[test]
    fn merge_is_blocked_by_conflicts_or_a_failed_pipeline() {
        let conflicted = MergeRequest {
            has_conflicts: true,
            ..merge_request()
        };
        let failed = MergeRequest {
            pipeline: Pipeline::Failed,
            ..merge_request()
        };

        assert!(!merge_blocked(&merge_request()));
        assert!(merge_blocked(&conflicted));
        assert!(merge_blocked(&failed));
    }

    #[test]
    fn a_draft_is_marked_ready_before_merging() {
        let draft = MergeRequest {
            draft: true,
            ..merge_request()
        };

        assert_eq!(
            merge_steps(&draft),
            [MergeStep::MarkReady, MergeStep::Merge]
        );
        assert_eq!(merge_steps(&merge_request()), [MergeStep::Merge]);
    }

    #[gpui_kit::test]
    fn scrolling_the_description_leaves_the_other_sections_in_place(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(None, None, cx);
        });
        let (window, view) = cx
            .update(|cx| {
                gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        MergeRequestsView::new(
                            PathBuf::from("/nonexistent"),
                            "repo".into(),
                            window,
                            cx,
                        )
                    })
                })
            })
            .unwrap();
        let cx = gpui_kit::VisualTestContext::from_window(window, cx).into_mut();
        cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.open = vec![MergeRequest {
                body: (1..=60).map(|line| format!("Line {line}\n\n")).collect(),
                ..merge_request()
            }];
            view.selected = Some(12);
            view.conversation = (1..=8).map(|_| comment("bob", "Looks good")).collect();
            cx.notify();
        });
        cx.run_until_parked();
        let details = cx.debug_bounds("mr-details").unwrap();
        let description = cx.debug_bounds("mr-description").unwrap();

        cx.simulate_event(gpui_kit::ScrollEvent {
            position: description.center(),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-120.))),
            ..Default::default()
        });
        cx.run_until_parked();

        assert_eq!(cx.debug_bounds("mr-details").unwrap(), details);
        assert_eq!(cx.debug_bounds("mr-description").unwrap(), description);
    }

    #[test]
    fn a_merge_that_fails_after_marking_ready_says_so() {
        let failure = |marked_ready| MergeFailure {
            marked_ready,
            error: anyhow::anyhow!("not mergeable"),
        };

        assert_eq!(
            merge_error(7, &failure(true)),
            "#7 was marked ready, but the merge failed: not mergeable"
        );
        assert_eq!(
            merge_error(7, &failure(false)),
            "Could not merge #7: not mergeable"
        );
    }
}
