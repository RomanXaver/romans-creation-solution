use std::rc::Rc;

use gpui_kit::component::list::ListItem;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, UniformListScrollHandle, Window, div, uniform_list,
};

use crate::git::parse::{Branch, Change, Commit, FileStatus, Stash};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Files,
    Branches,
    Commits,
    Stashes,
}

pub const GLOBAL_HINT: &str = "p pull  P push  f fetch";

pub const PANELS: [Panel; 4] = [
    Panel::Files,
    Panel::Branches,
    Panel::Commits,
    Panel::Stashes,
];

impl Panel {
    pub fn index(self) -> usize {
        PANELS
            .iter()
            .position(|panel| *panel == self)
            .unwrap_or_default()
    }

    fn title(self) -> &'static str {
        match self {
            Panel::Files => "Files",
            Panel::Branches => "Branches",
            Panel::Commits => "Commits",
            Panel::Stashes => "Stash",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Panel::Files => "space stage  a all  d discard  c commit  tab staged/unstaged",
            Panel::Branches => "space checkout  n new  d delete  r rename  m merge",
            Panel::Commits => "enter open diff  t revert",
            Panel::Stashes => "s stash  space apply  g pop  d drop",
        }
    }
}

pub struct Row {
    pub badge: SharedString,
    pub badge_color: Option<Hsla>,
    pub label: SharedString,
    pub detail: SharedString,
}

fn change_letter(change: Change) -> char {
    match change {
        Change::None => ' ',
        Change::Modified => 'M',
        Change::Added => 'A',
        Change::Deleted => 'D',
        Change::Renamed => 'R',
        Change::Copied => 'C',
        Change::TypeChanged => 'T',
        Change::Untracked => '?',
        Change::Conflicted => 'U',
    }
}

fn file_color(file: &FileStatus, cx: &App) -> Hsla {
    let theme = cx.theme();
    if file.staged == Change::Conflicted {
        return theme.danger;
    }
    match (file.staged, file.unstaged) {
        (_, Change::Untracked) => theme.muted_foreground,
        (Change::None, _) => theme.warning,
        (_, Change::None) => theme.success,
        _ => theme.info,
    }
}

pub fn file_row(file: &FileStatus, cx: &App) -> Row {
    let staged = if file.unstaged == Change::Untracked {
        '?'
    } else {
        change_letter(file.staged)
    };
    let detail = file
        .orig_path
        .as_ref()
        .map(|orig| format!("from {orig}"))
        .unwrap_or_default();
    Row {
        badge: format!("{staged}{}", change_letter(file.unstaged)).into(),
        badge_color: Some(file_color(file, cx)),
        label: file.path.clone().into(),
        detail: detail.into(),
    }
}

fn branch_detail(branch: &Branch) -> String {
    let Some(upstream) = &branch.upstream else {
        return String::new();
    };
    let mut parts = Vec::new();
    if branch.ahead > 0 {
        parts.push(format!("\u{2191}{}", branch.ahead));
    }
    if branch.behind > 0 {
        parts.push(format!("\u{2193}{}", branch.behind));
    }
    parts.push(upstream.clone());
    parts.join(" ")
}

pub fn branch_row(branch: &Branch, cx: &App) -> Row {
    Row {
        badge: if branch.current { "*" } else { " " }.into(),
        badge_color: Some(cx.theme().success),
        label: branch.name.clone().into(),
        detail: branch_detail(branch).into(),
    }
}

pub fn commit_row(commit: &Commit) -> Row {
    Row {
        badge: commit.short.clone().into(),
        badge_color: None,
        label: commit.subject.clone().into(),
        detail: commit.author.clone().into(),
    }
}

pub fn stash_row(stash: &Stash) -> Row {
    Row {
        badge: format!("{{{}}}", stash.index).into(),
        badge_color: None,
        label: stash.message.clone().into(),
        detail: SharedString::default(),
    }
}

pub struct PanelView {
    pub panel: Panel,
    pub rows: Vec<Row>,
    pub selected: usize,
    pub active: bool,
    pub scroll: UniformListScrollHandle,
}

pub fn render_panel(
    view: PanelView,
    on_select: impl Fn(Panel, usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let PanelView {
        panel,
        rows,
        selected,
        active,
        scroll,
    } = view;
    let count = rows.len();
    let rows = Rc::new(rows);
    let on_select = Rc::new(on_select);
    let header = h_flex()
        .flex_none()
        .h_8()
        .px_3()
        .gap_2()
        .border_b_1()
        .border_color(cx.theme().border)
        .text_sm()
        .when(active, |this| {
            this.bg(cx.theme().accent)
                .text_color(cx.theme().accent_foreground)
        })
        .child(div().font_weight(FontWeight::MEDIUM).child(format!(
            "{} {}",
            panel.index() + 1,
            panel.title()
        )))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(count.to_string()),
        );
    let list = uniform_list(("git-panel", panel.index()), count, move |range, _, cx| {
        range
            .map(|ix| {
                let row = &rows[ix];
                let on_select = on_select.clone();
                ListItem::new((panel.title(), ix))
                    .h_7()
                    .px_3()
                    .selected(ix == selected)
                    .secondary_selected(active && ix == selected)
                    .child(render_row(row, cx))
                    .on_click(move |_, window, cx| on_select(panel, ix, window, cx))
                    .into_any_element()
            })
            .collect()
    })
    .size_full()
    .track_scroll(&scroll);
    v_flex()
        .flex_1()
        .min_h_0()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(header)
        .child(
            div()
                .id(("git-panel-body", panel.index()))
                .relative()
                .flex_1()
                .min_h_0()
                .child(list)
                .child(Scrollbar::vertical(&scroll)),
        )
        .into_any_element()
}

fn render_row(row: &Row, cx: &App) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .text_sm()
        .child(
            div()
                .flex_none()
                .font_family(cx.theme().mono_font_family.clone())
                .when_some(row.badge_color, |this, color| this.text_color(color))
                .child(row.badge.clone()),
        )
        .child(div().flex_1().min_w_0().truncate().child(row.label.clone()))
        .when(!row.detail.is_empty(), |this| {
            this.child(
                div()
                    .flex_none()
                    .max_w_32()
                    .truncate()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(row.detail.clone()),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(upstream: Option<&str>, ahead: usize, behind: usize) -> Branch {
        Branch {
            name: "main".to_string(),
            current: true,
            upstream: upstream.map(str::to_string),
            ahead,
            behind,
        }
    }

    #[test]
    fn branch_detail_puts_ahead_and_behind_before_the_upstream() {
        assert_eq!(
            branch_detail(&branch(Some("origin/main"), 1, 2)),
            "\u{2191}1 \u{2193}2 origin/main"
        );
        assert_eq!(
            branch_detail(&branch(Some("origin/main"), 0, 3)),
            "\u{2193}3 origin/main"
        );
        assert_eq!(
            branch_detail(&branch(Some("origin/main"), 0, 0)),
            "origin/main"
        );
        assert_eq!(branch_detail(&branch(None, 0, 0)), "");
    }
}
