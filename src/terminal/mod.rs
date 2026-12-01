use std::collections::HashMap;
use std::path::PathBuf;

mod backend;
mod bounds;
mod colors;
mod element;
mod mappings;
mod view;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _,
};

use crate::actions::{CloseTerminalTab, NewTerminalTab};
use backend::Backend;
use view::{TerminalView, TerminalViewEvent};

struct TerminalTab {
    view: Entity<TerminalView>,
    _subscription: Subscription,
}

pub struct TerminalPanel {
    focus_handle: FocusHandle,
    cwd: PathBuf,
    env: HashMap<String, String>,
    tabs: Vec<TerminalTab>,
    active: usize,
}

impl TerminalPanel {
    pub fn new(
        cwd: PathBuf,
        env: HashMap<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            cwd,
            env,
            tabs: Vec::new(),
            active: 0,
        };
        panel.open_tab(None, None, window, cx);
        panel
    }

    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(None, None, window, cx);
    }

    pub fn run_in_new_tab(
        &mut self,
        title: String,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_tab(Some(title), Some(command), window, cx);
    }

    fn open_tab(
        &mut self,
        title: Option<String>,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (backend, events) = match Backend::spawn(None, self.cwd.clone(), self.env.clone()) {
            Ok(spawned) => spawned,
            Err(err) => {
                log::error!("failed to start terminal in {}: {err}", self.cwd.display());
                return;
            }
        };
        let had_focus = self.focus_handle.contains_focused(window, cx);
        let view = cx.new(|cx| TerminalView::new(backend, events, title, command, window, cx));
        let subscription = cx.subscribe_in(&view, window, Self::on_terminal_event);
        self.tabs.push(TerminalTab {
            view,
            _subscription: subscription,
        });
        self.active = self.tabs.len() - 1;
        if had_focus {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn on_terminal_event(
        &mut self,
        view: &Entity<TerminalView>,
        event: &TerminalViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalViewEvent::TitleChanged => cx.notify(),
            TerminalViewEvent::Exited => {
                if let Some(index) = self.tabs.iter().position(|tab| &tab.view == view) {
                    self.close_tab(index, window, cx);
                }
            }
        }
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.active = index;
        self.focus_active(window, cx);
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.focus_handle.contains_focused(window, cx);
        self.tabs.remove(index);
        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        if had_focus {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        let handle = self.focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        TabBar::new("terminal-tabs")
            .selected_index(self.active)
            .on_click(
                cx.listener(|this, index: &usize, window, cx| this.activate(*index, window, cx)),
            )
            .children(
                self.tabs
                    .iter()
                    .map(|tab| Tab::new().label(tab.view.read(cx).title().to_string())),
            )
            .suffix(
                Button::new("new-terminal-tab")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx))),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Button::new("new-terminal")
                    .icon(IconName::Plus)
                    .label("New terminal")
                    .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx))),
            )
    }
}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.tabs
            .get(self.active)
            .map(|tab| tab.view.read(cx).focus_handle().clone())
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_view = self.tabs.get(self.active).map(|tab| tab.view.clone());
        div()
            .key_context("TerminalPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &NewTerminalTab, window, cx| this.new_tab(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTerminalTab, window, cx| {
                if !this.tabs.is_empty() {
                    this.close_tab(this.active, window, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .when(!self.tabs.is_empty(), |this| {
                this.child(self.render_tab_bar(cx))
            })
            .child(div().flex_1().min_h_0().map(|this| match active_view {
                Some(view) => this.child(view),
                None => this.child(self.render_empty_state(cx)),
            }))
    }
}
