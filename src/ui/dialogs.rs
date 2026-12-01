use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};

use crate::ui::Glow as _;
use crate::worktree::WorktreeInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveChoice {
    RemoveFiles,
    KeepFiles,
}

const ISSUE_DIALOG_WIDTH: f32 = 560.;
const TEXT_DIALOG_WIDTH: f32 = 480.;

pub struct TextPrompt {
    pub title: &'static str,
    pub placeholder: &'static str,
    pub action: &'static str,
}

fn cancel_ok_footer(ok: Button) -> DialogFooter {
    DialogFooter::new()
        .child(DialogClose::new().child(Button::new("cancel").label("Cancel").outline()))
        .child(DialogAction::new().child(ok))
}

fn open_input_dialog(
    prompt: TextPrompt,
    width: f32,
    window: &mut Window,
    cx: &mut App,
    content: impl Fn(&Entity<InputState>, &mut Window, &mut App) -> AnyElement + 'static,
    on_submit: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(prompt.placeholder));
    let on_submit = Rc::new(on_submit);
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let input_for_ok = input.clone();
        let on_submit = on_submit.clone();
        dialog
            .title(prompt.title)
            .w(px(width))
            .child(content(&input, window, cx))
            .footer(cancel_ok_footer(
                Button::new("submit")
                    .label(prompt.action)
                    .primary()
                    .glow(cx),
            ))
            .on_ok(move |_, window, cx| {
                let text = input_for_ok.read(cx).value().trim().to_string();
                if text.is_empty() {
                    return false;
                }
                on_submit(text, window, cx);
                true
            })
    });
}

fn glowing_input(input: &Entity<InputState>, window: &mut Window, cx: &mut App) -> Input {
    Input::new(input).focus_glow(&input.focus_handle(cx), window, cx)
}

pub fn open_issue_dialog(
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, String, &mut Window, &mut App) + 'static,
) {
    let description = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(4, 12)
            .placeholder("Description (optional)")
    });
    let description_for_ok = description.clone();
    let prompt = TextPrompt {
        title: "New task",
        placeholder: "Task title",
        action: "Create task",
    };
    open_input_dialog(
        prompt,
        ISSUE_DIALOG_WIDTH,
        window,
        cx,
        move |title, window, cx| {
            v_flex()
                .gap_3()
                .child(glowing_input(title, window, cx))
                .child(Textarea::new(&description).focus_glow(
                    &description.focus_handle(cx),
                    window,
                    cx,
                ))
                .into_any_element()
        },
        move |title, window, cx| {
            let description = description_for_ok.read(cx).value().trim().to_string();
            on_submit(title, description, window, cx);
        },
    );
}

pub fn open_text_dialog(
    prompt: TextPrompt,
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    open_input_dialog(
        prompt,
        TEXT_DIALOG_WIDTH,
        window,
        cx,
        |input, window, cx| glowing_input(input, window, cx).into_any_element(),
        on_submit,
    );
}

pub fn open_confirm_dialog(
    title: SharedString,
    body: impl Into<SharedString>,
    action: &'static str,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    let body = body.into();
    let on_confirm = Rc::new(on_confirm);
    window.open_dialog(cx, move |dialog, _, _| {
        let on_confirm = on_confirm.clone();
        dialog
            .title(title.clone())
            .w(px(480.))
            .child(body.clone())
            .footer(cancel_ok_footer(
                Button::new("confirm").label(action).danger(),
            ))
            .on_ok(move |_, window, cx| {
                on_confirm(window, cx);
                true
            })
    });
}

pub fn open_archive_dialog(
    task_title: String,
    window: &mut Window,
    cx: &mut App,
    on_choice: impl Fn(ArchiveChoice, &mut Window, &mut App) + 'static,
) {
    let on_choice = Rc::new(on_choice);
    window.open_dialog(cx, move |dialog, _, _| {
        let keep = on_choice.clone();
        let remove = on_choice.clone();
        dialog
            .title(format!("Archive \u{201c}{task_title}\u{201d}?"))
            .w(px(520.))
            .child("The task disappears from the sidebar. You can remove its worktree and branch, or keep the files on disk.")
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().child(Button::new("cancel").label("Cancel").outline()))
                    .child(Button::new("keep").label("Keep files").outline().on_click(
                        move |_, window, cx| {
                            keep(ArchiveChoice::KeepFiles, window, cx);
                            window.close_dialog(cx);
                        },
                    ))
                    .child(DialogAction::new().child(
                        Button::new("remove").label("Remove worktree and branch").danger(),
                    )),
            )
            .on_ok(move |_, window, cx| {
                remove(ArchiveChoice::RemoveFiles, window, cx);
                true
            })
    });
}

pub fn open_delete_dialog(
    task_title: String,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    open_confirm_dialog(
        format!("Delete \u{201c}{task_title}\u{201d}?").into(),
        "The worktree folder with its uncommitted changes and the local branch with any commits that were not pushed are deleted for good. The issue, the merge request and the remote branch are not touched.",
        "Delete",
        window,
        cx,
        on_confirm,
    );
}

pub fn open_cleanup_dialog(
    workspace_name: String,
    worktrees: Vec<WorktreeInfo>,
    branches: Vec<String>,
    window: &mut Window,
    cx: &mut App,
    on_ok: impl Fn(Vec<WorktreeInfo>, Vec<String>, &mut Window, &mut App) + 'static,
) {
    let list = cx.new(|_| CleanupList::new(worktrees, branches));
    let on_ok = Rc::new(on_ok);
    window.open_dialog(cx, move |dialog, _, _| {
        let list_for_ok = list.clone();
        let on_ok = on_ok.clone();
        dialog
            .title(format!("Clean up {workspace_name}"))
            .w(px(560.))
            .child(list.clone())
            .footer(cancel_ok_footer(
                Button::new("remove").label("Remove checked").danger(),
            ))
            .on_ok(move |_, window, cx| {
                let (worktrees, branches) = list_for_ok.read(cx).checked();
                on_ok(worktrees, branches, window, cx);
                true
            })
    });
}

struct CleanupList {
    worktrees: Vec<(WorktreeInfo, bool)>,
    branches: Vec<(String, bool)>,
}

impl CleanupList {
    fn new(worktrees: Vec<WorktreeInfo>, branches: Vec<String>) -> Self {
        Self {
            worktrees: worktrees.into_iter().map(|w| (w, false)).collect(),
            branches: branches.into_iter().map(|b| (b, false)).collect(),
        }
    }

    fn checked(&self) -> (Vec<WorktreeInfo>, Vec<String>) {
        let worktrees = self
            .worktrees
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(w, _)| w.clone())
            .collect();
        let branches = self
            .branches
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(b, _)| b.clone())
            .collect();
        (worktrees, branches)
    }
}

fn worktree_label(worktree: &WorktreeInfo) -> String {
    match &worktree.branch {
        Some(branch) => format!("{} ({branch})", worktree.path.display()),
        None => worktree.path.display().to_string(),
    }
}

impl Render for CleanupList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let heading = |text: &'static str, cx: &App| {
            div()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let worktrees = self
            .worktrees
            .iter()
            .enumerate()
            .map(|(ix, (worktree, checked))| {
                Checkbox::new(("worktree", ix))
                    .label(worktree_label(worktree))
                    .checked(*checked)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.worktrees[ix].1 = *checked;
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        let branches = self
            .branches
            .iter()
            .enumerate()
            .map(|(ix, (branch, checked))| {
                Checkbox::new(("branch", ix))
                    .label(branch.clone())
                    .checked(*checked)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.branches[ix].1 = *checked;
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        v_flex()
            .id("cleanup-list")
            .gap_3()
            .max_h(px(400.))
            .overflow_y_scroll()
            .when(!worktrees.is_empty(), |this| {
                this.child(heading("Orphaned worktrees", cx))
                    .child(v_flex().gap_2().children(worktrees))
            })
            .when(!branches.is_empty(), |this| {
                this.child(heading("Stale branches", cx))
                    .child(v_flex().gap_2().children(branches))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn cleanup_list_returns_only_checked_entries() {
        let wt = |name: &str| WorktreeInfo {
            path: PathBuf::from(format!("/wt/{name}")),
            branch: Some(format!("feat/{name}")),
            head: "abc".to_string(),
        };
        let mut list = CleanupList::new(
            vec![wt("a"), wt("b")],
            vec!["old".to_string(), "older".to_string()],
        );
        list.worktrees[1].1 = true;
        list.branches[0].1 = true;

        let (worktrees, branches) = list.checked();

        assert_eq!(worktrees, vec![wt("b")]);
        assert_eq!(branches, vec!["old".to_string()]);
    }
}
