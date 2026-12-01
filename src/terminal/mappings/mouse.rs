use std::cmp::min;
use std::iter::repeat_n;

use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::term::TermMode;
use gpui_kit::{Modifiers, MouseButton, Pixels, Point as GpuiPoint, ScrollDelta, ScrollEvent, px};

use crate::terminal::bounds::TerminalBounds;

enum MouseFormat {
    Sgr,
    Normal(bool),
}

impl MouseFormat {
    fn from_mode(mode: TermMode) -> Self {
        if mode.contains(TermMode::SGR_MOUSE) {
            Self::Sgr
        } else if mode.contains(TermMode::UTF8_MOUSE) {
            Self::Normal(true)
        } else {
            Self::Normal(false)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseButtonCode {
    LeftButton = 0,
    MiddleButton = 1,
    RightButton = 2,
    LeftMove = 32,
    MiddleMove = 33,
    RightMove = 34,
    NoneMove = 35,
    ScrollUp = 64,
    ScrollDown = 65,
    Other = 99,
}

impl MouseButtonCode {
    fn from_move_button(button: Option<MouseButton>) -> Self {
        match button {
            Some(MouseButton::Left) => Self::LeftMove,
            Some(MouseButton::Middle) => Self::MiddleMove,
            Some(MouseButton::Right) => Self::RightMove,
            Some(MouseButton::Navigate(_)) => Self::Other,
            None => Self::NoneMove,
        }
    }

    fn from_button(button: MouseButton) -> Self {
        match button {
            MouseButton::Left => Self::LeftButton,
            MouseButton::Middle => Self::MiddleButton,
            MouseButton::Right => Self::RightButton,
            MouseButton::Navigate(_) => Self::Other,
        }
    }

    fn from_scroll(event: &ScrollEvent) -> Self {
        let up = match event.delta {
            ScrollDelta::Pixels(pixels) => pixels.y > px(0.),
            ScrollDelta::Lines(lines) => lines.y > 0.,
        };
        if up { Self::ScrollUp } else { Self::ScrollDown }
    }
}

pub fn scroll_report(
    point: Point,
    scroll_lines: i32,
    event: &ScrollEvent,
    mode: TermMode,
) -> Option<impl Iterator<Item = Vec<u8>>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let report = mouse_report(
        point,
        MouseButtonCode::from_scroll(event),
        true,
        event.modifiers,
        MouseFormat::from_mode(mode),
    )?;
    Some(repeat_n(report, scroll_lines.unsigned_abs() as usize))
}

pub fn alt_scroll(scroll_lines: i32) -> Vec<u8> {
    let command = if scroll_lines > 0 { b'A' } else { b'B' };
    (0..scroll_lines.unsigned_abs())
        .flat_map(|_| [0x1b, b'O', command])
        .collect()
}

pub fn mouse_button_report(
    point: Point,
    button: MouseButton,
    modifiers: Modifiers,
    pressed: bool,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let button = MouseButtonCode::from_button(button);
    if button == MouseButtonCode::Other || !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    mouse_report(
        point,
        button,
        pressed,
        modifiers,
        MouseFormat::from_mode(mode),
    )
}

pub fn mouse_moved_report(
    point: Point,
    button: Option<MouseButton>,
    modifiers: Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let button = MouseButtonCode::from_move_button(button);
    if button == MouseButtonCode::Other
        || !mode.intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG)
    {
        return None;
    }
    if mode.contains(TermMode::MOUSE_DRAG) && button == MouseButtonCode::NoneMove {
        return None;
    }
    mouse_report(point, button, true, modifiers, MouseFormat::from_mode(mode))
}

pub fn grid_point(
    position: GpuiPoint<Pixels>,
    bounds: TerminalBounds,
    display_offset: usize,
) -> Point {
    grid_point_and_side(position, bounds, display_offset).0
}

pub fn grid_point_and_side(
    position: GpuiPoint<Pixels>,
    bounds: TerminalBounds,
    display_offset: usize,
) -> (Point, Side) {
    let mut column = (position.x / bounds.cell_width).max(0.) as usize;
    let cell_x = f32::from(position.x.max(px(0.))) % f32::from(bounds.cell_width);
    let mut side = if cell_x > f32::from(bounds.cell_width) / 2. {
        Side::Right
    } else {
        Side::Left
    };

    let last_column = bounds.num_columns().saturating_sub(1);
    if column > last_column {
        column = last_column;
        side = Side::Right;
    }
    let column = min(column, last_column);

    let mut line = (position.y / bounds.line_height).floor() as i32;
    let bottommost_line = i32::try_from(bounds.num_lines().saturating_sub(1)).unwrap_or(i32::MAX);
    if line > bottommost_line {
        line = bottommost_line;
        side = Side::Right;
    } else if line < 0 {
        side = Side::Left;
    }

    let display_offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
    (
        Point::new(Line(line.saturating_sub(display_offset)), Column(column)),
        side,
    )
}

fn mouse_report(
    point: Point,
    button: MouseButtonCode,
    pressed: bool,
    modifiers: Modifiers,
    format: MouseFormat,
) -> Option<Vec<u8>> {
    if point.line.0 < 0 {
        return None;
    }

    let mut mods = 0;
    if modifiers.shift {
        mods += 4;
    }
    if modifiers.alt {
        mods += 8;
    }
    if modifiers.control {
        mods += 16;
    }

    match format {
        MouseFormat::Sgr => {
            Some(sgr_mouse_report(point, button as u8 + mods, pressed).into_bytes())
        }
        MouseFormat::Normal(utf8) if pressed => {
            normal_mouse_report(point, button as u8 + mods, utf8)
        }
        MouseFormat::Normal(utf8) => normal_mouse_report(point, 3 + mods, utf8),
    }
}

fn normal_mouse_report(point: Point, button: u8, utf8: bool) -> Option<Vec<u8>> {
    let max_point = if utf8 { 2015 } else { 223 };
    let line = point.line.0 as usize;
    let column = point.column.0;
    if line >= max_point || column >= max_point {
        return None;
    }

    let mut message = vec![b'\x1b', b'[', b'M', 32 + button];
    let encode_position = |message: &mut Vec<u8>, position: usize| {
        if utf8 && position >= 95 {
            let position = 32 + 1 + position;
            message.push((0xC0 + position / 64) as u8);
            message.push((0x80 + (position & 63)) as u8);
        } else {
            message.push(32 + 1 + position as u8);
        }
    };
    encode_position(&mut message, column);
    encode_position(&mut message, line);
    Some(message)
}

fn sgr_mouse_report(point: Point, button: u8, pressed: bool) -> String {
    let action = if pressed { 'M' } else { 'm' };
    format!(
        "\x1b[<{};{};{}{}",
        button,
        point.column.0 + 1,
        point.line.0 + 1,
        action
    )
}
