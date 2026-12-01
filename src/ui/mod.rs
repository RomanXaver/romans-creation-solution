use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::{
    AnyElement, App, Context, FocusHandle, IntoElement as _, ParentElement as _, SharedString,
    Styled, Window, div,
};

use crate::theme;

pub mod agent_view;
pub mod app_view;
pub mod board_view;
pub mod dialogs;
pub mod diff_pane;
pub mod editor_view;
pub mod git_view;
pub mod inbox_view;
pub mod mr_view;
pub mod settings_view;
pub mod sidebar;
pub mod stage_panel;
pub mod state;
pub mod status_bar;
pub mod task_view;
pub mod thread_view;

pub fn notify_error(message: String, window: &mut Window, cx: &mut App) {
    log::error!("{message}");
    window.push_notification(Notification::error(message), cx);
}

pub fn show_error<V: 'static>(
    slot: &mut Option<SharedString>,
    message: String,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    *slot = Some(message.clone().into());
    notify_error(message, window, cx);
    cx.notify();
}

pub fn muted(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

pub fn error_banner(error: SharedString, cx: &App) -> AnyElement {
    div()
        .flex_none()
        .px_4()
        .py_1()
        .text_sm()
        .truncate()
        .text_color(cx.theme().danger)
        .child(error)
        .into_any_element()
}

pub trait Glow: Styled + Sized {
    fn glow(self, cx: &App) -> Self {
        match theme::glow(cx) {
            Some(shadow) => self.shadow(vec![shadow]),
            None => self,
        }
    }

    fn focus_glow(self, focus: &FocusHandle, window: &Window, cx: &App) -> Self {
        if !focus.is_focused(window) {
            return self;
        }
        self.glow(cx)
    }
}

impl<T: Styled> Glow for T {}
