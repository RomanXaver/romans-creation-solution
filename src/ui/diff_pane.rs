use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffDecoration, DiffEvent, DiffFile, DiffHoverHighlight,
    DiffLinePosition, DiffLineRange, DiffSide, DiffState,
};
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, Div, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, Window, div,
};

use crate::git::patch::{HunkLine, file_sections, parse_patch};
use crate::theme;
use crate::ui::task_view;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffPaneEvent {
    SelectionChanged(Option<DiffLineRange>),
    LineClicked(DiffLinePosition),
}

const DRAFT_ANNOTATION: &str = "draft-comment";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffNote {
    pub id: SharedString,
    pub position: DiffLinePosition,
    pub title: SharedString,
    pub body: SharedString,
}

pub struct DiffPane {
    state: Entity<DiffState>,
    error: Option<SharedString>,
    notes: Rc<Vec<DiffNote>>,
    note_footers: HashMap<SharedString, AnyView>,
    draft_box: Option<(DiffLinePosition, AnyView)>,
    changes: Vec<DiffLineRange>,
    last_clicked: Option<DiffLinePosition>,
    _subscription: Subscription,
}

impl EventEmitter<DiffPaneEvent> for DiffPane {}

impl DiffPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| DiffState::new([], cx));
        let subscription = cx.subscribe(&state, |_, _, event: &DiffEvent, cx| {
            if let DiffEvent::SelectionChanged(range) = event {
                cx.emit(DiffPaneEvent::SelectionChanged(range.clone()));
                cx.notify();
            }
        });
        Self {
            state,
            error: None,
            notes: Rc::default(),
            note_footers: HashMap::new(),
            draft_box: None,
            changes: Vec::new(),
            last_clicked: None,
            _subscription: subscription,
        }
    }

    pub fn set_patch(&mut self, patch: &str, cx: &mut Context<Self>) {
        let files = match DiffFile::parse(patch) {
            Ok(files) => {
                self.error = None;
                files
            }
            Err(error) => {
                self.error = Some(format!("Could not show the diff: {error}").into());
                Vec::new()
            }
        };
        self.changes = changed_ranges(patch, &files);
        self.last_clicked = None;
        self.state
            .update(cx, |state, cx| state.set_files(files, cx));
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.changes.clear();
        self.last_clicked = None;
        self.state.update(cx, |state, cx| state.set_files([], cx));
        cx.notify();
    }

    pub fn selected_lines(&self, cx: &App) -> Option<DiffLineRange> {
        self.state.read(cx).selected_lines()
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected_lines(cx).is_none() {
            return;
        }
        self.state
            .update(cx, |state, cx| state.set_selected_lines(None, cx));
        cx.emit(DiffPaneEvent::SelectionChanged(None));
    }

    pub fn last_clicked(&self) -> Option<DiffLinePosition> {
        self.last_clicked.clone()
    }

    pub fn set_notes(&mut self, notes: Vec<DiffNote>, cx: &mut Context<Self>) {
        self.notes = Rc::new(notes);
        cx.notify();
    }

    pub fn set_note_footers(
        &mut self,
        footers: HashMap<SharedString, AnyView>,
        cx: &mut Context<Self>,
    ) {
        self.note_footers = footers;
        cx.notify();
    }

    pub fn set_draft_box(
        &mut self,
        draft: Option<(DiffLinePosition, AnyView)>,
        cx: &mut Context<Self>,
    ) {
        self.draft_box = draft;
        cx.notify();
    }

    fn render_diff(&self, cx: &mut Context<Self>) -> AnyElement {
        let pane = cx.entity().downgrade();
        let notes = self.notes.clone();
        let footers = self.note_footers.clone();
        let draft = self.draft_box.as_ref().map(|(_, view)| view.clone());
        let annotations = self
            .notes
            .iter()
            .map(|note| DiffAnnotation::line(note.id.clone(), note.position.clone()))
            .chain(
                self.draft_box
                    .iter()
                    .map(|(position, _)| DiffAnnotation::line(DRAFT_ANNOTATION, position.clone())),
            );
        themed_diff(&self.state, &self.changes, cx)
            .hover_highlight(DiffHoverHighlight::Line)
            .annotations(annotations)
            .render_annotation(move |annotation, _, cx| {
                if *annotation.id() == ElementId::from(DRAFT_ANNOTATION) {
                    return render_draft(draft.clone(), cx);
                }
                let note = notes
                    .iter()
                    .find(|note| ElementId::from(note.id.clone()) == *annotation.id());
                let footer = note.and_then(|note| footers.get(&note.id)).cloned();
                render_note(note, footer, cx)
            })
            .on_line_click(move |position, _, _, cx| {
                let _ = pane.update(cx, |pane, cx| {
                    pane.last_clicked = Some(position.clone());
                    cx.emit(DiffPaneEvent::LineClicked(position.clone()));
                });
            })
            .into_any_element()
    }
}

pub fn themed_diff(state: &Entity<DiffState>, changes: &[DiffLineRange], cx: &App) -> Diff {
    let palette = theme::current(cx);
    let decorations = changes.iter().map(|range| {
        let background = match range.side() {
            DiffSide::Original => palette.diff_remove_bg,
            DiffSide::Modified => palette.diff_add_bg,
        };
        DiffDecoration::new(range.clone()).with_background(background)
    });
    Diff::new(state)
        .change_background(false)
        .decorations(decorations)
}

fn annotation_card(cx: &App) -> Div {
    v_flex()
        .m_2()
        .p_2()
        .gap_1()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
}

fn render_note(note: Option<&DiffNote>, footer: Option<AnyView>, cx: &App) -> AnyElement {
    let Some(note) = note else {
        return div().into_any_element();
    };
    annotation_card(cx)
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(note.title.clone()),
        )
        .child(div().text_sm().child(note.body.clone()))
        .children(footer)
        .into_any_element()
}

fn render_draft(draft: Option<AnyView>, cx: &App) -> AnyElement {
    let Some(draft) = draft else {
        return div().into_any_element();
    };
    annotation_card(cx).child(draft).into_any_element()
}

impl Focusable for DiffPane {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.state.read(cx).focus_handle(cx)
    }
}

impl Render for DiffPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.state.read(cx).files().is_empty();
        let message = self.error.clone().unwrap_or_else(|| "No diff".into());
        div()
            .key_context("DiffPane")
            .relative()
            .size_full()
            .child(self.render_diff(cx))
            .when(empty, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(cx.theme().background)
                        .child(task_view::placeholder(message, cx)),
                )
            })
    }
}

struct Run {
    side: DiffSide,
    start: usize,
    end: usize,
}

pub fn changed_ranges(patch: &str, files: &[DiffFile]) -> Vec<DiffLineRange> {
    let mut ranges = Vec::new();
    for ((_, section), file) in file_sections(patch).into_iter().zip(files) {
        let Ok(parsed) = parse_patch(section) else {
            continue;
        };
        for hunk in &parsed.hunks {
            let mut flush = |run: &mut Option<Run>| {
                if let Some(run) = run.take() {
                    ranges.push(DiffLineRange::new(
                        file.path().clone(),
                        run.side,
                        run.start,
                        run.end,
                    ));
                }
            };
            let (mut old, mut new) = (hunk.old_start, hunk.new_start);
            let mut run: Option<Run> = None;
            for line in &hunk.lines {
                let (side, number) = match line {
                    HunkLine::NoNewline => continue,
                    HunkLine::Context(_) => {
                        old += 1;
                        new += 1;
                        flush(&mut run);
                        continue;
                    }
                    HunkLine::Removed(_) => {
                        old += 1;
                        (DiffSide::Original, old - 1)
                    }
                    HunkLine::Added(_) => {
                        new += 1;
                        (DiffSide::Modified, new - 1)
                    }
                };
                match run.as_mut() {
                    Some(open) if open.side == side && open.end + 1 == number => open.end = number,
                    _ => {
                        flush(&mut run);
                        run = Some(Run {
                            side,
                            start: number,
                            end: number,
                        });
                    }
                }
            }
            flush(&mut run);
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,6 +1,7 @@
 one
-two
-three
+zwei
+drei
+vier
 four
--- five
+++ five
 six
diff --git a/b.txt b/b.txt
deleted file mode 100644
--- a/b.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-x
-y
";

    fn ranges(patch: &str) -> Vec<DiffLineRange> {
        let files = DiffFile::parse(patch).unwrap();
        changed_ranges(patch, &files)
    }

    #[test]
    fn changed_lines_become_one_range_per_run_and_side() {
        assert_eq!(
            ranges(PATCH),
            vec![
                DiffLineRange::new("src/a.rs", DiffSide::Original, 2, 3),
                DiffLineRange::new("src/a.rs", DiffSide::Modified, 2, 4),
                DiffLineRange::new("src/a.rs", DiffSide::Original, 5, 5),
                DiffLineRange::new("src/a.rs", DiffSide::Modified, 6, 6),
                DiffLineRange::new("b.txt", DiffSide::Original, 1, 2),
            ]
        );
    }

    #[test]
    fn a_plain_unified_diff_splits_files_at_their_headers() {
        let patch = "\
--- a/one.txt
+++ b/one.txt
@@ -1 +1 @@
-a
+b
--- a/two.txt
+++ b/two.txt
@@ -3,0 +4,1 @@
+c
";

        assert_eq!(
            ranges(patch),
            vec![
                DiffLineRange::new("one.txt", DiffSide::Original, 1, 1),
                DiffLineRange::new("one.txt", DiffSide::Modified, 1, 1),
                DiffLineRange::new("two.txt", DiffSide::Modified, 4, 4),
            ]
        );
    }
}
