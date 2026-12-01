use std::mem;
use std::ops::Range;

use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    App, BorderStyle, Bounds, ContentMask, DispatchPhase, Element, ElementId, Entity, FocusHandle,
    Font, FontFeatures, FontStyle, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InputHandler, InspectorElementId, LayoutId, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle, Style, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, fill, outline, point, px, relative, size,
};

use super::backend::Listener;
use super::bounds::TerminalBounds;
use super::colors::{Palette, to_hsla};
use super::view::TerminalView;

const LINE_HEIGHT_FACTOR: f32 = 1.3;
const DIM_ALPHA: f32 = 0.7;
const BAR_CURSOR_WIDTH: Pixels = px(2.);

struct LayoutRect {
    line: i32,
    column: usize,
    cells: usize,
    lines: usize,
    color: Hsla,
}

impl LayoutRect {
    fn paint(
        &self,
        origin: gpui_kit::Point<Pixels>,
        dimensions: &TerminalBounds,
        window: &mut Window,
    ) {
        let position = point(
            (origin.x + dimensions.cell_width * self.column as f32).floor(),
            origin.y + dimensions.line_height * self.line as f32,
        );
        let size = size(
            (dimensions.cell_width * self.cells as f32).ceil(),
            dimensions.line_height * self.lines as f32,
        );
        window.paint_quad(fill(Bounds::new(position, size), self.color));
    }
}

struct BatchedTextRun {
    line: i32,
    column: usize,
    cell_count: usize,
    text: String,
    style: TextRun,
}

impl BatchedTextRun {
    fn new(line: i32, column: usize, character: char, style: TextRun) -> Self {
        let mut run = Self {
            line,
            column,
            cell_count: 0,
            text: String::new(),
            style: TextRun { len: 0, ..style },
        };
        run.push(character, true);
        run
    }

    fn can_append(&self, line: i32, column: usize, style: &TextRun) -> bool {
        self.line == line
            && self.column + self.cell_count == column
            && self.style.font == style.font
            && self.style.color == style.color
            && self.style.underline == style.underline
            && self.style.strikethrough == style.strikethrough
    }

    fn push(&mut self, character: char, counts_cell: bool) {
        self.text.push(character);
        self.style.len += character.len_utf8();
        if counts_cell {
            self.cell_count += 1;
        }
    }

    fn paint(
        &self,
        origin: gpui_kit::Point<Pixels>,
        dimensions: &TerminalBounds,
        font_size: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        let position = point(
            origin.x + dimensions.cell_width * self.column as f32,
            origin.y + dimensions.line_height * self.line as f32,
        );
        let line = window.text_system().shape_line(
            SharedString::from(self.text.clone()),
            font_size,
            std::slice::from_ref(&self.style),
            Some(dimensions.cell_width),
        );
        if let Err(err) = line.paint(
            position,
            dimensions.line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        ) {
            log::error!("failed to paint terminal text: {err:#}");
        }
    }
}

struct GridLayout {
    rects: Vec<LayoutRect>,
    runs: Vec<BatchedTextRun>,
    selection: Vec<LayoutRect>,
    cursor: Option<GridCursor>,
}

struct GridCursor {
    line: i32,
    column: usize,
    shape: CursorShape,
    character: char,
    wide: bool,
    color: Hsla,
}

enum CursorStyle {
    Block(Option<Box<ShapedLine>>),
    Hollow,
    Bar,
    Underline,
}

struct CursorLayout {
    bounds: Bounds<Pixels>,
    color: Hsla,
    style: CursorStyle,
}

impl CursorLayout {
    fn paint(
        &self,
        origin: gpui_kit::Point<Pixels>,
        line_height: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        let bounds = Bounds::new(origin + self.bounds.origin, self.bounds.size);
        match &self.style {
            CursorStyle::Block(text) => {
                window.paint_quad(fill(bounds, self.color));
                if let Some(text) = text
                    && let Err(err) = text.paint(
                        bounds.origin,
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                {
                    log::error!("failed to paint terminal cursor: {err:#}");
                }
            }
            CursorStyle::Hollow => {
                window.paint_quad(outline(bounds, self.color, BorderStyle::Solid));
            }
            CursorStyle::Bar => {
                let bar = Bounds::new(bounds.origin, size(BAR_CURSOR_WIDTH, bounds.size.height));
                window.paint_quad(fill(bar, self.color));
            }
            CursorStyle::Underline => {
                let underline = Bounds::new(
                    point(bounds.origin.x, bounds.bottom() - BAR_CURSOR_WIDTH),
                    size(bounds.size.width, BAR_CURSOR_WIDTH),
                );
                window.paint_quad(fill(underline, self.color));
            }
        }
    }
}

pub struct LayoutState {
    hitbox: Hitbox,
    dimensions: TerminalBounds,
    background: Hsla,
    foreground: Hsla,
    font: Font,
    font_size: Pixels,
    grid: GridLayout,
    cursor: Option<CursorLayout>,
    marked_text: Option<String>,
}

pub struct TerminalElement {
    view: Entity<TerminalView>,
    focus: FocusHandle,
    focused: bool,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>, focus: FocusHandle, focused: bool) -> Self {
        Self {
            view,
            focus,
            focused,
        }
    }

    fn register_mouse_listeners(&self, hitbox: &Hitbox, window: &mut Window) {
        window.on_mouse_event({
            let view = self.view.clone();
            let focus = self.focus.clone();
            let hitbox = hitbox.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                window.focus(&focus, cx);
                view.update(cx, |view, cx| view.mouse_down(event, cx));
            }
        });

        window.on_mouse_event({
            let view = self.view.clone();
            let focus = self.focus.clone();
            let hitbox = hitbox.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let hovered = hitbox.is_hovered(window);
                if event.pressed_button.is_some()
                    && !cx.has_active_drag()
                    && focus.is_focused(window)
                {
                    view.update(cx, |view, cx| {
                        if hovered || view.is_selecting() {
                            view.mouse_drag(event, hitbox.bounds, cx);
                        }
                    });
                }
                if hovered {
                    view.update(cx, |view, cx| view.mouse_move(event, cx));
                }
            }
        });

        window.on_mouse_event({
            let view = self.view.clone();
            let focus = self.focus.clone();
            move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !focus.is_focused(window) {
                    return;
                }
                view.update(cx, |view, cx| view.mouse_up(event, cx));
            }
        });

        window.on_mouse_event({
            let view = self.view.clone();
            let hitbox = hitbox.clone();
            move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                view.update(cx, |view, cx| view.scroll_wheel(event, cx));
            }
        });
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = LayoutState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = cx.theme();
        let palette = Palette::from_theme(crate::theme::current(cx));
        let background = theme.background;
        let foreground = theme.foreground;
        let selection_color = theme.selection;
        let font_size = theme.mono_font_size;
        let font = Font {
            family: theme.mono_font_family.clone(),
            features: FontFeatures::disable_ligatures(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        };

        let text_system = cx.text_system();
        let font_id = text_system.resolve_font(&font);
        let cell_width = text_system
            .advance(font_id, font_size, 'm')
            .map(|advance| advance.width)
            .unwrap_or(font_size * 0.6);
        let scale_factor = window.scale_factor();
        let line_height =
            px((f32::from(font_size) * LINE_HEIGHT_FACTOR * scale_factor).round() / scale_factor);
        let dimensions = TerminalBounds {
            cell_width,
            line_height,
            bounds,
        };

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (grid, marked_text) = self.view.update(cx, |view, _| {
            view.set_bounds(dimensions);
            let term = view.term().lock_unfair();
            let grid = layout_grid(&term, &palette, &font, selection_color);
            (grid, view.marked_text().map(str::to_string))
        });

        let cursor = grid.cursor.as_ref().map(|cursor| {
            let width = if cursor.wide {
                cell_width * 2.
            } else {
                cell_width
            };
            let bounds = Bounds::new(
                point(
                    (cell_width * cursor.column as f32).floor(),
                    line_height * cursor.line as f32,
                ),
                size(width.ceil(), line_height),
            );
            let style = match cursor.shape {
                _ if !self.focused => CursorStyle::Hollow,
                CursorShape::HollowBlock => CursorStyle::Hollow,
                CursorShape::Beam => CursorStyle::Bar,
                CursorShape::Underline => CursorStyle::Underline,
                CursorShape::Block | CursorShape::Hidden => {
                    let text = (!cursor.character.is_whitespace()).then(|| {
                        window.text_system().shape_line(
                            SharedString::from(cursor.character.to_string()),
                            font_size,
                            &[TextRun {
                                len: cursor.character.len_utf8(),
                                font: font.clone(),
                                color: background,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            }],
                            None,
                        )
                    });
                    CursorStyle::Block(text.map(Box::new))
                }
            };
            CursorLayout {
                bounds,
                color: cursor.color,
                style,
            }
        });

        LayoutState {
            hitbox,
            dimensions,
            background,
            foreground,
            font,
            font_size,
            grid,
            cursor,
            marked_text,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        layout: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let dimensions = layout.dimensions;
        let origin = dimensions.bounds.origin;
        let ime_cursor_bounds = layout
            .cursor
            .as_ref()
            .map(|cursor| Bounds::new(origin + cursor.bounds.origin, cursor.bounds.size));

        window.handle_input(
            &self.focus,
            TerminalInputHandler {
                view: self.view.clone(),
                cursor_bounds: ime_cursor_bounds,
                cell_width: dimensions.cell_width,
            },
            cx,
        );
        self.register_mouse_listeners(&layout.hitbox, window);
        window.set_cursor_style(gpui_kit::CursorStyle::IBeam, &layout.hitbox);

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.paint_quad(fill(bounds, layout.background));
            for rect in &layout.grid.rects {
                rect.paint(origin, &dimensions, window);
            }
            for rect in &layout.grid.selection {
                rect.paint(origin, &dimensions, window);
            }
            for run in &layout.grid.runs {
                run.paint(origin, &dimensions, layout.font_size, window, cx);
            }

            match (&layout.marked_text, ime_cursor_bounds) {
                (Some(marked_text), Some(cursor_bounds)) => {
                    paint_marked_text(marked_text, cursor_bounds.origin, layout, window, cx)
                }
                _ => {
                    if let Some(cursor) = &layout.cursor {
                        cursor.paint(origin, dimensions.line_height, window, cx);
                    }
                }
            }
        });
    }
}

fn paint_marked_text(
    text: &str,
    position: gpui_kit::Point<Pixels>,
    layout: &LayoutState,
    window: &mut Window,
    cx: &mut App,
) {
    let line = window.text_system().shape_line(
        SharedString::from(text.to_string()),
        layout.font_size,
        &[TextRun {
            len: text.len(),
            font: layout.font.clone(),
            color: layout.foreground,
            background_color: None,
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(layout.foreground),
                wavy: false,
            }),
            strikethrough: None,
        }],
        None,
    );
    window.paint_quad(fill(
        Bounds::new(position, size(line.width, layout.dimensions.line_height)),
        layout.background,
    ));
    if let Err(err) = line.paint(
        position,
        layout.dimensions.line_height,
        TextAlign::Left,
        None,
        window,
        cx,
    ) {
        log::error!("failed to paint marked text: {err:#}");
    }
}

fn layout_grid(
    term: &Term<Listener>,
    palette: &Palette,
    font: &Font,
    selection_color: Hsla,
) -> GridLayout {
    let content = term.renderable_content();
    let display_offset = content.display_offset as i32;
    let colors = content.colors;
    let mut rects: Vec<LayoutRect> = Vec::new();
    let mut runs: Vec<BatchedTextRun> = Vec::new();
    let mut current: Option<BatchedTextRun> = None;
    let mut previous_had_zerowidth = false;
    let mut last_line = None;

    for indexed in content.display_iter {
        let line = indexed.point.line.0 + display_offset;
        let column = indexed.point.column.0;
        let cell = indexed.cell;
        if last_line != Some(line) {
            last_line = Some(line);
            previous_had_zerowidth = false;
            runs.extend(current.take());
        }

        let mut fg = cell.fg;
        let mut bg = cell.bg;
        if cell.flags.contains(Flags::INVERSE) {
            mem::swap(&mut fg, &mut bg);
        }

        if !Palette::is_default_background(bg) {
            let color = to_hsla(palette.resolve(bg, colors));
            match rects.last_mut() {
                Some(rect)
                    if rect.line == line
                        && rect.lines == 1
                        && rect.color == color
                        && rect.column + rect.cells == column =>
                {
                    rect.cells += 1;
                }
                _ => rects.push(LayoutRect {
                    line,
                    column,
                    cells: 1,
                    lines: 1,
                    color,
                }),
            }
        }

        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let character = match cell.c {
            '\t' => ' ',
            character => character,
        };
        if character == ' ' && previous_had_zerowidth {
            previous_had_zerowidth = false;
            continue;
        }
        let zerowidth = cell.zerowidth();
        previous_had_zerowidth = zerowidth.is_some_and(|chars| !chars.is_empty());

        if is_blank(cell) || cell.flags.contains(Flags::HIDDEN) {
            continue;
        }

        let style = cell_style(cell, fg, palette, colors, font);
        match current.as_mut() {
            Some(run) if run.can_append(line, column, &style) => run.push(character, true),
            _ => {
                runs.extend(current.take());
                current = Some(BatchedTextRun::new(line, column, character, style));
            }
        }
        if let (Some(run), Some(chars)) = (current.as_mut(), zerowidth) {
            for &zero_width in chars {
                run.push(zero_width, false);
            }
        }
    }
    runs.extend(current.take());

    let screen_lines = term.screen_lines() as i32;
    let columns = term.columns();
    let selection = content
        .selection
        .map(|range| {
            selection_rects(
                range,
                display_offset,
                screen_lines,
                columns,
                selection_color,
            )
        })
        .unwrap_or_default();

    let cursor_line = content.cursor.point.line.0 + display_offset;
    let cursor = (content.cursor.shape != CursorShape::Hidden
        && (0..screen_lines).contains(&cursor_line))
    .then(|| {
        let cell = &term.grid()[content.cursor.point];
        GridCursor {
            line: cursor_line,
            column: content.cursor.point.column.0,
            shape: content.cursor.shape,
            character: cell.c,
            wide: cell.flags.contains(Flags::WIDE_CHAR),
            color: to_hsla(palette.resolve(Color::Named(NamedColor::Cursor), colors)),
        }
    });

    GridLayout {
        rects: merge_rects(rects),
        runs,
        selection,
        cursor,
    }
}

fn merge_rects(rects: Vec<LayoutRect>) -> Vec<LayoutRect> {
    let mut merged: Vec<LayoutRect> = Vec::with_capacity(rects.len());
    for rect in rects {
        let above = merged.iter_mut().rev().find(|candidate| {
            candidate.line + candidate.lines as i32 == rect.line
                && candidate.column == rect.column
                && candidate.cells == rect.cells
                && candidate.color == rect.color
        });
        match above {
            Some(above) => above.lines += 1,
            None => merged.push(rect),
        }
    }
    merged
}

fn selection_rects(
    range: SelectionRange,
    display_offset: i32,
    screen_lines: i32,
    columns: usize,
    color: Hsla,
) -> Vec<LayoutRect> {
    let start_line = range.start.line.0 + display_offset;
    let end_line = range.end.line.0 + display_offset;
    let visible: Range<i32> = start_line.max(0)..(end_line + 1).min(screen_lines);
    visible
        .map(|line| {
            let first_column = if range.is_block || line == start_line {
                range.start.column.0
            } else {
                0
            };
            let last_column = if range.is_block || line == end_line {
                range.end.column.0
            } else {
                columns.saturating_sub(1)
            };
            LayoutRect {
                line,
                column: first_column,
                cells: last_column.saturating_sub(first_column) + 1,
                lines: 1,
                color,
            }
        })
        .collect()
}

fn is_blank(cell: &Cell) -> bool {
    matches!(cell.c, ' ' | '\t')
        && Palette::is_default_background(cell.bg)
        && cell.hyperlink().is_none()
        && !cell
            .flags
            .intersects(Flags::ALL_UNDERLINES | Flags::INVERSE | Flags::STRIKEOUT)
}

fn cell_style(cell: &Cell, fg: Color, palette: &Palette, colors: &Colors, font: &Font) -> TextRun {
    let mut color = to_hsla(palette.resolve(fg, colors));
    if cell.flags.contains(Flags::DIM) {
        color.a *= DIM_ALPHA;
    }
    let underline = (cell.flags.intersects(Flags::ALL_UNDERLINES) || cell.hyperlink().is_some())
        .then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: cell.flags.contains(Flags::UNDERCURL),
        });
    let strikethrough = cell
        .flags
        .contains(Flags::STRIKEOUT)
        .then_some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(color),
        });
    let weight = if cell.flags.contains(Flags::BOLD) {
        FontWeight::BOLD
    } else {
        font.weight
    };
    let style = if cell.flags.contains(Flags::ITALIC) {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    TextRun {
        len: cell.c.len_utf8(),
        font: Font {
            weight,
            style,
            ..font.clone()
        },
        color,
        background_color: None,
        underline,
        strikethrough,
    }
}

struct TerminalInputHandler {
    view: Entity<TerminalView>,
    cursor_bounds: Option<Bounds<Pixels>>,
    cell_width: Pixels,
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.view.read(cx).marked_text_range()
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.view.update(cx, |view, cx| {
            view.clear_marked_text(cx);
            view.commit_text(text, cx);
        });
        window.invalidate_character_coordinates();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.view
            .update(cx, |view, cx| view.set_marked_text(new_text, cx));
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.clear_marked_text(cx));
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let mut bounds = self.cursor_bounds?;
        bounds.origin.x += self.cell_width * range_utf16.start as f32;
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: gpui_kit::Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}
