use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Window,
};

pub enum CommentBoxEvent {
    Submit(String),
}

pub struct CommentBox {
    input: Entity<TextareaState>,
    posting: bool,
    _subscription: Subscription,
}

impl CommentBox {
    pub fn new(placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 12)
                .placeholder(placeholder)
        });
        let subscription = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter {
                secondary: true, ..
            } = event
            {
                this.submit(cx);
            }
        });
        Self {
            input,
            posting: false,
            _subscription: subscription,
        }
    }

    pub fn set_posting(&mut self, posting: bool, cx: &mut Context<Self>) {
        self.posting = posting;
        cx.notify();
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.posting {
            return;
        }
        if let Some(body) = comment_body(&self.input.read(cx).value()) {
            cx.emit(CommentBoxEvent::Submit(body));
        }
    }
}

fn comment_body(text: &str) -> Option<String> {
    let body = text.trim();
    (!body.is_empty()).then(|| body.to_string())
}

impl EventEmitter<CommentBoxEvent> for CommentBox {}

impl Render for CommentBox {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_2()
            .child(Textarea::new(&self.input).disabled(self.posting))
            .child(
                h_flex().justify_end().child(
                    Button::new("post-comment")
                        .label("Comment")
                        .small()
                        .primary()
                        .loading(self.posting)
                        .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_is_trimmed() {
        assert_eq!(
            comment_body("\n  Looks **good**\n\n"),
            Some("Looks **good**".to_string())
        );
    }

    #[test]
    fn an_empty_or_blank_body_is_not_submitted() {
        assert_eq!(comment_body(""), None);
        assert_eq!(comment_body(" \n\t "), None);
    }
}
