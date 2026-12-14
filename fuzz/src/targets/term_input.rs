//! Terminal input decoder fuzz target, two ways:
//!   - a byte stream built from escape-sequence fragments (CSI keys, SGR and
//!     X10 mouse, kitty keyboard, bracketed paste, probe replies) mixed with
//!     raw bytes must decode to the same events however reads split it,
//!     before and after the escape timeout;
//!   - key, mouse, focus and paste events encoded the way terminals send
//!     them must decode back to themselves, however reads split the bytes.

use crate::arb;
use arbitrary::{Arbitrary, Unstructured};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use serde::{Deserialize, Serialize};
use tui::InputDecoder;

const FRAGMENTS: &[&[u8]] = &[
    b"\x1b",
    b"\x1b[",
    b"\x1b[<",
    b"\x1b[M",
    b"\x1b[[",
    b"\x1bO",
    b"\x1b]",
    b"\x1b_",
    b"\x1b\\",
    b"\x1b[200~",
    b"\x1b[201~",
    b"\x1b_Gi=16777214;OK\x1b\\",
    b"\x1b[6;16;8t",
    b"\x1b[?62;c",
    b"\x07",
    b";",
    b":",
    b"?",
    b"0",
    b"1",
    b"5",
    b"13",
    b"65535",
    b"M",
    b"m",
    b"~",
    b"u",
    b"A",
    b"Z",
    b"\r",
    b"\t",
    b"\x7f",
    "é".as_bytes(),
    "界".as_bytes(),
    "🦀".as_bytes(),
];

#[derive(Debug, Serialize, Deserialize)]
pub struct Input {
    stream: Vec<u8>,
    /// Read boundaries, taken modulo the length of the bytes they split.
    cuts: Vec<usize>,
    /// Events to encode and decode back.
    events: Vec<Sent>,
}

/// An event as a terminal sends it, in one of its encodings.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Sent {
    /// A char typed as its UTF-8 bytes, after ESC with `alt`.
    Text {
        #[arbitrary(with = arb::char)]
        ch: char,
        alt: bool,
    },
    /// A C0 control byte or DEL.
    Control(u8),
    /// An arrow, Home or End key: `CSI 1;m X`, or `CSI X` or `SS3 X` bare.
    Cursor {
        key: CursorKey,
        mods: u8,
        ss3: bool,
    },
    /// An editing key: `CSI n;m ~`.
    Editing {
        key: EditingKey,
        mods: u8,
    },
    /// F1-F20: `CSI n;m ~`, or for F1-F4 `CSI 1;m P` or `SS3 P` bare.
    Function {
        n: u8,
        mods: u8,
        letter: bool,
    },
    BackTab,
    Focus(bool),
    /// A kitty keyboard protocol key: `CSI codepoint;m u`.
    Kitty {
        key: KittyKey,
        mods: u8,
    },
    Mouse {
        kind: MouseKind,
        column: u16,
        row: u16,
        mods: u8,
        encoding: MouseEncoding,
    },
    /// A bracketed paste of these bytes, decoded lossily.
    Paste(Vec<u8>),
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum CursorKey {
    Up,
    Down,
    Right,
    Left,
    Home,
    End,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum EditingKey {
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// `CSI 1 ~`, or `CSI 7 ~` with `alternate`.
    Home {
        alternate: bool,
    },
    /// `CSI 4 ~`, or `CSI 8 ~` with `alternate`.
    End {
        alternate: bool,
    },
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum KittyKey {
    Char(#[arbitrary(with = arb::char)] char),
    Tab,
    Enter,
    Esc,
    Backspace,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum MouseKind {
    Down(Button),
    Up(Button),
    Drag(Button),
    Moved,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum MouseEncoding {
    /// `CSI < cb;x;y M`, `m` for a release.
    Sgr,
    /// `CSI M` and three bytes offset by 32; cells past 222 do not fit.
    X10,
    /// `CSI cb;x;y M` with `cb` offset by 32.
    Rxvt,
}

impl<'a> Arbitrary<'a> for Input {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut stream = Vec::new();
        let pieces = u.int_in_range(0..=512)?;
        for _ in 0..pieces {
            if u.is_empty() {
                break;
            }
            match u.int_in_range(0..=7)? {
                0 => stream.push(u.arbitrary()?),
                // Long runs of one byte grow unterminated sequences.
                1 => {
                    let byte = *u.choose(b"0;a\x1b")?;
                    let len = u.int_in_range(1..=1024)?;
                    stream.extend(std::iter::repeat_n(byte, len));
                }
                // A contiguous run of input bytes, where dictionary tokens land.
                2 => stream.extend(arb::short_bytes(u, 32)?),
                _ => stream.extend_from_slice(u.choose(FRAGMENTS)?),
            }
        }
        let events = (0..u.int_in_range(0..=32)?)
            .map(|_| {
                Ok(match u.arbitrary()? {
                    Sent::Paste(_) => Sent::Paste(paste_bytes(u)?),
                    sent => sent,
                })
            })
            .collect::<arbitrary::Result<_>>()?;
        let mut cuts = Vec::new();
        while !u.is_empty() && cuts.len() < 64 {
            cuts.push(u.int_in_range(0..=stream.len().max(64))?);
        }
        Ok(Self {
            stream,
            cuts,
            events,
        })
    }
}

/// Paste payloads mix text with raw bytes, including partial and invalid
/// UTF-8 and escape sequences.
fn paste_bytes(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for _ in 0..u.int_in_range(0..=6)? {
        match u.int_in_range(0u8..=2)? {
            0 => bytes.extend(arb::text(u, 4)?.into_bytes()),
            1 => bytes.extend(arb::short_bytes(u, 8)?),
            _ => bytes.extend_from_slice(u.choose(FRAGMENTS)?),
        }
    }
    Ok(bytes)
}

/// Feed `stream` in reads split at `cuts`, then let the escape timeout expire
/// and type one more key.
fn decode_in_reads(stream: &[u8], cuts: &[usize]) -> Vec<Event> {
    let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (stream.len() + 1)).collect();
    cuts.sort_unstable();
    let mut decoder = InputDecoder::default();
    let mut events = Vec::new();
    let mut start = 0;
    for end in cuts.into_iter().chain([stream.len()]) {
        events.extend(decoder.feed(&stream[start..end]));
        start = end;
    }
    events.extend(decoder.flush_timeout());
    events.extend(decoder.feed(b"a"));
    events
}

pub fn run(input: Input) {
    let whole = decode_in_reads(&input.stream, &[]);
    let split = decode_in_reads(&input.stream, &input.cuts);
    assert_eq!(whole, split, "events depend on how reads split the stream");

    let mut bytes = Vec::new();
    let mut expected = Vec::new();
    for sent in &input.events {
        if let Some(event) = sent.encode(&mut bytes) {
            expected.push(event);
        }
    }
    expected.push(key(KeyCode::Char('a'), KeyModifiers::empty()));
    assert_eq!(
        decode_in_reads(&bytes, &input.cuts),
        expected,
        "encoded events decode differently: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

/// Modifier bits as xterm numbers them: shift 1, alt 2, control 4, super 8.
fn modifiers(bits: u8) -> KeyModifiers {
    [
        KeyModifiers::SHIFT,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
        KeyModifiers::SUPER,
    ]
    .into_iter()
    .enumerate()
    .filter(|(i, _)| bits & (1 << i) != 0)
    .fold(KeyModifiers::empty(), |all, (_, m)| all | m)
}

/// A typed char shows SHIFT when it is uppercase.
fn typed(ch: char) -> KeyModifiers {
    if ch.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::empty()
    }
}

impl Sent {
    /// Append the bytes a terminal sends for this event and return the event
    /// they stand for, or `None` when this event has no such bytes.
    fn encode(&self, out: &mut Vec<u8>) -> Option<Event> {
        let mut push = |text: &str| out.extend_from_slice(text.as_bytes());
        match *self {
            Sent::Text { ch, alt } => {
                if ch.is_ascii_control() || (alt && matches!(ch, '[' | ']' | '_' | 'O')) {
                    return None;
                }
                if alt {
                    push("\x1b");
                }
                push(&ch.to_string());
                let alt = if alt {
                    KeyModifiers::ALT
                } else {
                    KeyModifiers::empty()
                };
                Some(key(KeyCode::Char(ch), typed(ch) | alt))
            }
            Sent::Control(byte) => {
                let (code, mods) = match byte {
                    b'\r' => (KeyCode::Enter, KeyModifiers::empty()),
                    b'\t' => (KeyCode::Tab, KeyModifiers::empty()),
                    0x7f => (KeyCode::Backspace, KeyModifiers::empty()),
                    0x00 => (KeyCode::Char(' '), KeyModifiers::CONTROL),
                    0x01..=0x1a => (
                        KeyCode::Char(char::from(b'a' + byte - 1)),
                        KeyModifiers::CONTROL,
                    ),
                    0x1c..=0x1f => (
                        KeyCode::Char(char::from(b"\\]^_"[usize::from(byte - 0x1c)])),
                        KeyModifiers::CONTROL,
                    ),
                    _ => return None,
                };
                out.push(byte);
                Some(key(code, mods))
            }
            Sent::Cursor { key: k, mods, ss3 } => {
                let (code, letter) = match k {
                    CursorKey::Up => (KeyCode::Up, 'A'),
                    CursorKey::Down => (KeyCode::Down, 'B'),
                    CursorKey::Right => (KeyCode::Right, 'C'),
                    CursorKey::Left => (KeyCode::Left, 'D'),
                    CursorKey::Home => (KeyCode::Home, 'H'),
                    CursorKey::End => (KeyCode::End, 'F'),
                };
                let mods = mods & 0xf;
                match (mods, ss3) {
                    (0, true) => push(&format!("\x1bO{letter}")),
                    (0, false) => push(&format!("\x1b[{letter}")),
                    _ => push(&format!("\x1b[1;{}{letter}", mods + 1)),
                }
                Some(key(code, modifiers(mods)))
            }
            Sent::Editing { key: k, mods } => {
                let (code, n) = match k {
                    EditingKey::Insert => (KeyCode::Insert, 2),
                    EditingKey::Delete => (KeyCode::Delete, 3),
                    EditingKey::PageUp => (KeyCode::PageUp, 5),
                    EditingKey::PageDown => (KeyCode::PageDown, 6),
                    EditingKey::Home { alternate } => {
                        (KeyCode::Home, if alternate { 7 } else { 1 })
                    }
                    EditingKey::End { alternate } => (KeyCode::End, if alternate { 8 } else { 4 }),
                };
                let mods = mods & 0xf;
                push(&csi_tilde(n, mods));
                Some(key(code, modifiers(mods)))
            }
            Sent::Function { n, mods, letter } => {
                let n = if (1..=20).contains(&n) { n } else { n % 20 + 1 };
                let mods = mods & 0xf;
                if letter && n <= 4 {
                    let letter = char::from(b'P' + n - 1);
                    if mods == 0 {
                        push(&format!("\x1bO{letter}"));
                    } else {
                        push(&format!("\x1b[1;{}{letter}", mods + 1));
                    }
                } else {
                    const CODES: [u8; 20] = [
                        11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33,
                        34,
                    ];
                    push(&csi_tilde(CODES[usize::from(n - 1)], mods));
                }
                Some(key(KeyCode::F(n), modifiers(mods)))
            }
            Sent::BackTab => {
                push("\x1b[Z");
                Some(key(KeyCode::BackTab, KeyModifiers::SHIFT))
            }
            Sent::Focus(gained) => {
                push(if gained { "\x1b[I" } else { "\x1b[O" });
                Some(if gained {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                })
            }
            Sent::Kitty { key: k, mods } => {
                let mods = mods & 0xf;
                let m = modifiers(mods);
                let (codepoint, code) = match k {
                    KittyKey::Char(ch) if !ch.is_control() => (u32::from(ch), KeyCode::Char(ch)),
                    KittyKey::Char(_) => return None,
                    KittyKey::Tab if m.contains(KeyModifiers::SHIFT) => (9, KeyCode::BackTab),
                    KittyKey::Tab => (9, KeyCode::Tab),
                    KittyKey::Enter => (13, KeyCode::Enter),
                    KittyKey::Esc => (27, KeyCode::Esc),
                    KittyKey::Backspace => (127, KeyCode::Backspace),
                };
                if mods == 0 {
                    push(&format!("\x1b[{codepoint}u"));
                } else {
                    push(&format!("\x1b[{codepoint};{}u", mods + 1));
                }
                Some(key(code, m))
            }
            Sent::Mouse {
                kind,
                column,
                row,
                mods,
                encoding,
            } => encode_mouse(out, kind, column, row, mods, encoding),
            Sent::Paste(ref payload) => {
                let mut payload = payload.clone();
                while let Some(at) = payload.windows(6).position(|w| w == b"\x1b[201~") {
                    payload.drain(at..at + 6);
                }
                push("\x1b[200~");
                out.extend_from_slice(&payload);
                out.extend_from_slice(b"\x1b[201~");
                Some(Event::Paste(String::from_utf8_lossy(&payload).into_owned()))
            }
        }
    }
}

fn csi_tilde(n: u8, mods: u8) -> String {
    if mods == 0 {
        format!("\x1b[{n}~")
    } else {
        format!("\x1b[{n};{}~", mods + 1)
    }
}

fn encode_mouse(
    out: &mut Vec<u8>,
    kind: MouseKind,
    column: u16,
    row: u16,
    mods: u8,
    encoding: MouseEncoding,
) -> Option<Event> {
    let button = |b: Button| match b {
        Button::Left => (0, MouseButton::Left),
        Button::Middle => (1, MouseButton::Middle),
        Button::Right => (2, MouseButton::Right),
    };
    let release = matches!(kind, MouseKind::Up(_));
    let (code, decoded) = match kind {
        MouseKind::Down(b) => (button(b).0, MouseEventKind::Down(button(b).1)),
        MouseKind::Up(b) => match encoding {
            MouseEncoding::Sgr => (button(b).0, MouseEventKind::Up(button(b).1)),
            // Legacy encodings report every release as button 3.
            _ => (3, MouseEventKind::Up(MouseButton::Left)),
        },
        MouseKind::Drag(b) => (32 + button(b).0, MouseEventKind::Drag(button(b).1)),
        MouseKind::Moved => (35, MouseEventKind::Moved),
        MouseKind::ScrollUp => (64, MouseEventKind::ScrollUp),
        MouseKind::ScrollDown => (65, MouseEventKind::ScrollDown),
        MouseKind::ScrollLeft => (66, MouseEventKind::ScrollLeft),
        MouseKind::ScrollRight => (67, MouseEventKind::ScrollRight),
    };
    // Mouse reports carry shift (4), alt (8) and control (16).
    let cb = code | (mods & 0b111) << 2;
    let modifiers = modifiers(mods & 0b111);
    match encoding {
        MouseEncoding::Sgr => {
            let (x, y) = (column.checked_add(1)?, row.checked_add(1)?);
            let end = if release { 'm' } else { 'M' };
            out.extend_from_slice(format!("\x1b[<{cb};{x};{y}{end}").as_bytes());
        }
        MouseEncoding::X10 => {
            let x = u8::try_from(column.checked_add(33)?).ok()?;
            let y = u8::try_from(row.checked_add(33)?).ok()?;
            out.extend_from_slice(&[0x1b, b'[', b'M', cb + 32, x, y]);
        }
        MouseEncoding::Rxvt => {
            let (x, y) = (column.checked_add(1)?, row.checked_add(1)?);
            out.extend_from_slice(format!("\x1b[{};{x};{y}M", cb + 32).as_bytes());
        }
    }
    Some(Event::Mouse(MouseEvent {
        kind: decoded,
        column,
        row,
        modifiers,
    }))
}
