use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::component::bubble::{Bubble, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::diff::{DiffFile, DiffLineRange, DiffState};
use gpui_kit::component::message::MessageAlignment;
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, Subscription, Window, div, px,
};
use similar::TextDiff;

use crate::agents::connection::{AgentThread, AgentThreadEvent};
use crate::agents::thread::{
    Chunk, Entry, PermissionKind, PermissionPrompt, ToolCallEntry, ToolContent, ToolStatus,
};
use crate::ui::Glow as _;
use crate::ui::diff_pane::{changed_ranges, themed_diff};

const MAX_DIFF_ROWS: usize = 16;
const DIFF_ROW_HEIGHT: f32 = 20.;
const DIFF_HEADER_HEIGHT: f32 = 40.;
const TOOL_TEXT_MAX_HEIGHT: f32 = 240.;

type PartKey = (usize, usize);

struct DiffPart {
    patch: String,
    state: Option<Entity<DiffState>>,
    changes: Vec<DiffLineRange>,
    rows: usize,
}

pub struct ThreadView {
    thread: Entity<AgentThread>,
    worktree: PathBuf,
    scroller: Entity<MessageScrollerState>,
    markdown: HashMap<PartKey, Entity<TextViewState>>,
    diffs: HashMap<PartKey, DiffPart>,
    open_thoughts: HashSet<PartKey>,
    settled: usize,
    _subscription: Subscription,
}

impl ThreadView {
    pub fn new(thread: Entity<AgentThread>, worktree: PathBuf, cx: &mut Context<Self>) -> Self {
        let count = thread.read(cx).record().entries.len();
        let scroller = cx.new(|cx| MessageScrollerState::new(count, cx));
        let subscription = cx.subscribe(&thread, |this, _, event, cx| {
            if let AgentThreadEvent::Changed = event {
                this.sync(cx);
            }
        });
        let mut view = Self {
            thread,
            worktree,
            scroller,
            markdown: HashMap::new(),
            diffs: HashMap::new(),
            open_thoughts: HashSet::new(),
            settled: 0,
            _subscription: subscription,
        };
        view.sync_parts(cx);
        view
    }

    pub fn thread(&self) -> &Entity<AgentThread> {
        &self.thread
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let count = self.thread.read(cx).record().entries.len();
        self.scroller.update(cx, |scroller, cx| {
            let known = scroller.item_count();
            if count > known {
                scroller.append(count - known, cx);
            } else if count < known {
                scroller.reset(count, cx);
            } else if let Some(last) = count.checked_sub(1) {
                scroller.remeasure_items(last..count, cx);
            }
        });
        self.sync_parts(cx);
        cx.notify();
    }

    fn sync_parts(&mut self, cx: &mut Context<Self>) {
        let entries = &self.thread.read(cx).record().entries;
        let start = self.settled.min(entries.len());
        let recent = entries[start..].to_vec();
        self.settled = entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::User { .. }))
            .unwrap_or_default();
        for (ix, entry) in (start..).zip(&recent) {
            match entry {
                Entry::User { .. } => {}
                Entry::Assistant { chunks } => {
                    for (part, chunk) in chunks.iter().enumerate() {
                        let (Chunk::Message(text) | Chunk::Thought(text)) = chunk;
                        self.sync_markdown((ix, part), text, cx);
                    }
                }
                Entry::ToolCall(call) => {
                    for (part, content) in call.content.iter().enumerate() {
                        if let ToolContent::Diff {
                            path,
                            old_text,
                            new_text,
                        } = content
                        {
                            let path = display_path(path, &self.worktree);
                            let patch = unified_patch(&path, old_text.as_deref(), new_text);
                            self.sync_diff((ix, part), patch, cx);
                        }
                    }
                }
            }
        }
    }

    fn sync_markdown(&mut self, key: PartKey, text: &str, cx: &mut Context<Self>) {
        match self.markdown.get(&key) {
            Some(state) => state.update(cx, |state, cx| state.set_text(text, cx)),
            None => {
                let state = cx.new(|cx| TextViewState::markdown(text, cx));
                self.markdown.insert(key, state);
            }
        }
    }

    fn sync_diff(&mut self, key: PartKey, patch: String, cx: &mut Context<Self>) {
        if self.diffs.get(&key).is_some_and(|part| part.patch == patch) {
            return;
        }
        let (state, changes) = match DiffFile::parse(&patch) {
            Ok(files) => {
                let changes = changed_ranges(&patch, &files);
                (Some(cx.new(|cx| DiffState::new(files, cx))), changes)
            }
            Err(error) => {
                log::warn!("could not parse the diff of a tool call: {error}");
                (None, Vec::new())
            }
        };
        let rows = patch.lines().count().saturating_sub(2).min(MAX_DIFF_ROWS);
        self.diffs.insert(
            key,
            DiffPart {
                patch,
                state,
                changes,
                rows,
            },
        );
    }

    fn toggle_thought(&mut self, key: PartKey, cx: &mut Context<Self>) {
        if !self.open_thoughts.remove(&key) {
            self.open_thoughts.insert(key);
        }
        self.scroller.update(cx, |scroller, cx| {
            scroller.remeasure_items(key.0..key.0 + 1, cx);
        });
        cx.notify();
    }

    fn render_entry(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        match self.thread.read(cx).record().entries.get(ix) {
            Some(Entry::User { text }) => render_user(text),
            Some(Entry::Assistant { chunks }) => self.render_assistant(ix, chunks, cx),
            Some(Entry::ToolCall(call)) => self.render_tool_call(ix, call, cx),
            None => div().into_any_element(),
        }
    }

    fn render_assistant(&self, ix: usize, chunks: &[Chunk], cx: &Context<Self>) -> AnyElement {
        v_flex()
            .w_full()
            .gap_2()
            .children(chunks.iter().enumerate().map(|(part, chunk)| match chunk {
                Chunk::Message(_) => self.render_markdown((ix, part)),
                Chunk::Thought(_) => self.render_thought((ix, part), cx),
            }))
            .into_any_element()
    }

    fn render_markdown(&self, key: PartKey) -> AnyElement {
        match self.markdown.get(&key) {
            Some(state) => TextView::new(state).selectable(true).into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn render_thought(&self, key: PartKey, cx: &Context<Self>) -> AnyElement {
        let open = self.open_thoughts.contains(&key);
        let toggle = Button::new(part_id("thought", key))
            .ghost()
            .xsmall()
            .icon(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .label("Thinking")
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_thought(key, cx)));
        Collapsible::new()
            .open(open)
            .gap_1()
            .items_start()
            .child(toggle)
            .content(
                div()
                    .pl_4()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.render_markdown(key)),
            )
            .into_any_element()
    }

    fn render_tool_call(&self, ix: usize, call: &ToolCallEntry, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let title = if call.title.is_empty() {
            call.kind.label().to_string()
        } else {
            call.title.clone()
        };
        let header = h_flex()
            .w_full()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(call.kind.label()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tool_status_color(call.status, cx))
                    .child(tool_status_label(call.status)),
            );
        let content = call
            .content
            .iter()
            .enumerate()
            .map(|(part, content)| match content {
                ToolContent::Text(text) => div()
                    .id(part_id("tool-text", (ix, part)))
                    .w_full()
                    .max_h(px(TOOL_TEXT_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(text.clone())
                    .into_any_element(),
                ToolContent::Diff { .. } => self.render_diff((ix, part), cx),
            });
        v_flex()
            .w_full()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .child(header)
            .children(content)
            .when_some(call.permission.as_ref(), |this, prompt| {
                this.child(self.render_permission(ix, &call.id, prompt, cx))
            })
            .into_any_element()
    }

    fn render_diff(&self, key: PartKey, cx: &Context<Self>) -> AnyElement {
        let Some(part) = self.diffs.get(&key) else {
            return div().into_any_element();
        };
        match &part.state {
            Some(state) => themed_diff(state, &part.changes, cx)
                .w_full()
                .h(px(DIFF_HEADER_HEIGHT + part.rows as f32 * DIFF_ROW_HEIGHT))
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("The change could not be shown as a diff")
                .into_any_element(),
        }
    }

    fn render_permission(
        &self,
        ix: usize,
        tool_call_id: &str,
        prompt: &PermissionPrompt,
        cx: &App,
    ) -> AnyElement {
        let buttons = prompt.options.iter().enumerate().map(|(option, choice)| {
            let thread = self.thread.clone();
            let (tool_call_id, option_id) = (tool_call_id.to_string(), choice.id.clone());
            let allow = matches!(
                choice.kind,
                PermissionKind::AllowOnce | PermissionKind::AllowAlways
            );
            Button::new(part_id("permission", (ix, option)))
                .small()
                .label(choice.label.clone())
                .map(|button| {
                    if allow {
                        button.primary().glow(cx)
                    } else {
                        button.outline()
                    }
                })
                .on_click(move |_, _, cx| {
                    thread.update(cx, |thread, cx| {
                        thread.answer_permission(&tool_call_id, &option_id, cx)
                    });
                })
        });
        h_flex()
            .w_full()
            .flex_wrap()
            .gap_2()
            .children(buttons)
            .into_any_element()
    }
}

impl Render for ThreadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        MessageScroller::new(
            "thread-messages",
            self.scroller.clone(),
            move |ix, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| this.render_entry(ix, cx))
            },
        )
        .with_list_style(StyleRefinement::default().p_4())
        .with_bottom_fade(cx.theme().background)
        .size_full()
    }
}

fn render_user(text: &str) -> AnyElement {
    v_flex()
        .w_full()
        .child(
            Bubble::new()
                .alignment(MessageAlignment::End)
                .with_variant(BubbleVariant::Muted)
                .child(text.to_string()),
        )
        .into_any_element()
}

fn tool_status_color(status: ToolStatus, cx: &App) -> Hsla {
    let theme = cx.theme();
    match status {
        ToolStatus::Pending | ToolStatus::Canceled => theme.muted_foreground,
        ToolStatus::InProgress => theme.info,
        ToolStatus::Completed => theme.success,
        ToolStatus::Failed => theme.danger,
        ToolStatus::Rejected => theme.warning,
    }
}

fn part_id(prefix: &str, (ix, part): PartKey) -> SharedString {
    format!("{prefix}-{ix}-{part}").into()
}

fn display_path(path: &Path, worktree: &Path) -> String {
    path.strip_prefix(worktree)
        .unwrap_or(path)
        .display()
        .to_string()
}

pub fn unified_patch(path: &str, old_text: Option<&str>, new_text: &str) -> String {
    let old_header = if old_text.is_some() {
        path
    } else {
        "/dev/null"
    };
    TextDiff::from_lines(old_text.unwrap_or_default(), new_text)
        .unified_diff()
        .header(old_header, path)
        .to_string()
}

pub fn tool_status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::InProgress => "running",
        ToolStatus::Completed => "done",
        ToolStatus::Failed => "failed",
        ToolStatus::Rejected => "rejected",
        ToolStatus::Canceled => "canceled",
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::diff::{DiffFile, DiffFileStatus};

    use super::*;

    #[test]
    fn a_changed_file_gives_a_patch_with_its_removed_and_added_lines() {
        let patch = unified_patch("src/main.rs", Some("one\ntwo\nthree\n"), "one\n2\nthree\n");

        assert!(patch.contains("\n-two\n"));
        assert!(patch.contains("\n+2\n"));
        let files = DiffFile::parse(&patch).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "src/main.rs");
        assert_eq!(files[0].status(), DiffFileStatus::Modified);
        assert_eq!((files[0].additions(), files[0].deletions()), (1, 1));
    }

    #[test]
    fn a_new_file_is_all_added_lines() {
        let patch = unified_patch("notes.md", None, "hello\nworld\n");

        assert!(patch.starts_with("--- /dev/null\n+++ notes.md\n"));
        let files = DiffFile::parse(&patch).unwrap();
        assert_eq!(files[0].path().as_ref(), "notes.md");
        assert_eq!(files[0].status(), DiffFileStatus::Added);
        assert_eq!((files[0].additions(), files[0].deletions()), (2, 0));
    }

    #[test]
    fn a_missing_final_newline_still_parses() {
        let patch = unified_patch("a.txt", Some("old"), "new");

        let files = DiffFile::parse(&patch).unwrap();
        assert_eq!((files[0].additions(), files[0].deletions()), (1, 1));
    }

    #[test]
    fn tool_statuses_have_short_labels() {
        let labels = [
            ToolStatus::Pending,
            ToolStatus::InProgress,
            ToolStatus::Completed,
            ToolStatus::Failed,
            ToolStatus::Rejected,
            ToolStatus::Canceled,
        ]
        .map(tool_status_label);

        assert_eq!(
            labels,
            [
                "pending", "running", "done", "failed", "rejected", "canceled"
            ]
        );
    }
}
