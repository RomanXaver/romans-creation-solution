use gpui_kit::{Context, EventEmitter, IntoElement, Render, Window, div};

pub enum CommentBoxEvent {
    Submit(String),
}

pub struct CommentBox;

impl CommentBox {
    pub fn new(_placeholder: &'static str, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        todo!()
    }

    pub fn set_posting(&mut self, _posting: bool, _cx: &mut Context<Self>) {
        todo!()
    }

    pub fn clear(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        todo!()
    }
}

impl EventEmitter<CommentBoxEvent> for CommentBox {}

impl Render for CommentBox {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
