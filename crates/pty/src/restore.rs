//! The output that brings another emulator to the state of a screen.

use std::fmt::Write;

use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// Writes what an empty terminal of the same size shows as `term` does, with
/// its scrollback, and then takes the same input.
pub(crate) fn restore<T: alacritty_terminal::event::EventListener>(term: &mut Term<T>) -> String {
    let mut out = String::new();
    colors(term, &mut out);
    if term.mode().contains(TermMode::ALT_SCREEN) {
        // Only the grid in use can be read, and entering the other screen
        // clears it.
        let full_screen = term.grid().clone();
        term.swap_alt();
        grid(term.grid(), &mut out);
        term.swap_alt();
        *term.grid_mut() = full_screen;
        out.push_str("\x1b[?1049h\x1b[H");
    }
    grid(term.grid(), &mut out);
    modes(*term.mode(), &mut out);
    out
}

fn colors<T>(term: &Term<T>, out: &mut String) {
    for index in 0..alacritty_terminal::term::color::COUNT {
        let Some(Rgb { r, g, b }) = term.colors()[index] else {
            continue;
        };
        let what = match index {
            0..=255 => format!("4;{index}"),
            _ if index == NamedColor::Foreground as usize => "10".into(),
            _ if index == NamedColor::Background as usize => "11".into(),
            _ if index == NamedColor::Cursor as usize => "12".into(),
            _ => continue,
        };
        let _ = write!(out, "\x1b]{what};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\");
    }
}

fn grid(grid: &Grid<Cell>, out: &mut String) {
    let blank = Cell::default();
    let columns = grid.columns();
    let mut style = blank.clone();
    let mut continues = false;
    for line in grid.topmost_line().0..grid.screen_lines() as i32 {
        let row = &grid[Line(line)];
        let wraps = row[Column(columns - 1)].flags.contains(Flags::WRAPLINE);
        let shown = |column: &usize| row[Column(*column)] != blank;
        let end = match (0..columns).rev().find(shown) {
            _ if wraps => columns,
            Some(last) => last + 1,
            // The row before wraps only for a character on this one.
            None => usize::from(continues),
        };
        for cell in (0..end).map(|column| &row[Column(column)]) {
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            restyle(&mut style, cell, out);
            out.push(if cell.c.is_control() { ' ' } else { cell.c });
            out.extend(cell.zerowidth().into_iter().flatten());
        }
        if !wraps && line + 1 < grid.screen_lines() as i32 {
            // A new row takes the background in use.
            restyle(&mut style, &blank, out);
            out.push_str("\r\n");
        }
        continues = wraps;
    }
    let Point { line, column } = grid.cursor.point;
    let _ = write!(out, "\x1b[{};{}H", line.0 + 1, column.0 + 1);
    restyle(&mut style, &grid.cursor.template, out);
}

/// Changes the style from that of `current` to that of `next`.
fn restyle(current: &mut Cell, next: &Cell, out: &mut String) {
    let styles = Flags::BOLD
        | Flags::DIM
        | Flags::ITALIC
        | Flags::ALL_UNDERLINES
        | Flags::INVERSE
        | Flags::HIDDEN
        | Flags::STRIKEOUT;
    let flags = next.flags & styles;
    if (current.fg, current.bg, current.flags & styles) == (next.fg, next.bg, flags) {
        return;
    }
    out.push_str("\x1b[0");
    for (flag, code) in [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ] {
        if flags.contains(flag) {
            let _ = write!(out, ";{code}");
        }
    }
    for (color, layer) in [(next.fg, 38), (next.bg, 48)] {
        let _ = match color {
            Color::Spec(Rgb { r, g, b }) => write!(out, ";{layer};2;{r};{g};{b}"),
            Color::Indexed(index) => write!(out, ";{layer};5;{index}"),
            Color::Named(name) if (name as usize) < 16 => {
                write!(out, ";{layer};5;{}", name as usize)
            }
            Color::Named(_) => Ok(()),
        };
    }
    out.push('m');
    (current.fg, current.bg, current.flags) = (next.fg, next.bg, flags);
}

fn modes(mode: TermMode, out: &mut String) {
    for (flag, code) in [
        (TermMode::APP_CURSOR, "?1"),
        (TermMode::ORIGIN, "?6"),
        (TermMode::MOUSE_REPORT_CLICK, "?1000"),
        (TermMode::MOUSE_DRAG, "?1002"),
        (TermMode::MOUSE_MOTION, "?1003"),
        (TermMode::FOCUS_IN_OUT, "?1004"),
        (TermMode::UTF8_MOUSE, "?1005"),
        (TermMode::SGR_MOUSE, "?1006"),
        (TermMode::BRACKETED_PASTE, "?2004"),
        (TermMode::INSERT, "4"),
        (TermMode::LINE_FEED_NEW_LINE, "20"),
    ] {
        if mode.contains(flag) {
            let _ = write!(out, "\x1b[{code}h");
        }
    }
    // These are on in a new terminal.
    for (flag, code) in [
        (TermMode::LINE_WRAP, "?7"),
        (TermMode::SHOW_CURSOR, "?25"),
        (TermMode::ALTERNATE_SCROLL, "?1007"),
    ] {
        if !mode.contains(flag) {
            let _ = write!(out, "\x1b[{code}l");
        }
    }
    if mode.contains(TermMode::APP_KEYPAD) {
        out.push_str("\x1b=");
    }
    let keyboard = [
        (TermMode::DISAMBIGUATE_ESC_CODES, 1),
        (TermMode::REPORT_EVENT_TYPES, 2),
        (TermMode::REPORT_ALTERNATE_KEYS, 4),
        (TermMode::REPORT_ALL_KEYS_AS_ESC, 8),
        (TermMode::REPORT_ASSOCIATED_TEXT, 16),
    ];
    let keyboard = keyboard.iter().filter(|(flag, _)| mode.contains(*flag));
    let keyboard: u8 = keyboard.map(|(_, bit)| bit).sum();
    if keyboard != 0 {
        let _ = write!(out, "\x1b[>{keyboard}u");
    }
}

/// Splits output into sequences. A screen says nothing of one whose rest did not
/// arrive yet, and the emulator nothing of those it does not know.
#[derive(Default)]
pub(crate) struct Unfinished {
    state: State,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// So many bytes of a character are missing.
    Character(u8),
    Escape,
    Control,
    /// A string, such as a title, that a bell or `ESC \` ends.
    Text,
    TextEscape,
}

impl Unfinished {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Calls `each` with each string sequence and each query of the window that
    /// ends in `bytes`, from its escape to its end.
    pub(crate) fn receive(&mut self, bytes: &[u8], mut each: impl FnMut(&[u8])) {
        let mut start = 0;
        for (at, &byte) in bytes.iter().enumerate() {
            let before = self.state;
            self.state = next(before, byte);
            if before == State::Ground {
                start = at;
            }
            if self.state == State::Ground {
                let is_text = matches!(before, State::Text | State::TextEscape);
                if is_text || before == State::Control && byte == b't' {
                    self.bytes.extend(&bytes[start..=at]);
                    each(&self.bytes);
                }
                self.bytes.clear();
                start = at + 1;
            }
        }
        self.bytes.extend(&bytes[start..]);
    }
}

fn next(state: State, byte: u8) -> State {
    use State::*;
    match (state, byte) {
        (Text, 0x07) | (TextEscape, b'\\') => Ground,
        (Text, 0x1b) => TextEscape,
        (Text, 0x18 | 0x1a) => Ground,
        (Text, _) => Text,
        (_, 0x1b) => Escape,
        (Escape | TextEscape, b'[') => Control,
        (Escape | TextEscape, b']' | b'P' | b'X' | b'^' | b'_') => Text,
        (Escape | TextEscape, 0x20..=0x2f) => Escape,
        (Control, 0x40..=0x7e | 0x18 | 0x1a) => Ground,
        (Control, _) => Control,
        (Character(missing), 0x80..=0xbf) if missing > 1 => Character(missing - 1),
        (Ground | Character(_), 0xc2..=0xdf) => Character(1),
        (Ground | Character(_), 0xe0..=0xef) => Character(2),
        (Ground | Character(_), 0xf0..=0xf4) => Character(3),
        _ => Ground,
    }
}

#[cfg(test)]
mod tests {
    use crate::screen::{News, Screen};
    use crate::Size;

    fn screen(output: &str) -> Screen {
        let mut screen = Screen::new();
        screen.resize(Size {
            columns: 12,
            rows: 4,
        });
        screen.receive(output.as_bytes());
        screen.take_events(&mut News::default(), None);
        screen
    }

    /// What `output` left on a screen, and what more output does to it.
    fn check(output: &str, more: &str) {
        let mut original = screen(output);
        let restored = original.restore();
        let mut copy = screen("");
        copy.receive(&restored);
        for (step, bytes) in [("restored", ""), ("continued", more)] {
            for screen in [&mut original, &mut copy] {
                screen.receive(bytes.as_bytes());
                screen.take_events(&mut News::default(), None);
            }
            assert_eq!(copy.snapshot(), original.snapshot(), "{step}: {output:?}");
            assert_eq!(copy.mode(), original.mode(), "{step}: {output:?}");
            assert_eq!(copy.title(), original.title(), "{step}: {output:?}");
            assert_eq!(copy.session(), original.session(), "{step}: {output:?}");
        }
    }

    #[test]
    fn a_restored_screen_shows_and_does_the_same() {
        check("", "x");
        check("plain\r\n\r\nend\r\n", "more\r\n\r\n\r\n\r\nlast");
        check("\x1b]2;name\x07a long line that wraps twice\r\n$ ", "ls");
        check(
            "\x1b[1;38;5;9mred\x1b[0m \x1b[44m  \x1b[K\r\n\x1b[4:3;7m",
            "x",
        );
        check(
            "1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n\x1b[2;3H\x1b[41m",
            "x\r\n\n\n\n\n",
        );
        check("\x1b]7635;session;dev/1f\x07x", "\x1b]7635;session;2e\x07");
        check("日本語日本語日本 e\u{301}\tx", "語");
        check(
            "\x1b]11;#102030\x07\x1b[?1;1002;1006;2004h\x1b[?25l\x1b[>1u",
            "x",
        );
    }

    #[test]
    fn a_restored_screen_shows_the_images_of_a_full_screen_program() {
        use smelt_term::{kitty, Grid};
        let row = kitty::placeholder_row(0, 2);
        let sent = "\x1b[?1049h\x1b_Ga=T,f=100,q=2,U=1,i=66051,c=2,r=1,m=1;QUJD\x1b\\";
        let rest = format!("\x1b_Gm=0,q=2;RUZH\x1b\\\x1b[38;2;1;2;3m{row}\x1b[0mx");
        kitty::set_detected(true);
        kitty::set_cell_pixels(Some((8, 16)));
        let mut original = screen(sent);
        let mut copy = screen("");
        copy.receive(&original.restore());
        copy.receive(rest.as_bytes());
        original.receive(rest.as_bytes());
        let mut late = screen("");
        late.receive(&original.restore());
        for screen in [&original, &copy, &late] {
            let mut grid = Grid::new(12, 4);
            screen.paint(&mut grid.as_mut_slice(), Default::default(), None);
            let shown = |x| grid.image_of(grid.cell(x, 0));
            let image = shown(0).expect("an image");
            assert_eq!((&*image.png_base64, image.cols), ("QUJDRUZH", 2));
            assert_eq!(shown(1), Some(image));
            assert_eq!((shown(2), grid.cell(2, 0).symbol.as_str()), (None, "x"));
            assert_eq!(screen.snapshot().text().trim_end(), "  x");
        }
        original.receive(b"\x1b[?1049l");
        assert!(!String::from_utf8_lossy(&original.restore()).contains("\x1b_G"));
    }

    #[test]
    fn a_program_learns_whether_its_images_show() {
        let mut screen = screen("");
        let mut ask = |cell| {
            screen.receive(&[smelt_term::kitty::PROBE, b"\x1b[c\x1b[16t\x1b[5n"].concat());
            let palette = smelt_style::palette::terminal();
            let outer = Some(crate::Outer { palette, cell });
            let replies = screen.take_events(&mut News::default(), outer);
            String::from_utf8(replies).unwrap()
        };
        let shows = ask(Some((8, 16)));
        assert!(shows.starts_with("\x1b_Gi=16777214;OK\x1b\\\x1b[6;16;8t\x1b[?"));
        assert!(ask(None).starts_with("\x1b[?"));
    }

    #[test]
    fn a_program_that_leaves_the_full_screen_finds_the_shell_again() {
        let editor = "$ vi\r\n\x1b[?1049h\x1b[H\x1b[2J~\r\n~ text\x1b[4;1H\x1b[7m-- INSERT";
        check(editor, "\x1b[0m\x1b[?1049l$ ");
        let mut original = screen(editor);
        let before = original.snapshot();
        original.restore();
        assert_eq!(original.snapshot(), before);
    }

    #[test]
    fn output_cut_anywhere_goes_on_after_a_restore() {
        let output = "a\x1b[1;31mb\x1b]2;t\x1b\\é日👍\x1b(Bc\x1b[0m\x1b]2;u\x07d\x1bM";
        let whole = screen(output);
        for cut in 0..output.len() {
            let (start, rest) = output.as_bytes().split_at(cut);
            let mut original = screen("");
            original.receive(start);
            original.take_events(&mut News::default(), None);
            let mut copy = screen("");
            copy.receive(&original.restore());
            copy.receive(rest);
            copy.take_events(&mut News::default(), None);
            assert_eq!(copy.snapshot(), whole.snapshot(), "cut at {cut}");
            assert_eq!(copy.title(), whole.title(), "cut at {cut}");
        }
    }
}
