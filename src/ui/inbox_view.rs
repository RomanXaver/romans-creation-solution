use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};

use crate::inbox::{InboxItem, InboxKind};
use crate::model::{TaskId, WorkspaceId};
use crate::ui::task_view;

const KIND_WIDTH: f32 = 160.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxEvent {
    Open(WorkspaceId, TaskId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxKey {
    Up,
    Down,
    Open,
}

pub struct InboxView {
    items: Vec<InboxItem>,
    selected: usize,
    focus_handle: FocusHandle,
}

impl EventEmitter<InboxEvent> for InboxView {}

impl InboxView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            items: Vec::new(),
            selected: 0,
            focus_handle: cx.focus_handle(),
        }
    }

    pub fn set_items(&mut self, items: Vec<InboxItem>, cx: &mut Context<Self>) {
        if items == self.items {
            return;
        }
        self.items = items;
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
        cx.notify();
    }

    fn open(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get(index) else {
            return;
        };
        self.selected = index;
        cx.emit(InboxEvent::Open(item.workspace, item.task));
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = inbox_key(&event.keystroke.key) else {
            return;
        };
        cx.stop_propagation();
        match key {
            InboxKey::Open => self.open(self.selected, cx),
            InboxKey::Up | InboxKey::Down => {
                self.selected = moved_selection(self.selected, self.items.len(), key);
                cx.notify();
            }
        }
    }

    fn render_item(&self, index: usize, item: &InboxItem, cx: &Context<Self>) -> impl IntoElement {
        let selected = index == self.selected;
        h_flex()
            .id(("inbox-item", index))
            .w_full()
            .px_4()
            .py_2()
            .gap_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .cursor_pointer()
            .when(selected, |this| this.bg(cx.theme().accent))
            .hover(|this| this.bg(cx.theme().accent))
            .on_click(cx.listener(move |this, _, _, cx| this.open(index, cx)))
            .child(
                div()
                    .w(px(KIND_WIDTH))
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(kind_label(item.kind)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .underline()
                    .child(item.title.clone()),
            )
    }
}

pub fn kind_label(kind: InboxKind) -> &'static str {
    match kind {
        InboxKind::PlanToApprove => "Plan to approve",
        InboxKind::Permission => "Permission request",
        InboxKind::FindingsToTriage => "Findings to triage",
        InboxKind::MrReadyToOpen => "MR ready to open",
        InboxKind::ReviewFinished => "Review finished",
        InboxKind::ChecksFailed => "Checks failed",
    }
}

pub fn inbox_key(key: &str) -> Option<InboxKey> {
    match key {
        "up" | "k" => Some(InboxKey::Up),
        "down" | "j" => Some(InboxKey::Down),
        "enter" => Some(InboxKey::Open),
        _ => None,
    }
}

pub fn moved_selection(selected: usize, len: usize, key: InboxKey) -> usize {
    match key {
        InboxKey::Up => selected.saturating_sub(1),
        InboxKey::Down => (selected + 1).min(len.saturating_sub(1)),
        InboxKey::Open => selected,
    }
}

impl Focusable for InboxView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for InboxView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if self.items.is_empty() {
            task_view::placeholder("Nothing needs you right now", cx)
        } else {
            v_flex()
                .id("inbox-items")
                .size_full()
                .overflow_y_scroll()
                .children(
                    self.items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| self.render_item(index, item, cx)),
                )
                .into_any_element()
        };
        v_flex()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .child(
                div()
                    .flex_none()
                    .h_10()
                    .px_4()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .font_weight(FontWeight::MEDIUM)
                    .child("Needs you"),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_and_vim_keys_move_and_enter_opens() {
        assert_eq!(inbox_key("up"), Some(InboxKey::Up));
        assert_eq!(inbox_key("k"), Some(InboxKey::Up));
        assert_eq!(inbox_key("down"), Some(InboxKey::Down));
        assert_eq!(inbox_key("j"), Some(InboxKey::Down));
        assert_eq!(inbox_key("enter"), Some(InboxKey::Open));
        assert_eq!(inbox_key("x"), None);
    }

    #[test]
    fn the_selection_stays_inside_the_list() {
        assert_eq!(moved_selection(0, 3, InboxKey::Up), 0);
        assert_eq!(moved_selection(1, 3, InboxKey::Up), 0);
        assert_eq!(moved_selection(1, 3, InboxKey::Down), 2);
        assert_eq!(moved_selection(2, 3, InboxKey::Down), 2);
        assert_eq!(moved_selection(0, 0, InboxKey::Down), 0);
    }
}
