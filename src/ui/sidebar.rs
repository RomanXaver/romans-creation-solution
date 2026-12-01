use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::sidebar::{Sidebar, SidebarItem as _, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, Theme, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, Entity, Hsla, IntoElement, ParentElement as _, Styled as _, Window, div, px};

use crate::agents::hub::{AgentHub, TaskAgentStatus};

use crate::model::{AppState, Selection, Task, TaskKind, Workspace};
use crate::ui::app_view::AppView;

pub fn render_sidebar(
    state: &AppState,
    needs_you: usize,
    hub: &Entity<AgentHub>,
    view: &Entity<AppView>,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    let selection = state.selection.as_ref();
    let needs_you = SidebarMenu::new().child(
        SidebarMenuItem::new("Needs you")
            .icon(IconName::Inbox)
            .active(selection == Some(&Selection::NeedsYou))
            .suffix(move |_, cx| {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(needs_you.to_string())
            })
            .on_click(select_handler(view, Selection::NeedsYou)),
    );
    let workspaces: Vec<SidebarMenu> = state
        .workspaces
        .iter()
        .enumerate()
        .map(|(ix, workspace)| workspace_menu(ix, workspace, selection, view, hub.read(cx), cx))
        .collect();
    let settings = SidebarMenu::new().child(
        SidebarMenuItem::new("Settings")
            .icon(IconName::Settings)
            .active(selection == Some(&Selection::Settings))
            .on_click(select_handler(view, Selection::Settings)),
    );

    Sidebar::new("sidebar")
        .collapsible(false)
        .w(px(260.))
        .header(header(view, cx))
        .child(needs_you)
        .children(workspaces)
        .footer(
            div()
                .w_full()
                .child(settings.render("settings", window, cx)),
        )
}

fn header(view: &Entity<AppView>, cx: &App) -> impl IntoElement + use<> {
    let view = view.clone();
    h_flex()
        .w_full()
        .justify_between()
        .text_xs()
        .text_color(cx.theme().sidebar_foreground.opacity(0.7))
        .child("Workspaces")
        .child(
            Button::new("add-workspace")
                .icon(IconName::Plus)
                .ghost()
                .xsmall()
                .tooltip("Add workspace (\u{2318}O)")
                .on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| this.prompt_add_workspace(window, cx));
                }),
        )
}

fn workspace_menu(
    ix: usize,
    workspace: &Workspace,
    selection: Option<&Selection>,
    view: &Entity<AppView>,
    hub: &AgentHub,
    cx: &App,
) -> SidebarMenu {
    let id = workspace.id;
    let row = SidebarMenuItem::new(workspace.name.clone())
        .icon(if workspace.expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
        .on_click({
            let view = view.clone();
            move |_, _, cx| view.update(cx, |this, cx| this.toggle_expanded(id, cx))
        })
        .suffix({
            let view = view.clone();
            move |_, _| {
                let view = view.clone();
                Button::new(("add-task", ix))
                    .icon(IconName::Plus)
                    .ghost()
                    .xsmall()
                    .tooltip("New task (\u{2318}N)")
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        view.update(cx, |this, cx| this.open_new_task(id, window, cx));
                    })
            }
        })
        .context_menu({
            let view = view.clone();
            move |menu, _, _| {
                let cleanup = view.clone();
                let remove = view.clone();
                menu.item(
                    PopupMenuItem::new("Clean up\u{2026}").on_click(move |_, window, cx| {
                        cleanup.update(cx, |this, cx| this.open_cleanup(id, window, cx));
                    }),
                )
                .item(PopupMenuItem::new("Remove workspace").danger().on_click(
                    move |_, window, cx| {
                        remove.update(cx, |this, cx| this.remove_workspace(id, window, cx));
                    },
                ))
            }
        });
    if !workspace.expanded {
        return SidebarMenu::new().child(row);
    }
    let board = Selection::Board(id);
    let merge_requests = Selection::MergeRequests(id);
    let children = [
        child_item("Board", IconName::LayoutDashboard, board, selection, view),
        child_item(
            "Merge requests",
            IconName::Network,
            merge_requests,
            selection,
            view,
        ),
    ]
    .into_iter()
    .chain(
        workspace
            .tasks
            .iter()
            .filter(|task| !task.archived)
            .map(|task| {
                let dot = hub
                    .task_status(task.id, cx)
                    .map(|status| status_dot_color(status, cx.theme()));
                task_item(workspace, task, dot, selection, view)
            }),
    );
    SidebarMenu::new().child(row).children(children)
}

fn child_item(
    label: &'static str,
    icon: IconName,
    target: Selection,
    selection: Option<&Selection>,
    view: &Entity<AppView>,
) -> SidebarMenuItem {
    SidebarMenuItem::new(label)
        .icon(icon)
        .pl_6()
        .active(selection == Some(&target))
        .on_click(select_handler(view, target))
}

fn task_item(
    workspace: &Workspace,
    task: &Task,
    dot: Option<Hsla>,
    selection: Option<&Selection>,
    view: &Entity<AppView>,
) -> SidebarMenuItem {
    let target = Selection::Task(workspace.id, task.id);
    let icon = match task.kind {
        TaskKind::Main => IconName::Folder,
        TaskKind::Feature | TaskKind::Review { .. } => IconName::SquareTerminal,
    };
    let stage = match task.kind {
        TaskKind::Feature => task.stage.clone(),
        TaskKind::Main | TaskKind::Review { .. } => None,
    };
    let item = SidebarMenuItem::new(task.title.clone())
        .icon(icon)
        .pl_6()
        .active(selection == Some(&target))
        .on_click(select_handler(view, target))
        .when(dot.is_some() || stage.is_some(), |item| {
            item.suffix(move |_, cx| {
                h_flex()
                    .gap_1p5()
                    .when_some(stage.clone(), |this, stage| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(stage),
                        )
                    })
                    .when_some(dot, |this, color| {
                        this.child(div().size_2().rounded_full().bg(color))
                    })
            })
        });
    if task.kind == TaskKind::Main {
        return item;
    }
    let view = view.clone();
    let (workspace, task) = (workspace.id, task.id);
    item.context_menu(move |menu, _, _| {
        let view = view.clone();
        menu.item(
            PopupMenuItem::new("Archive\u{2026}").on_click(move |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.open_archive(workspace, task, window, cx)
                });
            }),
        )
    })
}

fn select_handler(
    view: &Entity<AppView>,
    target: Selection,
) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_, window, cx| {
        view.update(cx, |this, cx| this.select(target.clone(), window, cx));
    }
}

pub fn status_dot_color(status: TaskAgentStatus, theme: &Theme) -> Hsla {
    match status {
        TaskAgentStatus::Working => theme.info,
        TaskAgentStatus::WaitingForYou => theme.warning,
        TaskAgentStatus::Done => theme.success,
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use crate::theme::{builtin_themes, gpui_config};

    #[test]
    fn each_agent_status_has_its_own_dot_color() {
        let palette = builtin_themes()[2].light;
        let mut theme = Theme::default();
        theme.apply_config(&Rc::new(gpui_config("Test", &palette)));

        let colors = [
            TaskAgentStatus::Working,
            TaskAgentStatus::WaitingForYou,
            TaskAgentStatus::Done,
        ]
        .map(|status| status_dot_color(status, &theme));

        assert_eq!(colors, [theme.info, theme.warning, theme.success]);
        assert!(colors[0] != colors[1] && colors[1] != colors[2] && colors[0] != colors[2]);
    }
}
