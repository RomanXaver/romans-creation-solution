use gpui_kit::{Bounds, Pixels};

use super::backend::GridSize;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalBounds {
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub bounds: Bounds<Pixels>,
}

impl TerminalBounds {
    pub fn num_lines(&self) -> usize {
        (self.bounds.size.height / self.line_height)
            .next_up()
            .floor()
            .max(1.) as usize
    }

    pub fn num_columns(&self) -> usize {
        (self.bounds.size.width / self.cell_width)
            .next_up()
            .floor()
            .max(2.) as usize
    }

    pub fn grid_size(&self) -> GridSize {
        GridSize {
            lines: self.num_lines(),
            columns: self.num_columns(),
            cell_width: f32::from(self.cell_width) as u16,
            cell_height: f32::from(self.line_height) as u16,
        }
    }
}
