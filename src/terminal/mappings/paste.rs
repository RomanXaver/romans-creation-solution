use alacritty_terminal::term::TermMode;

pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    let text = if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r")
    };
    text.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_paste_wraps_text_and_strips_escape() {
        assert_eq!(
            paste_bytes("ls\x1b[31m\nrm", TermMode::BRACKETED_PASTE),
            b"\x1b[200~ls[31m\nrm\x1b[201~".to_vec()
        );
    }

    #[test]
    fn plain_paste_turns_newlines_into_carriage_returns() {
        assert_eq!(
            paste_bytes("a\r\nb\nc", TermMode::NONE),
            b"a\rb\rc".to_vec()
        );
    }
}
