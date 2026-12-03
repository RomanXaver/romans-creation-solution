use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    px,
};

use crate::cleanup::{CleanupItem, CleanupReport};
use crate::worktree::UnsavedWork;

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
    content: impl Fn(&Entity<InputState>) -> AnyElement + 'static,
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
            .child(content(&input))
            .footer(cancel_ok_footer(
                Button::new("submit").label(prompt.action).primary(),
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
        move |title| {
            v_flex()
                .gap_3()
                .child(Input::new(title))
                .child(Textarea::new(&description))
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
        |input| Input::new(input).into_any_element(),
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

const CLEAN_UP_DELETES: [&str; 6] = [
    "The worktree folder",
    "The local branch and the remote branch",
    "The open merge request, if there is one (it is closed)",
    "The plan and review files",
    "The agent sessions",
    "The task",
];

pub fn clean_up_lines(unsaved: &Result<UnsavedWork, String>, default_branch: &str) -> Vec<String> {
    let mut lines: Vec<String> = CLEAN_UP_DELETES
        .iter()
        .map(|line| line.to_string())
        .collect();
    let Ok(unsaved) = unsaved else {
        lines.push("Could not check for unsaved work".to_string());
        return lines;
    };
    let warnings = [
        (
            unsaved.uncommitted,
            "Changed files not committed".to_string(),
        ),
        (unsaved.unpushed, "Commits not pushed".to_string()),
        (
            unsaved.not_on_default,
            format!("Commits not on {default_branch}"),
        ),
    ];
    lines.extend(
        warnings
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, label)| format!("{label}: {count}")),
    );
    lines
}

pub fn open_clean_up_dialog(
    task_title: String,
    column: String,
    lines: Vec<String>,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    let on_confirm = Rc::new(on_confirm);
    let (deleted, warnings): (Vec<String>, Vec<String>) = lines
        .into_iter()
        .partition(|line| CLEAN_UP_DELETES.contains(&line.as_str()));
    let rows = |lines: &[String]| {
        lines
            .iter()
            .map(|line| div().text_sm().child(line.clone()))
            .collect::<Vec<_>>()
    };
    window.open_dialog(cx, move |dialog, _, _| {
        let on_confirm = on_confirm.clone();
        dialog
            .title(format!("Move \u{201c}{task_title}\u{201d} to {column}?"))
            .w(px(520.))
            .child(
                v_flex()
                    .gap_2()
                    .child("This deletes for good:")
                    .children(rows(&deleted))
                    .when(!warnings.is_empty(), |this| {
                        this.child("Warning:").children(rows(&warnings))
                    }),
            )
            .footer(cancel_ok_footer(
                Button::new("clean-up").label("Delete and move").danger(),
            ))
            .on_ok(move |_, window, cx| {
                on_confirm(window, cx);
                true
            })
    });
}

pub fn open_cleanup_dialog(
    workspace_name: String,
    report: CleanupReport,
    window: &mut Window,
    cx: &mut App,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let on_ok = Rc::new(on_ok);
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_ok = on_ok.clone();
        dialog
            .title(format!("Clean up {workspace_name}"))
            .w(px(560.))
            .child(cleanup_list(&report, cx))
            .footer(cancel_ok_footer(
                Button::new("remove").label("Remove").danger(),
            ))
            .on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
    });
}

fn cleanup_list(report: &CleanupReport, cx: &App) -> impl IntoElement {
    let section = |heading: &'static str, items: &[CleanupItem]| {
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(heading),
            )
            .children(items.iter().map(|item| div().text_sm().child(item.label())))
    };
    v_flex()
        .id("cleanup-list")
        .gap_3()
        .max_h(px(400.))
        .overflow_y_scroll()
        .child(section("Will remove", &report.removed))
        .when(!report.kept.is_empty(), |this| {
            this.child(section("Kept", &report.kept))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsaved(uncommitted: usize, unpushed: usize, not_on_default: usize) -> UnsavedWork {
        UnsavedWork {
            uncommitted,
            unpushed,
            not_on_default,
        }
    }

    fn added_lines(lines: &[String], base: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter(|line| !base.contains(line))
            .cloned()
            .collect()
    }

    #[test]
    fn clean_up_lines_warn_about_uncommitted_unpushed_and_not_on_default_work() {
        let base = clean_up_lines(&Ok(UnsavedWork::default()), "trunk");

        let lines = clean_up_lines(&Ok(unsaved(2, 3, 4)), "trunk");

        let warnings = added_lines(&lines, &base);
        assert_eq!(warnings.len(), 3, "one warning per kind: {lines:?}");
        assert!(
            warnings.iter().any(|line| line.contains('2')),
            "the uncommitted count: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|line| line.contains('3')),
            "the unpushed count: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|line| line.contains('4') && line.contains("trunk")),
            "the not-on-default count with the default branch: {warnings:?}"
        );
        for (work, kind) in [
            (unsaved(5, 0, 0), "uncommitted"),
            (unsaved(0, 5, 0), "unpushed"),
            (unsaved(0, 0, 5), "not on default"),
        ] {
            let warnings = added_lines(&clean_up_lines(&Ok(work), "trunk"), &base);
            assert_eq!(warnings.len(), 1, "only the {kind} warning: {warnings:?}");
            assert!(warnings[0].contains('5'), "the {kind} count: {warnings:?}");
        }
    }

    #[test]
    fn clean_up_lines_have_no_warning_without_unsaved_work() {
        let lines = clean_up_lines(&Ok(UnsavedWork::default()), "trunk");

        let text = lines.join("\n").to_lowercase();
        for deleted in [
            "worktree", "branch", "remote", "plan", "review", "session", "task",
        ] {
            assert!(text.contains(deleted), "says {deleted} goes: {lines:?}");
        }
        assert!(
            text.contains("merge request") || text.contains("mr"),
            "says the open MR goes: {lines:?}"
        );
        assert!(
            !text.contains(|c: char| c.is_ascii_digit()),
            "no counts without unsaved work: {lines:?}"
        );
        assert!(
            !text.contains("trunk"),
            "no default branch warning: {lines:?}"
        );
    }

    #[test]
    fn clean_up_lines_say_when_unsaved_work_could_not_be_checked() {
        let base = clean_up_lines(&Ok(UnsavedWork::default()), "trunk");

        let lines = clean_up_lines(&Err("git failed".to_string()), "trunk");

        let added = added_lines(&lines, &base);
        assert_eq!(added.len(), 1, "one line instead of warnings: {lines:?}");
        assert!(
            added[0].contains("Could not check for unsaved work"),
            "says the check failed: {added:?}"
        );
    }
}
