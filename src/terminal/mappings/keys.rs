use std::borrow::Cow;

use alacritty_terminal::term::TermMode;
use gpui_kit::Keystroke;

#[derive(Debug, PartialEq, Eq)]
enum KeyModifiers {
    None,
    Alt,
    Ctrl,
    Shift,
    CtrlShift,
    Other,
}

impl KeyModifiers {
    fn new(keystroke: &Keystroke) -> Self {
        let modifiers = &keystroke.modifiers;
        match (
            modifiers.alt,
            modifiers.control,
            modifiers.shift,
            modifiers.platform,
        ) {
            (false, false, false, false) => Self::None,
            (true, false, false, false) => Self::Alt,
            (false, true, false, false) => Self::Ctrl,
            (false, false, true, false) => Self::Shift,
            (false, true, true, false) => Self::CtrlShift,
            _ => Self::Other,
        }
    }
}

pub fn to_esc_str(
    keystroke: &Keystroke,
    mode: TermMode,
    option_as_meta: bool,
) -> Option<Cow<'static, str>> {
    let modifiers = KeyModifiers::new(keystroke);
    let key = keystroke.key.as_str();

    if let Some(esc) = special_key(key, &modifiers, mode.contains(TermMode::APP_CURSOR)) {
        return Some(Cow::Borrowed(esc));
    }

    if matches!(modifiers, KeyModifiers::Ctrl | KeyModifiers::CtrlShift)
        && let Some(code) = control_code(key)
    {
        return Some(Cow::Owned(code.to_string()));
    }

    if modifiers != KeyModifiers::None
        && let Some(esc) = modified_key(key, modifier_code(keystroke))
    {
        return Some(Cow::Owned(esc));
    }

    if (!cfg!(target_os = "macos") || option_as_meta)
        && keystroke.modifiers.alt
        && key.is_ascii()
        && key.len() == 1
    {
        let character = key.chars().next()?;
        if modifiers == KeyModifiers::Alt {
            return Some(Cow::Owned(format!("\x1b{character}")));
        }
        if keystroke.modifiers.shift {
            return Some(Cow::Owned(format!(
                "\x1b{}",
                character.to_ascii_uppercase()
            )));
        }
        if keystroke.modifiers.control && character.is_ascii_lowercase() {
            return Some(Cow::Owned(format!(
                "\x1b{}",
                (character as u8 - b'a' + 1) as char
            )));
        }
    }

    None
}

fn special_key(key: &str, modifiers: &KeyModifiers, app_cursor: bool) -> Option<&'static str> {
    let esc = match (key, modifiers) {
        ("tab", KeyModifiers::None) => "\x09",
        ("escape", KeyModifiers::None) => "\x1b",
        ("enter", KeyModifiers::None) => "\x0d",
        ("enter", KeyModifiers::Shift) => "\x0a",
        ("enter", KeyModifiers::Alt) => "\x1b\x0d",
        ("backspace", KeyModifiers::None) => "\x7f",
        ("tab", KeyModifiers::Shift) => "\x1b[Z",
        ("backspace", KeyModifiers::Ctrl) => "\x08",
        ("backspace", KeyModifiers::Alt) => "\x1b\x7f",
        ("backspace", KeyModifiers::Shift) => "\x7f",
        ("space", KeyModifiers::Ctrl) => "\x00",
        ("home", KeyModifiers::None) if app_cursor => "\x1bOH",
        ("home", KeyModifiers::None) => "\x1b[H",
        ("end", KeyModifiers::None) if app_cursor => "\x1bOF",
        ("end", KeyModifiers::None) => "\x1b[F",
        ("up", KeyModifiers::None) if app_cursor => "\x1bOA",
        ("up", KeyModifiers::None) => "\x1b[A",
        ("down", KeyModifiers::None) if app_cursor => "\x1bOB",
        ("down", KeyModifiers::None) => "\x1b[B",
        ("right", KeyModifiers::None) if app_cursor => "\x1bOC",
        ("right", KeyModifiers::None) => "\x1b[C",
        ("left", KeyModifiers::None) if app_cursor => "\x1bOD",
        ("left", KeyModifiers::None) => "\x1b[D",
        ("back", KeyModifiers::None) => "\x7f",
        ("insert", KeyModifiers::None) => "\x1b[2~",
        ("delete", KeyModifiers::None) => "\x1b[3~",
        ("pageup", KeyModifiers::None) => "\x1b[5~",
        ("pagedown", KeyModifiers::None) => "\x1b[6~",
        ("f1", KeyModifiers::None) => "\x1bOP",
        ("f2", KeyModifiers::None) => "\x1bOQ",
        ("f3", KeyModifiers::None) => "\x1bOR",
        ("f4", KeyModifiers::None) => "\x1bOS",
        ("f5", KeyModifiers::None) => "\x1b[15~",
        ("f6", KeyModifiers::None) => "\x1b[17~",
        ("f7", KeyModifiers::None) => "\x1b[18~",
        ("f8", KeyModifiers::None) => "\x1b[19~",
        ("f9", KeyModifiers::None) => "\x1b[20~",
        ("f10", KeyModifiers::None) => "\x1b[21~",
        ("f11", KeyModifiers::None) => "\x1b[23~",
        ("f12", KeyModifiers::None) => "\x1b[24~",
        ("f13", KeyModifiers::None) => "\x1b[25~",
        ("f14", KeyModifiers::None) => "\x1b[26~",
        ("f15", KeyModifiers::None) => "\x1b[28~",
        ("f16", KeyModifiers::None) => "\x1b[29~",
        ("f17", KeyModifiers::None) => "\x1b[31~",
        ("f18", KeyModifiers::None) => "\x1b[32~",
        ("f19", KeyModifiers::None) => "\x1b[33~",
        ("f20", KeyModifiers::None) => "\x1b[34~",
        ("@", KeyModifiers::Ctrl) => "\x00",
        ("[", KeyModifiers::Ctrl) => "\x1b",
        ("\\", KeyModifiers::Ctrl) => "\x1c",
        ("]", KeyModifiers::Ctrl) => "\x1d",
        ("^", KeyModifiers::Ctrl) => "\x1e",
        ("_", KeyModifiers::Ctrl) => "\x1f",
        ("?", KeyModifiers::Ctrl) => "\x7f",
        _ => return None,
    };
    Some(esc)
}

fn control_code(key: &str) -> Option<char> {
    let [letter] = key.as_bytes() else {
        return None;
    };
    letter
        .is_ascii_alphabetic()
        .then(|| (letter.to_ascii_lowercase() - b'a' + 1) as char)
}

fn modified_key(key: &str, code: u32) -> Option<String> {
    let esc = match key {
        "up" => format!("\x1b[1;{code}A"),
        "down" => format!("\x1b[1;{code}B"),
        "right" => format!("\x1b[1;{code}C"),
        "left" => format!("\x1b[1;{code}D"),
        "f1" => format!("\x1b[1;{code}P"),
        "f2" => format!("\x1b[1;{code}Q"),
        "f3" => format!("\x1b[1;{code}R"),
        "f4" => format!("\x1b[1;{code}S"),
        "f5" => format!("\x1b[15;{code}~"),
        "f6" => format!("\x1b[17;{code}~"),
        "f7" => format!("\x1b[18;{code}~"),
        "f8" => format!("\x1b[19;{code}~"),
        "f9" => format!("\x1b[20;{code}~"),
        "f10" => format!("\x1b[21;{code}~"),
        "f11" => format!("\x1b[23;{code}~"),
        "f12" => format!("\x1b[24;{code}~"),
        "f13" => format!("\x1b[25;{code}~"),
        "f14" => format!("\x1b[26;{code}~"),
        "f15" => format!("\x1b[28;{code}~"),
        "f16" => format!("\x1b[29;{code}~"),
        "f17" => format!("\x1b[31;{code}~"),
        "f18" => format!("\x1b[32;{code}~"),
        "f19" => format!("\x1b[33;{code}~"),
        "f20" => format!("\x1b[34;{code}~"),
        "insert" => format!("\x1b[2;{code}~"),
        "pageup" => format!("\x1b[5;{code}~"),
        "pagedown" => format!("\x1b[6;{code}~"),
        "end" => format!("\x1b[1;{code}F"),
        "home" => format!("\x1b[1;{code}H"),
        _ => return None,
    };
    Some(esc)
}

fn modifier_code(keystroke: &Keystroke) -> u32 {
    let mut code = 0;
    if keystroke.modifiers.shift {
        code |= 1;
    }
    if keystroke.modifiers.alt {
        code |= 1 << 1;
    }
    if keystroke.modifiers.control {
        code |= 1 << 2;
    }
    code + 1
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Keystroke, OperatingSystem};

    use super::*;

    fn esc(keystroke: &str, mode: TermMode) -> Option<String> {
        let keystroke = Keystroke::parse_with_os(keystroke, OperatingSystem::Mac).unwrap();
        to_esc_str(&keystroke, mode, false).map(Cow::into_owned)
    }

    #[test]
    fn arrows_use_csi_in_normal_mode() {
        assert_eq!(esc("up", TermMode::NONE).as_deref(), Some("\x1b[A"));
        assert_eq!(esc("down", TermMode::NONE).as_deref(), Some("\x1b[B"));
        assert_eq!(esc("right", TermMode::NONE).as_deref(), Some("\x1b[C"));
        assert_eq!(esc("left", TermMode::NONE).as_deref(), Some("\x1b[D"));
    }

    #[test]
    fn arrows_use_ss3_in_app_cursor_mode() {
        assert_eq!(esc("up", TermMode::APP_CURSOR).as_deref(), Some("\x1bOA"));
        assert_eq!(esc("down", TermMode::APP_CURSOR).as_deref(), Some("\x1bOB"));
        assert_eq!(
            esc("right", TermMode::APP_CURSOR).as_deref(),
            Some("\x1bOC")
        );
        assert_eq!(esc("left", TermMode::APP_CURSOR).as_deref(), Some("\x1bOD"));
        assert_eq!(esc("home", TermMode::APP_CURSOR).as_deref(), Some("\x1bOH"));
        assert_eq!(esc("end", TermMode::APP_CURSOR).as_deref(), Some("\x1bOF"));
    }

    #[test]
    fn control_letters_map_to_caret_codes() {
        assert_eq!(esc("ctrl-c", TermMode::NONE).as_deref(), Some("\x03"));
        assert_eq!(esc("ctrl-d", TermMode::NONE).as_deref(), Some("\x04"));
        assert_eq!(
            esc("ctrl-shift-c", TermMode::NONE),
            esc("ctrl-c", TermMode::NONE)
        );
    }

    #[test]
    fn basic_special_keys() {
        assert_eq!(esc("enter", TermMode::NONE).as_deref(), Some("\r"));
        assert_eq!(esc("shift-enter", TermMode::NONE).as_deref(), Some("\n"));
        assert_eq!(esc("backspace", TermMode::NONE).as_deref(), Some("\x7f"));
        assert_eq!(
            esc("ctrl-backspace", TermMode::NONE).as_deref(),
            Some("\x08")
        );
        assert_eq!(
            esc("alt-backspace", TermMode::NONE).as_deref(),
            Some("\x1b\x7f")
        );
        assert_eq!(esc("tab", TermMode::NONE).as_deref(), Some("\t"));
        assert_eq!(esc("shift-tab", TermMode::NONE).as_deref(), Some("\x1b[Z"));
        assert_eq!(esc("escape", TermMode::NONE).as_deref(), Some("\x1b"));
    }

    #[test]
    fn modifiers_produce_xterm_parameter_sequences() {
        assert_eq!(
            esc("shift-up", TermMode::NONE).as_deref(),
            Some("\x1b[1;2A")
        );
        assert_eq!(
            esc("alt-left", TermMode::NONE).as_deref(),
            Some("\x1b[1;3D")
        );
        assert_eq!(esc("ctrl-up", TermMode::NONE).as_deref(), Some("\x1b[1;5A"));
        assert_eq!(
            esc("ctrl-shift-right", TermMode::NONE).as_deref(),
            Some("\x1b[1;6C")
        );
        assert_eq!(
            esc("ctrl-up", TermMode::APP_CURSOR).as_deref(),
            Some("\x1b[1;5A")
        );
        assert_eq!(
            esc("ctrl-f5", TermMode::NONE).as_deref(),
            Some("\x1b[15;5~")
        );
    }

    #[test]
    fn alt_is_meta_only_when_option_as_meta() {
        let keystroke = Keystroke::parse_with_os("alt-b", OperatingSystem::Mac).unwrap();
        assert_eq!(
            to_esc_str(&keystroke, TermMode::NONE, true).as_deref(),
            Some("\x1bb")
        );
        assert_eq!(to_esc_str(&keystroke, TermMode::NONE, false), None);
    }

    #[test]
    fn plain_characters_and_platform_shortcuts_are_not_mapped() {
        assert_eq!(esc("a", TermMode::NONE), None);
        assert_eq!(esc("cmd-t", TermMode::NONE), None);
    }
}
