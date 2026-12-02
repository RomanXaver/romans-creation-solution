use gpui_kit::component::tab::TabBar;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Entity, FontWeight, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div,
};

use crate::model::{Task, View};
use crate::stages::diagram;
use crate::terminal::TerminalPanel;
use crate::ui::agent_view::AgentView;
use crate::ui::editor_view::EditorView;
use crate::ui::git_view::GitView;
use crate::ui::workflow_view::WorkflowView;

const VIEWS: [(View, &str); 5] = [
    (View::Agent, "Agent"),
    (View::Workflow, "Workflow"),
    (View::Git, "Git"),
    (View::Editor, "Editor"),
    (View::Terminal, "Terminal"),
];

pub fn placeholder(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

pub struct TaskViews {
    pub agent: Option<Entity<AgentView>>,
    pub workflow: Option<Entity<WorkflowView>>,
    pub git: Option<Entity<GitView>>,
    pub editor: Option<Entity<EditorView>>,
    pub terminal: Option<Entity<TerminalPanel>>,
}

pub fn render_task_view(
    task: &Task,
    views: TaskViews,
    on_view: impl Fn(View, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let selected = VIEWS
        .iter()
        .position(|(view, _)| *view == task.view)
        .unwrap_or_default();
    let header = h_flex()
        .flex_shrink_0()
        .h_10()
        .px_4()
        .gap_3()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .truncate()
                .child(task.title.clone()),
        )
        .when_some(task.branch.clone(), |this, branch| {
            this.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(branch),
            )
        })
        .child(div().flex_1())
        .child(
            TabBar::new("task-views")
                .segmented()
                .small()
                .selected_index(selected)
                .on_click(move |ix, window, cx| on_view(VIEWS[*ix].0, window, cx))
                .children(VIEWS.iter().map(|(_, label)| *label)),
        );
    let body = match task.view {
        View::Agent => views.agent.map_or_else(
            || placeholder("The agent is not available", cx),
            IntoElement::into_any_element,
        ),
        View::Workflow if !diagram::has_workflow(task) => {
            placeholder("This task has no workflow", cx)
        }
        View::Workflow => views.workflow.map_or_else(
            || placeholder("The workflow is not available", cx),
            IntoElement::into_any_element,
        ),
        View::Git => views.git.map_or_else(
            || placeholder("Git is not available", cx),
            IntoElement::into_any_element,
        ),
        View::Editor => views.editor.map_or_else(
            || placeholder("The editor is not available", cx),
            IntoElement::into_any_element,
        ),
        View::Terminal => views.terminal.map_or_else(
            || placeholder("Terminal is not available", cx),
            IntoElement::into_any_element,
        ),
    };
    v_flex()
        .size_full()
        .child(header)
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_tab_comes_second() {
        assert_eq!(
            VIEWS,
            [
                (View::Agent, "Agent"),
                (View::Workflow, "Workflow"),
                (View::Git, "Git"),
                (View::Editor, "Editor"),
                (View::Terminal, "Terminal"),
            ]
        );
    }
}
