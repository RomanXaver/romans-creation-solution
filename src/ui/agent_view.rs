use std::path::Path;

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{DiffLinePosition, DiffSide};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FocusHandle, Focusable,
    FontWeight, IntoElement, ParentElement as _, Render, Styled as _, Subscription, Window, div,
    px,
};

use crate::agents::connection::AgentThread;
use crate::agents::hub::{AgentHub, AgentHubEvent};
use crate::agents::thread::{Entry, ThreadId, ThreadRecord, ThreadStatus};
use crate::git::Repo;
use crate::model::{Task, TaskKind};
use crate::provider::{self, DraftComment};
use crate::stages::findings::{Finding, line_in_diff};
use crate::ui::Glow as _;
use crate::ui::dialogs::open_confirm_dialog;
use crate::ui::diff_pane::{DiffNote, DiffPane};
use crate::ui::notify_error;
use crate::ui::stage_panel::StagePanel;
use crate::ui::thread_view::ThreadView;
use crate::worktree;

const STAGE_PANEL_WIDTH: f32 = 260.;
const START_PROMPT_WIDTH: f32 = 640.;

#[derive(Clone, Debug, PartialEq)]
pub enum ReviewNotes {
    Findings(Vec<Finding>),
    Drafts(Vec<DraftComment>),
}

pub struct AgentView {
    hub: Entity<AgentHub>,
    task: Task,
    repo: String,
    stage_panel: Entity<StagePanel>,
    threads: Vec<Entity<ThreadView>>,
    active: usize,
    input: Entity<TextareaState>,
    review: Option<ReviewNotes>,
    show_diff: bool,
    diff_pane: Entity<DiffPane>,
    diff: Option<String>,
    diff_load: gpui_kit::Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl AgentView {
    pub fn new(
        hub: Entity<AgentHub>,
        task: Task,
        repo: String,
        stage_panel: Entity<StagePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Message the agent (Enter to send, Shift+Enter for a new line)")
        });
        let subscriptions = vec![
            cx.subscribe(&hub, |this, _, event, cx| match event {
                AgentHubEvent::Changed => this.sync_threads(cx),
                AgentHubEvent::TurnEnded { .. } => {}
            }),
            cx.subscribe_in(&input, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.send(window, cx);
                }
            }),
        ];
        let mut view = Self {
            hub,
            task,
            repo,
            stage_panel,
            threads: Vec::new(),
            active: 0,
            input,
            review: None,
            show_diff: false,
            diff_pane: cx.new(DiffPane::new),
            diff: None,
            diff_load: gpui_kit::Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.sync_threads(cx);
        view
    }

    fn sync_threads(&mut self, cx: &mut Context<Self>) {
        let threads = self.hub.read(cx).threads_for(self.task.id);
        let active = self.active_thread(cx);
        let mut old = std::mem::take(&mut self.threads);
        for thread in threads {
            let view = match old
                .iter()
                .position(|view| view.read(cx).thread() == &thread)
            {
                Some(index) => old.remove(index),
                None => {
                    let worktree = self.task.worktree.clone();
                    cx.new(|cx| ThreadView::new(thread, worktree, cx))
                }
            };
            self.threads.push(view);
        }
        self.active = active
            .and_then(|active| {
                self.threads
                    .iter()
                    .position(|view| view.read(cx).thread() == &active)
            })
            .unwrap_or_else(|| self.active.min(self.threads.len().saturating_sub(1)));
        cx.notify();
    }

    pub fn active_thread(&self, cx: &App) -> Option<Entity<AgentThread>> {
        self.threads
            .get(self.active)
            .map(|view| view.read(cx).thread().clone())
    }

    fn new_thread(&mut self, agent: &str, cx: &mut Context<Self>) -> Entity<AgentThread> {
        let thread = self.hub.update(cx, |hub, cx| {
            hub.new_thread(&self.task, &self.repo, agent, cx)
        });
        self.sync_threads(cx);
        self.active = self.threads.len().saturating_sub(1);
        thread
    }

    fn start_thread(&mut self, agent: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.new_thread(agent, cx);
        self.focus_input(window, cx);
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let thread = match self.active_thread(cx) {
            Some(thread) => thread,
            None => {
                let Some(agent) = self.hub.read(cx).agents().first().map(|a| a.name.clone()) else {
                    window.push_notification(
                        Notification::error("No agent is configured in agents.toml"),
                        cx,
                    );
                    return;
                };
                self.new_thread(&agent, cx)
            }
        };
        let thread_state = thread.read(cx);
        if !composer_state(&thread_state.record().status, thread_state.is_deleting()).can_send {
            return;
        }
        thread.update(cx, |thread, cx| thread.send_prompt(text, cx));
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(thread) = self.active_thread(cx) {
            thread.update(cx, |thread, cx| thread.cancel(cx));
        }
    }

    fn select_thread(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.threads.len() {
            return;
        }
        self.active = index;
        self.focus_input(window, cx);
        cx.notify();
    }

    pub fn show_thread(&mut self, thread: &Entity<AgentThread>, cx: &mut Context<Self>) {
        self.sync_threads(cx);
        if let Some(index) = self
            .threads
            .iter()
            .position(|view| view.read(cx).thread() == thread)
        {
            self.active = index;
        }
    }

    pub fn set_review(&mut self, notes: Option<ReviewNotes>, cx: &mut Context<Self>) {
        if notes == self.review {
            return;
        }
        self.review = notes;
        if self.review.is_none() {
            self.show_diff = false;
        }
        self.update_diff_notes(cx);
        cx.notify();
    }

    fn update_diff_notes(&self, cx: &mut Context<Self>) {
        let (Some(review), Some(diff)) = (&self.review, &self.diff) else {
            return;
        };
        let notes = match review {
            ReviewNotes::Findings(findings) => finding_notes(findings, diff),
            ReviewNotes::Drafts(drafts) => draft_notes(drafts, diff),
        };
        self.diff_pane
            .update(cx, |pane, cx| pane.set_notes(notes, cx));
    }

    fn toggle_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_diff = !self.show_diff;
        cx.notify();
        if !self.show_diff {
            return;
        }
        let worktree = self.task.worktree.clone();
        let kind = self.task.kind.clone();
        let load = cx.background_spawn(async move {
            match kind {
                TaskKind::Review { number } => provider::for_repo(&worktree)?.diff(number),
                TaskKind::Main | TaskKind::Feature => branch_diff(&worktree),
            }
        });
        self.diff_load = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(diff) => {
                    this.diff_pane
                        .update(cx, |pane, cx| pane.set_patch(&diff, cx));
                    this.diff = Some(diff);
                    this.update_diff_notes(cx);
                }
                Err(err) => notify_error(format!("Could not load the diff: {err:#}"), window, cx),
            });
        });
    }

    fn render_diff_toggle(&self, cx: &Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .justify_end()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("toggle-diff")
                    .label(if self.show_diff { "Thread" } else { "Diff" })
                    .xsmall()
                    .outline()
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.toggle_diff(window, cx)
                        }),
                    ),
            )
    }

    fn confirm_delete(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.threads.get(index) else {
            return;
        };
        let thread = view.read(cx).thread().read(cx);
        if thread.is_deleting() {
            return;
        }
        let record = thread.record();
        let (id, title) = (record.id, thread_tab_title(record));
        let this = cx.entity();
        open_confirm_dialog(
            format!("Delete thread \u{201c}{title}\u{201d}?").into(),
            "This can\u{2019}t be undone.",
            "Delete thread",
            window,
            cx,
            move |window, cx| this.update(cx, |this, cx| this.delete_thread(id, window, cx)),
        );
    }

    fn delete_thread(&mut self, id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let deletion = self.hub.update(cx, |hub, cx| hub.delete_thread(id, cx));
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = deletion.await {
                let _ = this.update_in(cx, |_, window, cx| {
                    notify_error(
                        format!("Could not delete the thread: {error:#}"),
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn render_tab_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let agents: Vec<(String, String)> = self
            .hub
            .read(cx)
            .agents()
            .iter()
            .map(|agent| (agent.name.clone(), agent.title.clone()))
            .collect();
        let new_thread = Button::new("new-thread")
            .ghost()
            .xsmall()
            .icon(IconName::Plus)
            .label("New thread")
            .dropdown_menu(move |menu, window, _| {
                agents.iter().fold(menu, |menu, (name, title)| {
                    let name = name.clone();
                    menu.item(
                        PopupMenuItem::new(title.clone()).on_click(window.listener_for(
                            &view,
                            move |this, _: &ClickEvent, window, cx| {
                                this.start_thread(&name, window, cx)
                            },
                        )),
                    )
                })
            });
        TabBar::new("agent-threads")
            .selected_index(self.active)
            .on_click(
                cx.listener(|this, index: &usize, window, cx| {
                    this.select_thread(*index, window, cx)
                }),
            )
            .children(self.threads.iter().map(|view| {
                let thread = view.read(cx).thread().read(cx);
                if thread.is_deleting() {
                    return Tab::new().label("Deleting\u{2026}").disabled(true);
                }
                Tab::new().label(thread_tab_title(thread.record()))
            }))
            .context_menu({
                let view = cx.entity();
                move |index, menu, _, _| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new("Delete thread").danger().on_click(
                        move |_, window, cx| {
                            view.update(cx, |this, cx| this.confirm_delete(index, window, cx))
                        },
                    ))
                }
            })
            .suffix(new_thread)
    }

    fn render_composer(
        &self,
        status: &ThreadStatus,
        deleting: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let state = composer_state(status, deleting);
        let notice_color = match status {
            ThreadStatus::Failed(_) => cx.theme().danger,
            _ => cx.theme().muted_foreground,
        };
        let action = if state.can_stop {
            Button::new("stop-agent")
                .icon(IconName::Square)
                .label("Stop")
                .outline()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.stop(cx)))
        } else {
            Button::new("send-prompt")
                .icon(IconName::ArrowUp)
                .primary()
                .when(state.can_send, |button| button.glow(cx))
                .disabled(!state.can_send)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.send(window, cx)))
        };
        v_flex()
            .w_full()
            .gap_2()
            .when_some(state.notice, |this, notice| {
                this.child(div().text_sm().text_color(notice_color).child(notice))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_end()
                    .child(
                        div().flex_1().min_w_0().child(
                            Textarea::new(&self.input)
                                .disabled(!state.can_send)
                                .when(state.can_send, |input| {
                                    input.focus_glow(&self.input.focus_handle(cx), window, cx)
                                }),
                        ),
                    )
                    .child(action),
            )
    }

    fn render_start(
        &self,
        status: &ThreadStatus,
        deleting: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(START_PROMPT_WIDTH))
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::MEDIUM)
                            .child("What should the agent do?"),
                    )
                    .child(self.render_composer(status, deleting, window, cx)),
            )
            .into_any_element()
    }

    fn render_stage_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .w(px(STAGE_PANEL_WIDTH))
            .flex_shrink_0()
            .h_full()
            .p_4()
            .border_l_1()
            .border_color(cx.theme().border)
            .child(self.stage_panel.clone())
    }

    fn mark_seen_when_done(&self, thread: &Entity<AgentThread>, cx: &mut Context<Self>) {
        let record = thread.read(cx).record();
        if record.status != ThreadStatus::Done || record.seen {
            return;
        }
        let thread = thread.clone();
        cx.defer(move |cx| thread.update(cx, |thread, cx| thread.mark_seen(cx)));
    }
}

impl Focusable for AgentView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl Render for AgentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.threads.get(self.active).cloned();
        let main = match active {
            None => self.render_start(&ThreadStatus::Idle, false, window, cx),
            Some(view) => {
                let thread = view.read(cx).thread().clone();
                self.mark_seen_when_done(&thread, cx);
                let deleting = thread.read(cx).is_deleting();
                let record = thread.read(cx).record();
                let status = record.status.clone();
                let body = if record.entries.is_empty() {
                    self.render_start(&status, deleting, window, cx)
                } else {
                    v_flex()
                        .size_full()
                        .child(div().flex_1().min_h_0().child(view))
                        .child(
                            div()
                                .p_4()
                                .child(self.render_composer(&status, deleting, window, cx)),
                        )
                        .into_any_element()
                };
                v_flex()
                    .size_full()
                    .child(self.render_tab_bar(cx))
                    .child(div().flex_1().min_h_0().child(body))
                    .into_any_element()
            }
        };
        let center = match (&self.review, self.show_diff) {
            (None, _) => main,
            (Some(_), true) => v_flex()
                .size_full()
                .child(self.render_diff_toggle(cx))
                .child(div().flex_1().min_h_0().child(self.diff_pane.clone()))
                .into_any_element(),
            (Some(_), false) => v_flex()
                .size_full()
                .child(self.render_diff_toggle(cx))
                .child(div().flex_1().min_h_0().child(main))
                .into_any_element(),
        };
        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(div().flex_1().min_w_0().h_full().child(center))
            .when(self.task.kind != TaskKind::Main, |this| {
                this.child(self.render_stage_panel(cx))
            })
    }
}

fn branch_diff(worktree: &Path) -> Result<String> {
    Repo::new(worktree.to_path_buf()).branch_diff(&worktree::default_branch(worktree))
}

#[derive(Debug, PartialEq, Eq)]
pub struct ComposerState {
    pub can_send: bool,
    pub can_stop: bool,
    pub notice: Option<String>,
}

const TAB_TITLE_CHARS: usize = 30;

pub fn composer_state(status: &ThreadStatus, deleting: bool) -> ComposerState {
    if deleting {
        return ComposerState {
            can_send: false,
            can_stop: false,
            notice: Some("Deleting this thread\u{2026}".to_string()),
        };
    }
    let notice = match status {
        ThreadStatus::Queued => Some("Waiting for a free slot".to_string()),
        ThreadStatus::Failed(message) => Some(message.clone()),
        _ => None,
    };
    ComposerState {
        can_send: !matches!(
            status,
            ThreadStatus::Queued | ThreadStatus::Working | ThreadStatus::WaitingForInput
        ),
        can_stop: matches!(
            status,
            ThreadStatus::Working | ThreadStatus::WaitingForInput
        ),
        notice,
    }
}

pub fn thread_tab_title(record: &ThreadRecord) -> String {
    let first_message = record.entries.iter().find_map(|entry| match entry {
        Entry::User { text } => Some(text.trim().lines().next().unwrap_or_default()),
        _ => None,
    });
    let Some(line) = first_message.filter(|line| !line.is_empty()) else {
        return record.title.clone();
    };
    if line.chars().count() <= TAB_TITLE_CHARS {
        return line.to_string();
    }
    let cut: String = line.chars().take(TAB_TITLE_CHARS - 1).collect();
    format!("{}\u{2026}", cut.trim_end())
}

pub fn finding_notes(findings: &[Finding], diff: &str) -> Vec<DiffNote> {
    findings
        .iter()
        .filter(|finding| line_in_diff(diff, &finding.file, finding.line))
        .map(|finding| DiffNote {
            id: finding.id.clone().into(),
            position: DiffLinePosition::new(
                finding.file.clone(),
                DiffSide::Modified,
                finding.line as usize,
            ),
            title: finding.title.clone().into(),
            body: finding.body.clone().into(),
        })
        .collect()
}

pub fn draft_notes(drafts: &[DraftComment], diff: &str) -> Vec<DiffNote> {
    drafts
        .iter()
        .enumerate()
        .filter(|(_, draft)| line_in_diff(diff, &draft.path, draft.line))
        .map(|(index, draft)| DiffNote {
            id: format!("draft-{index}").into(),
            position: DiffLinePosition::new(
                draft.path.clone(),
                DiffSide::Modified,
                draft.line as usize,
            ),
            title: format!("{}:{}", draft.path, draft.line).into(),
            body: draft.body.clone().into(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TaskId;
    use crate::provider::DiffSide as CommentSide;
    use crate::stages::findings::Severity;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
                        --- a/src/a.rs\n\
                        +++ b/src/a.rs\n\
                        @@ -1,2 +1,3 @@\n \
                        one\n\
                        +two\n \
                        three\n";

    fn finding(id: &str, line: u32) -> Finding {
        Finding {
            id: id.to_string(),
            file: "src/a.rs".to_string(),
            line,
            severity: Severity::Red,
            title: format!("Title {id}"),
            body: format!("Body {id}"),
            fix: None,
        }
    }

    fn draft(line: u32, body: &str) -> DraftComment {
        DraftComment {
            path: "src/a.rs".to_string(),
            line,
            old_line: None,
            side: CommentSide::New,
            body: body.to_string(),
        }
    }

    #[test]
    fn findings_inside_the_diff_become_notes_on_the_new_side() {
        let notes = finding_notes(&[finding("f1", 2), finding("f2", 40)], DIFF);

        assert_eq!(
            notes,
            [DiffNote {
                id: "f1".into(),
                position: DiffLinePosition::new("src/a.rs", DiffSide::Modified, 2),
                title: "Title f1".into(),
                body: "Body f1".into(),
            }]
        );
    }

    #[test]
    fn drafts_inside_the_diff_become_notes_on_the_new_side() {
        let notes = draft_notes(&[draft(40, "Old bug"), draft(2, "Rename\nit")], DIFF);

        assert_eq!(
            notes,
            [DiffNote {
                id: "draft-1".into(),
                position: DiffLinePosition::new("src/a.rs", DiffSide::Modified, 2),
                title: "src/a.rs:2".into(),
                body: "Rename\nit".into(),
            }]
        );
    }

    fn record_with(entries: Vec<Entry>) -> ThreadRecord {
        let mut record =
            ThreadRecord::new(TaskId::new(), "claude".to_string(), "Claude".to_string());
        record.entries = entries;
        record
    }

    fn user(text: &str) -> Entry {
        Entry::User {
            text: text.to_string(),
        }
    }

    #[test]
    fn a_short_first_message_is_the_title() {
        let record = record_with(vec![user("Fix the login bug"), user("and more")]);

        assert_eq!(thread_tab_title(&record), "Fix the login bug");
    }

    #[test]
    fn a_long_first_message_is_cut_with_an_ellipsis() {
        let record = record_with(vec![user(
            "Please refactor the whole authentication module to use tokens",
        )]);

        assert_eq!(
            thread_tab_title(&record),
            "Please refactor the whole aut\u{2026}"
        );
    }

    #[test]
    fn only_the_first_line_counts() {
        let record = record_with(vec![user("  Add tests\nfor the parser\n")]);

        assert_eq!(thread_tab_title(&record), "Add tests");
    }

    #[test]
    fn without_a_user_message_the_agent_title_is_used() {
        assert_eq!(thread_tab_title(&record_with(Vec::new())), "Claude");
    }

    #[test]
    fn sending_is_allowed_only_when_the_thread_is_not_busy() {
        let sendable = [
            ThreadStatus::Idle,
            ThreadStatus::Done,
            ThreadStatus::Failed("x".to_string()),
        ];
        let busy = [
            ThreadStatus::Queued,
            ThreadStatus::Working,
            ThreadStatus::WaitingForInput,
        ];

        assert!(
            sendable
                .iter()
                .all(|status| composer_state(status, false).can_send)
        );
        assert!(
            busy.iter()
                .all(|status| !composer_state(status, false).can_send)
        );
    }

    #[test]
    fn stop_shows_while_the_agent_works_or_waits() {
        assert!(composer_state(&ThreadStatus::Working, false).can_stop);
        assert!(composer_state(&ThreadStatus::WaitingForInput, false).can_stop);
        assert!(!composer_state(&ThreadStatus::Queued, false).can_stop);
        assert!(!composer_state(&ThreadStatus::Idle, false).can_stop);
    }

    #[test]
    fn a_thread_being_deleted_can_neither_send_nor_stop_and_says_so() {
        for status in [
            ThreadStatus::Idle,
            ThreadStatus::Done,
            ThreadStatus::Working,
        ] {
            assert_eq!(
                composer_state(&status, true),
                ComposerState {
                    can_send: false,
                    can_stop: false,
                    notice: Some("Deleting this thread\u{2026}".to_string()),
                },
                "{status:?}"
            );
        }
    }

    #[test]
    fn queued_and_failed_threads_show_a_notice() {
        assert_eq!(
            composer_state(&ThreadStatus::Queued, false)
                .notice
                .as_deref(),
            Some("Waiting for a free slot")
        );
        assert_eq!(
            composer_state(&ThreadStatus::Failed("Claude failed".to_string()), false)
                .notice
                .as_deref(),
            Some("Claude failed")
        );
        assert_eq!(composer_state(&ThreadStatus::Working, false).notice, None);
    }
}
