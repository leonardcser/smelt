//! The bytes a terminal sends for keys and pastes: the xterm encoding, or
//! the kitty keyboard protocol for programs that turn it on.

use alacritty_terminal::term::TermMode;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// The bytes for `key`, empty when the program cannot be told about it.
pub(crate) fn encode(key: KeyEvent, mode: TermMode) -> Vec<u8> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    let kitty = mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
    match key.code {
        KeyCode::Char(c) => character(c, key.modifiers, mode),
        KeyCode::Enter => control(13, "\r", key.modifiers, mode),
        KeyCode::Tab => control(9, "\t", key.modifiers, mode),
        KeyCode::BackTab if kitty => control(9, "", key.modifiers | KeyModifiers::SHIFT, mode),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace if !kitty && key.modifiers.contains(KeyModifiers::CONTROL) => {
            control(8, "\x08", key.modifiers, mode)
        }
        KeyCode::Backspace => control(127, "\x7f", key.modifiers, mode),
        KeyCode::Esc if kitty => unicode(27, key.modifiers, None),
        KeyCode::Esc => control(27, "\x1b", key.modifiers, mode),
        KeyCode::Up => cursor('A', key.modifiers, mode),
        KeyCode::Down => cursor('B', key.modifiers, mode),
        KeyCode::Right => cursor('C', key.modifiers, mode),
        KeyCode::Left => cursor('D', key.modifiers, mode),
        KeyCode::Home => cursor('H', key.modifiers, mode),
        KeyCode::End => cursor('F', key.modifiers, mode),
        KeyCode::Insert => tilde(2, key.modifiers),
        KeyCode::Delete => tilde(3, key.modifiers),
        KeyCode::PageUp => tilde(5, key.modifiers),
        KeyCode::PageDown => tilde(6, key.modifiers),
        KeyCode::F(number) => function(number, key.modifiers, kitty),
        _ => Vec::new(),
    }
}

/// The bytes for pasted `text`. A program that asked for bracketed pastes
/// cannot be tricked into reading part of the text as keys.
pub(crate) fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

/// The modifiers as xterm numbers them: 1 without any.
fn modifier_number(modifiers: KeyModifiers) -> u8 {
    [
        (KeyModifiers::SHIFT, 1),
        (KeyModifiers::ALT, 2),
        (KeyModifiers::CONTROL, 4),
        (KeyModifiers::SUPER, 8),
    ]
    .into_iter()
    .filter(|(modifier, _)| modifiers.contains(*modifier))
    .map(|(_, bit)| bit)
    .sum::<u8>()
        + 1
}

fn character(c: char, modifiers: KeyModifiers, mode: TermMode) -> Vec<u8> {
    let typed = if modifiers.contains(KeyModifiers::SHIFT) {
        upper(c)
    } else {
        c
    };
    let command = modifiers.difference(KeyModifiers::SHIFT);
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC)
        || (mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) && !command.is_empty())
    {
        let text = (command.is_empty() && mode.contains(TermMode::REPORT_ASSOCIATED_TEXT))
            .then_some(typed);
        return unicode(lower(c).into(), modifiers, text);
    }
    if modifiers.contains(KeyModifiers::SUPER) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if modifiers.contains(KeyModifiers::ALT) {
        out.push(0x1b);
    }
    match control_byte(c).filter(|_| modifiers.contains(KeyModifiers::CONTROL)) {
        Some(byte) => out.push(byte),
        None => out.extend(typed.encode_utf8(&mut [0; 4]).as_bytes()),
    }
    out
}

fn upper(c: char) -> char {
    let mut upper = c.to_uppercase();
    upper.next().filter(|_| upper.len() == 0).unwrap_or(c)
}

fn lower(c: char) -> char {
    let mut lower = c.to_lowercase();
    lower.next().filter(|_| lower.len() == 0).unwrap_or(c)
}

/// The control character of Ctrl and `c`.
fn control_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' | 'A'..='Z' => c.to_ascii_lowercase() as u8 - b'a' + 1,
        ' ' | '@' | '2' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '-' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// A key with a control character of its own: Enter, Tab, Backspace, Escape.
fn control(code: u32, legacy: &str, modifiers: KeyModifiers, mode: TermMode) -> Vec<u8> {
    let kitty = mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) || (kitty && !modifiers.is_empty()) {
        return unicode(code, modifiers, None);
    }
    let mut out = Vec::new();
    if modifiers.contains(KeyModifiers::ALT) {
        out.push(0x1b);
    }
    out.extend(legacy.as_bytes());
    out
}

/// The kitty encoding of the key with this Unicode code point.
fn unicode(code: u32, modifiers: KeyModifiers, text: Option<char>) -> Vec<u8> {
    let modifiers = modifier_number(modifiers);
    match (modifiers, text) {
        (_, Some(text)) => format!("\x1b[{code};{modifiers};{}u", u32::from(text)),
        (1, None) => format!("\x1b[{code}u"),
        (_, None) => format!("\x1b[{code};{modifiers}u"),
    }
    .into_bytes()
}

fn cursor(letter: char, modifiers: KeyModifiers, mode: TermMode) -> Vec<u8> {
    let application =
        mode.contains(TermMode::APP_CURSOR) && !mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
    match modifier_number(modifiers) {
        1 if application => format!("\x1bO{letter}"),
        1 => format!("\x1b[{letter}"),
        modifiers => format!("\x1b[1;{modifiers}{letter}"),
    }
    .into_bytes()
}

fn tilde(number: u8, modifiers: KeyModifiers) -> Vec<u8> {
    match modifier_number(modifiers) {
        1 => format!("\x1b[{number}~"),
        modifiers => format!("\x1b[{number};{modifiers}~"),
    }
    .into_bytes()
}

fn function(number: u8, modifiers: KeyModifiers, kitty: bool) -> Vec<u8> {
    let number = match number {
        // `CSI R` is also the reply with the cursor position.
        3 if kitty => 13,
        1..=4 => {
            let letter = char::from(b'P' + number - 1);
            return match modifier_number(modifiers) {
                1 => format!("\x1bO{letter}"),
                modifiers => format!("\x1b[1;{modifiers}{letter}"),
            }
            .into_bytes();
        }
        5 => 15,
        6..=10 => number + 11,
        11..=14 => number + 12,
        15 | 16 => number + 13,
        17..=20 => number + 14,
        _ => return Vec::new(),
    };
    tilde(number, modifiers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(code: KeyCode, modifiers: KeyModifiers, mode: TermMode) -> String {
        String::from_utf8(encode(KeyEvent::new(code, modifiers), mode)).unwrap()
    }

    #[test]
    fn keys_follow_the_xterm_encoding() {
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let shift = KeyModifiers::SHIFT;
        for (code, modifiers, expected) in [
            (KeyCode::Char('é'), none, "é"),
            (KeyCode::Char('A'), shift, "A"),
            (KeyCode::Char('c'), ctrl, "\x03"),
            (KeyCode::Char('\\'), ctrl, "\x1c"),
            (KeyCode::Char(' '), ctrl, "\0"),
            (KeyCode::Char('a'), alt | shift, "\x1bA"),
            (KeyCode::Char('x'), ctrl | alt, "\x1b\x18"),
            (KeyCode::Char('c'), KeyModifiers::SUPER, ""),
            (KeyCode::Enter, shift, "\r"),
            (KeyCode::Enter, alt, "\x1b\r"),
            (KeyCode::BackTab, shift, "\x1b[Z"),
            (KeyCode::Backspace, none, "\x7f"),
            (KeyCode::Backspace, ctrl, "\x08"),
            (KeyCode::Esc, none, "\x1b"),
            (KeyCode::Up, none, "\x1b[A"),
            (KeyCode::Left, ctrl, "\x1b[1;5D"),
            (KeyCode::Delete, none, "\x1b[3~"),
            (KeyCode::PageUp, shift, "\x1b[5;2~"),
            (KeyCode::F(1), none, "\x1bOP"),
            (KeyCode::F(5), none, "\x1b[15~"),
            (KeyCode::F(10), none, "\x1b[21~"),
            (KeyCode::F(12), ctrl, "\x1b[24;5~"),
        ] {
            assert_eq!(
                sent(code, modifiers, TermMode::empty()),
                expected,
                "{modifiers:?} {code:?}"
            );
        }
        assert_eq!(sent(KeyCode::Up, none, TermMode::APP_CURSOR), "\x1bOA");
        assert_eq!(sent(KeyCode::Up, shift, TermMode::APP_CURSOR), "\x1b[1;2A");
    }

    #[test]
    fn kitty_protocol_tells_ambiguous_keys_apart() {
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let shift = KeyModifiers::SHIFT;
        let mode = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::APP_CURSOR;
        for (code, modifiers, expected) in [
            (KeyCode::Char('A'), shift, "A"),
            (KeyCode::Char('i'), ctrl, "\x1b[105;5u"),
            (KeyCode::Char('A'), ctrl | shift, "\x1b[97;6u"),
            (KeyCode::Enter, none, "\r"),
            (KeyCode::Enter, shift, "\x1b[13;2u"),
            (KeyCode::BackTab, shift, "\x1b[9;2u"),
            (KeyCode::Esc, none, "\x1b[27u"),
            (KeyCode::Up, none, "\x1b[A"),
            (KeyCode::F(3), none, "\x1b[13~"),
        ] {
            assert_eq!(
                sent(code, modifiers, mode),
                expected,
                "{modifiers:?} {code:?}"
            );
        }
        let all = mode | TermMode::REPORT_ALL_KEYS_AS_ESC;
        assert_eq!(sent(KeyCode::Char('A'), shift, all), "\x1b[97;2u");
        assert_eq!(sent(KeyCode::Enter, none, all), "\x1b[13u");
        assert_eq!(
            sent(
                KeyCode::Char('A'),
                shift,
                all | TermMode::REPORT_ASSOCIATED_TEXT
            ),
            "\x1b[97;2;65u"
        );
    }

    #[test]
    fn bracketed_paste_cannot_be_ended_by_its_text() {
        assert_eq!(paste("a\nb", TermMode::empty()), b"a\rb");
        assert_eq!(
            paste("a\x1b[201~\nrm", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a[201~\rrm\x1b[201~"
        );
    }
}
