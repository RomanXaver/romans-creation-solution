use gpui_kit::component::Rope;
use gpui_kit::component::input::RopeExt as _;
use lsp_types::{Position, Range};

pub fn offset_to_lsp(text: &Rope, offset: usize) -> Position {
    let point = text.offset_to_point(offset);
    let line = text.slice_line(point.row);
    let column = point.column.min(line.len());
    Position::new(point.row as u32, line.byte_to_utf16_idx(column) as u32)
}

pub fn lsp_to_editor(text: &Rope, position: Position) -> Position {
    let line = text.slice_line(position.line as usize);
    let utf16 = (position.character as usize).min(line.len_utf16());
    let byte = line.utf16_to_byte_idx(utf16);
    Position::new(position.line, line.byte_to_char_idx(byte) as u32)
}

pub fn lsp_range_to_editor(text: &Rope, range: Range) -> Range {
    Range::new(
        lsp_to_editor(text, range.start),
        lsp_to_editor(text, range.end),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_offset_after_an_emoji_counts_utf16_units() {
        let text = Rope::from("a\n😀é x");
        let offset = "a\n😀é ".len();

        assert_eq!(offset_to_lsp(&text, offset), Position::new(1, 4));
    }

    #[test]
    fn a_utf16_position_after_an_emoji_becomes_a_character_column() {
        let text = Rope::from("a\n😀é x");

        assert_eq!(
            lsp_to_editor(&text, Position::new(1, 4)),
            Position::new(1, 3)
        );
    }

    #[test]
    fn a_position_past_the_line_end_is_clamped() {
        let text = Rope::from("ab\ncd");

        assert_eq!(
            lsp_to_editor(&text, Position::new(0, 9)),
            Position::new(0, 2)
        );
    }
}
