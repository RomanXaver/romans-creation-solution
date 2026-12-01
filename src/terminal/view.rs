use std::borrow::Cow;
use std::ops::Range;
use std::process::ExitStatus;
use std::time::Duration;

use alacritty_terminal::event::Event;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::Point;
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use futures::channel::mpsc::UnboundedReceiver;
use futures::{FutureExt as _, StreamExt as _, select_biased};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    Bounds, ClipboardItem, Context, EventEmitter, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Render, ScrollEvent, Styled as _, Subscription, Task,
    TouchPhase, Window, div, px,
};

use super::backend::{Backend, TermLock, command_input};
use super::bounds::TerminalBounds;
use super::colors::Palette;
use super::element::TerminalElement;
use super::mappings::keys::to_esc_str;
use super::mappings::mouse::{
    alt_scroll, grid_point, grid_point_and_side, mouse_button_report, mouse_moved_report,
    scroll_report,
};
use super::mappings::paste::paste_bytes;

const EVENT_BATCH_WINDOW: Duration = Duration::from_millis(4);
const MAX_EVENT_BATCH: usize = 100;
const SELECTION_DRAG_THRESHOLD: f64 = 3.;
const MAX_DRAG_SCROLL_LINES: i32 = 3;
const DEFAULT_TITLE: &str = "Terminal";

pub enum TerminalViewEvent {
    TitleChanged,
    Exited,
}

pub struct TerminalView {
    backend: Backend,
    focus_handle: FocusHandle,
    title: Option<String>,
    title_override: Option<String>,
    pending_command: Option<String>,
    child_exit: Option<ExitStatus>,
    input_sent: bool,
    bounds: Option<TerminalBounds>,
    selecting: bool,
    mouse_down_position: Option<gpui_kit::Point<Pixels>>,
    last_mouse_point: Option<Point>,
    scroll_px: Pixels,
    marked_text: Option<String>,
    _event_loop: Task<()>,
    _focus_subscriptions: [Subscription; 2],
}

impl EventEmitter<TerminalViewEvent> for TerminalView {}

impl TerminalView {
    pub fn new(
        backend: Backend,
        events: UnboundedReceiver<Event>,
        title_override: Option<String>,
        pending_command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let focus_in = cx.on_focus_in(&focus_handle, window, |this, _, cx| this.focus_in(cx));
        let focus_out = cx.on_focus_out(&focus_handle, window, |this, _, _, cx| this.focus_out(cx));
        Self {
            backend,
            focus_handle,
            title: None,
            title_override,
            pending_command,
            child_exit: None,
            input_sent: false,
            bounds: None,
            selecting: false,
            mouse_down_position: None,
            last_mouse_point: None,
            scroll_px: px(0.),
            marked_text: None,
            _event_loop: Self::spawn_event_loop(events, cx),
            _focus_subscriptions: [focus_in, focus_out],
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub fn title(&self) -> &str {
        self.title_override
            .as_deref()
            .or(self.title.as_deref())
            .unwrap_or(DEFAULT_TITLE)
    }

    pub(super) fn term(&self) -> &TermLock {
        self.backend.term()
    }

    pub(super) fn marked_text(&self) -> Option<&str> {
        self.marked_text.as_deref()
    }

    pub(super) fn is_selecting(&self) -> bool {
        self.selecting
    }

    pub(super) fn set_bounds(&mut self, bounds: TerminalBounds) {
        self.bounds = Some(bounds);
        self.backend.resize(bounds.grid_size());
    }

    fn spawn_event_loop(mut events: UnboundedReceiver<Event>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.process_event(event, cx))
                    .is_err()
                {
                    return;
                }

                loop {
                    let mut batch = Vec::new();
                    let mut wakeup = false;
                    let mut timer = cx.background_executor().timer(EVENT_BATCH_WINDOW).fuse();
                    loop {
                        select_biased! {
                            _ = timer => break,
                            event = events.next() => match event {
                                Some(Event::Wakeup) => wakeup = true,
                                Some(event) => {
                                    batch.push(event);
                                    if batch.len() > MAX_EVENT_BATCH {
                                        break;
                                    }
                                }
                                None => break,
                            },
                        }
                    }

                    if batch.is_empty() && !wakeup {
                        break;
                    }

                    let processed = this.update(cx, |this, cx| {
                        if wakeup {
                            this.process_event(Event::Wakeup, cx);
                        }
                        for event in batch {
                            this.process_event(event, cx);
                        }
                    });
                    if processed.is_err() {
                        return;
                    }
                }
            }
        })
    }

    fn process_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Wakeup => {
                if let Some(command) = self.pending_command.take() {
                    self.backend.write(command_input(&command));
                }
                cx.notify();
            }
            Event::Title(title) => {
                self.title = Some(title);
                cx.emit(TerminalViewEvent::TitleChanged);
            }
            Event::ResetTitle => {
                self.title = None;
                cx.emit(TerminalViewEvent::TitleChanged);
            }
            Event::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text))
            }
            Event::ClipboardLoad(_, format) => {
                let text = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                self.backend.write(format(&text).into_bytes());
            }
            Event::ColorRequest(index, format) => {
                let override_color = self.term().lock().colors()[index];
                let color = override_color.unwrap_or_else(|| {
                    Palette::from_theme(crate::theme::current(cx)).rgb_at(index)
                });
                self.backend.write(format(color).into_bytes());
            }
            Event::PtyWrite(text) => self.backend.write(text.into_bytes()),
            Event::TextAreaSizeRequest(format) => {
                let size = self.backend.size().window_size();
                self.backend.write(format(size).into_bytes());
            }
            Event::ChildExit(status) => self.child_exit = Some(status),
            Event::Exit => {
                if should_close(self.child_exit, self.input_sent) {
                    cx.emit(TerminalViewEvent::Exited);
                }
                cx.notify();
            }
            Event::MouseCursorDirty | Event::CursorBlinkingChange | Event::Bell => {}
        }
    }

    fn mode(&self) -> TermMode {
        *self.term().lock().mode()
    }

    fn input(&mut self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.input_sent = true;
        {
            let mut term = self.term().lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.backend.write(bytes);
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers == Modifiers::command() {
            match keystroke.key.as_str() {
                "c" => self.copy(cx),
                "v" => self.paste(cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }

        if event.prefer_character_input && keystroke.key_char.is_some() {
            return;
        }

        if let Some(esc) = to_esc_str(keystroke, self.mode(), false) {
            self.input(esc.into_owned().into_bytes());
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self.term().lock().selection_to_string();
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let bytes = paste_bytes(&text, self.mode());
        self.input(bytes);
        cx.notify();
    }

    fn focus_in(&mut self, cx: &mut Context<Self>) {
        let focus_reports = {
            let mut term = self.term().lock();
            term.is_focused = true;
            term.mode().contains(TermMode::FOCUS_IN_OUT)
        };
        if focus_reports {
            self.backend.write(b"\x1b[I".as_slice());
        }
        cx.notify();
    }

    fn focus_out(&mut self, cx: &mut Context<Self>) {
        let focus_reports = {
            let mut term = self.term().lock();
            term.is_focused = false;
            term.mode().contains(TermMode::FOCUS_IN_OUT)
        };
        if focus_reports {
            self.backend.write(b"\x1b[O".as_slice());
        }
        cx.notify();
    }

    pub(super) fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        self.input(text.to_string().into_bytes());
        cx.notify();
    }

    pub(super) fn set_marked_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.marked_text = (!text.is_empty()).then(|| text.to_string());
        cx.notify();
    }

    pub(super) fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.marked_text.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn marked_text_range(&self) -> Option<Range<usize>> {
        self.marked_text
            .as_ref()
            .map(|text| 0..text.encode_utf16().count())
    }

    pub(super) fn mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(bounds) = self.bounds else {
            return;
        };
        let position = event.position - bounds.bounds.origin;
        let term_lock = self.term().clone();
        let mut term = term_lock.lock();
        let mode = *term.mode();
        let display_offset = term.grid().display_offset();

        if mouse_mode(event.modifiers.shift, mode) {
            drop(term);
            let point = grid_point(position, bounds, display_offset);
            if let Some(bytes) =
                mouse_button_report(point, event.button, event.modifiers, true, mode)
            {
                self.backend.write(bytes);
            }
            return;
        }

        if event.button != MouseButton::Left {
            return;
        }
        self.mouse_down_position = Some(event.position);
        let (point, side) = grid_point_and_side(position, bounds, display_offset);
        let selection_type = match event.click_count {
            1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => return,
        };

        match term.selection.as_mut() {
            Some(selection) if selection_type == SelectionType::Simple && event.modifiers.shift => {
                selection.update(point, side);
            }
            _ => term.selection = Some(Selection::new(selection_type, point, side)),
        }
        cx.notify();
    }

    pub(super) fn mouse_drag(
        &mut self,
        event: &MouseMoveEvent,
        region: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.bounds else {
            return;
        };
        let term_lock = self.term().clone();
        let mut term = term_lock.lock();
        let mode = *term.mode();
        if mouse_mode(event.modifiers.shift, mode) {
            return;
        }
        if !self.selecting
            && self
                .mouse_down_position
                .is_some_and(|down| (event.position - down).magnitude() <= SELECTION_DRAG_THRESHOLD)
        {
            return;
        }

        self.selecting = true;
        let position = event.position - bounds.bounds.origin;
        let (point, side) = grid_point_and_side(position, bounds, term.grid().display_offset());
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side);
        }
        if !mode.contains(TermMode::ALT_SCREEN)
            && let Some(lines) = drag_scroll_lines(event.position, region, bounds.line_height)
        {
            term.scroll_display(Scroll::Delta(lines));
        }
        cx.notify();
    }

    pub(super) fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Context<Self>) {
        let Some(bounds) = self.bounds else {
            return;
        };
        let (mode, display_offset) = {
            let term = self.term().lock();
            (*term.mode(), term.grid().display_offset())
        };
        if !mouse_mode(event.modifiers.shift, mode) {
            return;
        }
        let point = grid_point(
            event.position - bounds.bounds.origin,
            bounds,
            display_offset,
        );
        if self.last_mouse_point == Some(point) {
            return;
        }
        self.last_mouse_point = Some(point);
        if let Some(bytes) = mouse_moved_report(point, event.pressed_button, event.modifiers, mode)
        {
            self.backend.write(bytes);
        }
    }

    pub(super) fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        self.selecting = false;
        self.last_mouse_point = None;
        self.mouse_down_position = None;
        let Some(bounds) = self.bounds else {
            return;
        };
        let (mode, display_offset) = {
            let term = self.term().lock();
            (*term.mode(), term.grid().display_offset())
        };
        if mouse_mode(event.modifiers.shift, mode) {
            let point = grid_point(
                event.position - bounds.bounds.origin,
                bounds,
                display_offset,
            );
            if let Some(bytes) =
                mouse_button_report(point, event.button, event.modifiers, false, mode)
            {
                self.backend.write(bytes);
            }
        }
        cx.notify();
    }

    pub(super) fn scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(bounds) = self.bounds else {
            return;
        };
        let Some(lines) = self.scroll_lines(event, bounds) else {
            return;
        };
        if lines == 0 {
            return;
        }

        let term_lock = self.term().clone();
        let mut term = term_lock.lock();
        let mode = *term.mode();
        if mouse_mode(event.modifiers.shift, mode) {
            let point = grid_point(
                event.position - bounds.bounds.origin,
                bounds,
                term.grid().display_offset(),
            );
            drop(term);
            for report in scroll_report(point, lines, event, mode)
                .into_iter()
                .flatten()
            {
                self.backend.write(report);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
            && !event.modifiers.shift
        {
            drop(term);
            self.backend.write(alt_scroll(lines));
        } else {
            term.scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }

    fn scroll_lines(&mut self, event: &ScrollEvent, bounds: TerminalBounds) -> Option<i32> {
        let line_height = bounds.line_height;
        match event.touch_phase {
            TouchPhase::Started => {
                self.scroll_px = px(0.);
                None
            }
            TouchPhase::Moved => {
                let old_offset = (self.scroll_px / line_height) as i32;
                self.scroll_px += event.delta.pixel_delta(line_height).y;
                let new_offset = (self.scroll_px / line_height) as i32;
                self.scroll_px =
                    px(f32::from(self.scroll_px) % f32::from(bounds.bounds.size.height));
                Some(new_offset - old_offset)
            }
            TouchPhase::Ended | TouchPhase::Cancelled => None,
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        div()
            .size_full()
            .pl_2()
            .pt_1()
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::key_down))
            .child(TerminalElement::new(
                cx.entity(),
                self.focus_handle.clone(),
                focused,
            ))
    }
}

fn mouse_mode(shift: bool, mode: TermMode) -> bool {
    mode.intersects(TermMode::MOUSE_MODE) && !shift
}

fn drag_scroll_lines(
    position: gpui_kit::Point<Pixels>,
    region: Bounds<Pixels>,
    line_height: Pixels,
) -> Option<i32> {
    let top = region.origin.y;
    let bottom = region.bottom_left().y;
    let lines = if position.y < top {
        (f32::from(top - position.y).powf(1.1) / f32::from(line_height)).ceil() as i32
    } else if position.y > bottom {
        -(f32::from(position.y - bottom).powf(1.1) / f32::from(line_height)).ceil() as i32
    } else {
        return None;
    };
    Some(lines.clamp(-MAX_DRAG_SCROLL_LINES, MAX_DRAG_SCROLL_LINES))
}

pub fn should_close(child_exit: Option<ExitStatus>, input_sent: bool) -> bool {
    input_sent || child_exit.is_none_or(|status| status.success())
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;

    #[test]
    fn closes_when_shell_exits_cleanly_or_after_user_input() {
        let failed = ExitStatus::from_raw(1 << 8);
        let succeeded = ExitStatus::from_raw(0);

        assert!(should_close(Some(succeeded), false));
        assert!(should_close(None, false));
        assert!(should_close(Some(failed), true));
        assert!(!should_close(Some(failed), false));
    }
}
