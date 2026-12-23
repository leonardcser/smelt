//! The bytes a terminal sends for mouse events.

use alacritty_terminal::term::TermMode;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

const MOTION: u8 = 32;
const NO_BUTTON: u8 = 3;

/// The bytes for `event`, empty when the program did not ask for its kind.
pub(crate) fn encode(event: MouseEvent, mode: TermMode) -> Vec<u8> {
    let (button, released) = match event.kind {
        MouseEventKind::Down(button) => (button_number(button), false),
        MouseEventKind::Up(button) => (button_number(button), true),
        MouseEventKind::Drag(button)
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            (button_number(button) + MOTION, false)
        }
        MouseEventKind::Moved if mode.contains(TermMode::MOUSE_MOTION) => {
            (NO_BUTTON + MOTION, false)
        }
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
        MouseEventKind::Drag(_) | MouseEventKind::Moved => return Vec::new(),
    };
    let modifiers = [
        (KeyModifiers::SHIFT, 4),
        (KeyModifiers::ALT, 8),
        (KeyModifiers::CONTROL, 16),
    ]
    .into_iter()
    .filter(|(modifier, _)| event.modifiers.contains(*modifier))
    .map(|(_, bit)| bit)
    .sum::<u8>();
    let (column, row) = (u32::from(event.column) + 1, u32::from(event.row) + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if released { 'm' } else { 'M' };
        return format!("\x1b[<{};{column};{row}{end}", button + modifiers).into_bytes();
    }
    let button = if released { NO_BUTTON } else { button } + modifiers;
    let mut out = b"\x1b[M".to_vec();
    out.push(32 + button);
    for position in [column + 32, row + 32] {
        if mode.contains(TermMode::UTF8_MOUSE) {
            let Some(position) = char::from_u32(position).filter(|_| position < 2048) else {
                return Vec::new();
            };
            out.extend(position.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            let Ok(position) = u8::try_from(position) else {
                return Vec::new();
            };
            out.push(position);
        }
    }
    out
}

fn button_number(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(kind: MouseEventKind, column: u16, mode: TermMode) -> Vec<u8> {
        let event = MouseEvent {
            kind,
            column,
            row: 4,
            modifiers: KeyModifiers::CONTROL,
        };
        encode(event, mode)
    }

    #[test]
    fn mouse_reports_follow_the_requested_encoding_and_kinds() {
        let press = MouseEventKind::Down(MouseButton::Right);
        let release = MouseEventKind::Up(MouseButton::Right);
        let drag = MouseEventKind::Drag(MouseButton::Left);
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(sent(press, 9, sgr), b"\x1b[<18;10;5M");
        assert_eq!(sent(release, 9, sgr), b"\x1b[<18;10;5m");
        assert_eq!(sent(MouseEventKind::ScrollDown, 9, sgr), b"\x1b[<81;10;5M");
        assert_eq!(sent(drag, 9, sgr), b"");
        assert_eq!(sent(drag, 9, sgr | TermMode::MOUSE_DRAG), b"\x1b[<48;10;5M");
        assert_eq!(
            sent(MouseEventKind::Moved, 9, sgr | TermMode::MOUSE_DRAG),
            b""
        );

        let legacy = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(sent(press, 9, legacy), [0x1b, b'[', b'M', 50, 42, 37]);
        assert_eq!(sent(release, 9, legacy), [0x1b, b'[', b'M', 51, 42, 37]);
        // A column that does not fit is dropped, not wrapped around.
        assert_eq!(sent(press, 300, legacy), b"");
    }
}
