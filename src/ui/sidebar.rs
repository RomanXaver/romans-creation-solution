use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::sidebar::{Sidebar, SidebarItem, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Collapsible, IconName, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::agents::hub::{AgentHub, TaskAgentStatus};

use crate::model::{AppState, Selection, TaskId, TaskKind, Workspace, WorkspaceId};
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
    let top = SidebarMenu::new().children([
        SidebarMenuItem::new("Terminal")
            .icon(IconName::SquareTerminal)
            .active(selection == Some(&Selection::Terminal))
            .on_click(select_handler(view, Selection::Terminal)),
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
    ]);
    let workspaces: Vec<WorkspaceBlock> = state
        .workspaces
        .iter()
        .enumerate()
        .map(|(ix, workspace)| workspace_block(ix, workspace, selection, view, hub.read(cx), cx))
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
        .child(WorkspaceBlock {
            menu: top,
            work: None,
        })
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

#[derive(Clone)]
struct WorkspaceBlock {
    menu: SidebarMenu,
    work: Option<WorkSection>,
}

#[derive(Clone)]
struct WorkSection {
    workspace: WorkspaceId,
    worktrees: Vec<WorktreeCard>,
    view: Entity<AppView>,
}

#[derive(Clone)]
struct WorktreeCard {
    task: TaskId,
    main: bool,
    title: String,
    branch: Option<String>,
    stage: Option<String>,
    dot: Option<Hsla>,
    active: bool,
}

impl Collapsible for WorkspaceBlock {
    fn collapsed(self, _: bool) -> Self {
        self
    }

    fn is_collapsed(&self) -> bool {
        false
    }
}

impl SidebarItem for WorkspaceBlock {
    fn render(
        self,
        id: impl Into<ElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        let id = id.into();
        let menu = SidebarItem::render(
            self.menu,
            ElementId::NamedChild(id.clone().into(), "menu".into()),
            window,
            cx,
        );
        v_flex()
            .id(id)
            .gap_2()
            .child(menu)
            .when_some(self.work, |this, work| this.child(work.render(cx)))
    }
}

impl WorkSection {
    fn render(self, cx: &App) -> impl IntoElement + use<> {
        let workspace = self.workspace;
        let view = self.view;
        v_flex()
            .gap_1p5()
            .child(
                div()
                    .pl_6()
                    .text_xs()
                    .text_color(cx.theme().sidebar_foreground.opacity(0.7))
                    .child("Work"),
            )
            .children(
                self.worktrees
                    .into_iter()
                    .enumerate()
                    .map(|(ix, card)| card.render(ix, workspace, &view, cx)),
            )
    }
}

impl WorktreeCard {
    fn render(
        self,
        ix: usize,
        workspace: WorkspaceId,
        view: &Entity<AppView>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let target = Selection::Task(workspace, self.task);
        let details = self.branch.is_some() || self.stage.is_some();
        let card = v_flex()
            .id(("worktree", ix))
            .ml_4()
            .px_2()
            .py_1p5()
            .gap_0p5()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.sidebar_border)
            .text_sm()
            .cursor_pointer()
            .map(|this| {
                if self.active {
                    this.font_medium()
                        .bg(theme.tokens.sidebar_accent)
                        .text_color(theme.sidebar_accent_foreground)
                } else {
                    this.hover(|this| {
                        this.bg(theme.sidebar_accent.opacity(0.8))
                            .text_color(theme.sidebar_accent_foreground)
                    })
                }
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(div().flex_1().truncate().child(self.title))
                    .when_some(self.dot, |this, color| {
                        this.child(div().flex_shrink_0().size_2().rounded_full().bg(color))
                    }),
            )
            .when(details, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .text_xs()
                        .font_normal()
                        .text_color(theme.muted_foreground)
                        .child(div().flex_1().truncate().children(self.branch))
                        .children(self.stage.map(|stage| div().flex_shrink_0().child(stage))),
                )
            })
            .on_click(select_handler(view, target));
        if self.main {
            return card.into_any_element();
        }
        let view = view.clone();
        let task = self.task;
        card.context_menu(move |menu, _, _| {
            let archive = view.clone();
            let delete = view.clone();
            menu.item(
                PopupMenuItem::new("Archive\u{2026}").on_click(move |_, window, cx| {
                    archive.update(cx, |this, cx| {
                        this.open_archive(workspace, task, window, cx)
                    });
                }),
            )
            .item(
                PopupMenuItem::new("Delete\u{2026}")
                    .danger()
                    .on_click(move |_, window, cx| {
                        delete.update(cx, |this, cx| this.open_delete(workspace, task, window, cx));
                    }),
            )
        })
        .into_any_element()
    }
}

fn workspace_block(
    ix: usize,
    workspace: &Workspace,
    selection: Option<&Selection>,
    view: &Entity<AppView>,
    hub: &AgentHub,
    cx: &App,
) -> WorkspaceBlock {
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
        return WorkspaceBlock {
            menu: SidebarMenu::new().child(row),
            work: None,
        };
    }
    let board = Selection::Board(id);
    let merge_requests = Selection::MergeRequests(id);
    let menu = SidebarMenu::new().children([
        row,
        child_item("Board", IconName::LayoutDashboard, board, selection, view),
        child_item(
            "Merge requests",
            IconName::Network,
            merge_requests,
            selection,
            view,
        ),
    ]);
    let worktrees = workspace
        .tasks
        .iter()
        .filter(|task| !task.archived)
        .map(|task| WorktreeCard {
            task: task.id,
            main: task.kind == TaskKind::Main,
            title: task.title.clone(),
            branch: task.branch.clone(),
            stage: match task.kind {
                TaskKind::Feature => task.stage.clone(),
                TaskKind::Main | TaskKind::Review { .. } => None,
            },
            dot: hub
                .task_status(task.id, cx)
                .map(|status| status_dot_color(status, cx.theme())),
            active: selection == Some(&Selection::Task(id, task.id)),
        })
        .collect();
    WorkspaceBlock {
        menu,
        work: Some(WorkSection {
            workspace: id,
            worktrees,
            view: view.clone(),
        }),
    }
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
