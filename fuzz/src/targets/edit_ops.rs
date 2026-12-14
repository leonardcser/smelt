//! Direct edit/window fuzzing. This is the low-dependency counterpart to
//! `smelt_loop`: it drives `smelt_edit::Ui`, buffers, window layout, vim key
//! handling, mouse dispatch, resize, and rendering without the full TUI app.
//!
//! The editor hands insert-mode typing and paste to its host, so text enters
//! here the way the prompt's paste puts it in: one undo step over the buffer
//! API. Vim edits are checked against undo: undoing them restores the text
//! they started from, and redoing them restores their result.

use crate::arb;
use arbitrary::{Arbitrary, Unstructured};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use serde::{Deserialize, Serialize};
use smelt_edit::{
    BufCreateOpts, BufId, Constraint, Event, LayoutTree, Status, Ui, UndoGroup, VimMode, WinId,
    WindowConfig,
};

const MAX_OPS: usize = 96;
const MAX_KEYS: usize = 16;
const WIDTH: u16 = 40;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    vim: bool,
    initial: Text,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Op {
    Insert {
        pos: u32,
        text: Text,
    },
    InsertCurated {
        pos: u32,
        grapheme: u8,
    },
    Replace {
        start: u32,
        end: u32,
        text: Text,
    },
    ReplaceCurated {
        start: u32,
        end: u32,
        grapheme: u8,
    },
    SetCursor {
        pos: u32,
    },
    KeyChar {
        ch: KeyChar,
        ctrl: bool,
        shift: bool,
        alt: bool,
    },
    Special {
        idx: u8,
        shift: bool,
    },
    /// Keys from vim's command alphabet, so sequences such as `"ayi(`, `>ip`
    /// or `3<C-a>` come up far more often than random characters allow.
    VimKeys(Vec<u8>),
    /// Vim keys without undo and redo, followed by an undo/redo round trip.
    UndoRoundTrip(Vec<u8>),
    Mouse {
        kind: u8,
        button: u8,
        row: u8,
        col: u8,
    },
    Resize {
        w: u8,
        h: u8,
    },
    ToggleWrap,
}

/// Text biased to the width and segmentation edge cases of [`arb::text`].
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Text(String);

impl<'a> Arbitrary<'a> for Text {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self(arb::text(u, 16)?))
    }
}

/// A typed character, biased like [`arb::char`].
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct KeyChar(char);

impl<'a> Arbitrary<'a> for KeyChar {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self(arb::char(u)?))
    }
}

/// Keys `VimKeys` draws from, Control chords last.
const VIM_KEYS: &[u8] =
    b"hjklwbeWBEge0^$GgfFtT;,%()[]{}<>'`\"mxXdDcCsSyYpPrRuU~JiaIAoOvV.nN*#/?123_+-zZ\x1b";
const VIM_CTRL_KEYS: &[char] = &['a', 'x', 'r', 'o', 'i', 'u', 'd', 'v'];
/// Keys that undo or redo, which `UndoRoundTrip` leaves out of its edit.
const UNDO_KEYS: &[KeyEvent] = &[
    key(KeyCode::Char('u'), KeyModifiers::NONE),
    key(KeyCode::Char('U'), KeyModifiers::NONE),
    key(KeyCode::Char('r'), KeyModifiers::CONTROL),
];

const SPECIALS: &[KeyCode] = &[
    KeyCode::Enter,
    KeyCode::Esc,
    KeyCode::Backspace,
    KeyCode::Tab,
    KeyCode::Up,
    KeyCode::Down,
    KeyCode::Left,
    KeyCode::Right,
    KeyCode::Home,
    KeyCode::End,
    KeyCode::PageUp,
    KeyCode::PageDown,
    KeyCode::Delete,
];

pub fn run(input: Input) {
    let mut ui = Ui::new();
    ui.set_terminal_size(WIDTH, 10);
    let buf = ui.buf_create(BufCreateOpts::default());
    ui.buf_mut(buf)
        .unwrap()
        .set_source(plain_text(&input.initial.0));
    ui.buf_mut(buf).unwrap().sync_after_edit(WIDTH);
    let win = ui
        .win_open_split(
            buf,
            WindowConfig {
                vim_enabled: input.vim,
                ..Default::default()
            },
        )
        .expect("open fuzz window");
    ui.set_layout(LayoutTree::vbox(vec![(
        Constraint::Fill,
        LayoutTree::leaf(win),
    )]));
    ui.set_focus(win);

    for op in input.ops.into_iter().take(MAX_OPS) {
        match op {
            Op::Insert { pos, text } => {
                let pos = pos as usize;
                host_paste(&mut ui, buf, win, pos..pos, &plain_text(&text.0));
            }
            Op::InsertCurated { pos, grapheme } => {
                let pos = pos as usize;
                host_paste(&mut ui, buf, win, pos..pos, curated_grapheme(grapheme));
            }
            Op::Replace { start, end, text } => host_paste(
                &mut ui,
                buf,
                win,
                start as usize..end as usize,
                &plain_text(&text.0),
            ),
            Op::ReplaceCurated {
                start,
                end,
                grapheme,
            } => host_paste(
                &mut ui,
                buf,
                win,
                start as usize..end as usize,
                curated_grapheme(grapheme),
            ),
            Op::SetCursor { pos } => {
                let source = ui.buf(buf).unwrap().source();
                let p = smelt_text::snap_grapheme(source, (pos as usize).min(source.len()));
                ui.win_mut(win).unwrap().set_cpos(p);
            }
            Op::KeyChar {
                ch,
                ctrl,
                shift,
                alt,
            } => {
                let c = if ch.0 == smelt_buffer::ATTACHMENT_MARKER {
                    '?'
                } else {
                    ch.0
                };
                press(&mut ui, buf, key(KeyCode::Char(c), mods(ctrl, shift, alt)));
            }
            Op::Special { idx, shift } => {
                let code = SPECIALS[(idx as usize) % SPECIALS.len()];
                press(&mut ui, buf, key(code, mods(false, shift, false)));
            }
            Op::VimKeys(keys) => {
                for k in keys.into_iter().take(MAX_KEYS) {
                    press(&mut ui, buf, vim_key(k));
                }
            }
            Op::UndoRoundTrip(keys) => undo_round_trip(&mut ui, buf, win, &keys),
            Op::Mouse {
                kind,
                button,
                row,
                col,
            } => {
                dispatch(
                    &mut ui,
                    Event::Mouse(MouseEvent {
                        kind: mouse_kind(kind, button),
                        row: u16::from(row % 20),
                        column: u16::from(col % 80),
                        modifiers: KeyModifiers::NONE,
                    }),
                );
            }
            Op::Resize { w, h } => {
                let w = u16::from(w % 120).max(1);
                let h = u16::from(h % 40).max(1);
                dispatch(&mut ui, Event::Resize(w, h));
            }
            Op::ToggleWrap => {
                if let Some(w) = ui.win_mut(win) {
                    w.configure(|c| c.wrap = !c.wrap);
                }
            }
        }
        let _ = ui.snapshot();
        assert_window_invariants(&mut ui, buf, win);
    }
}

fn plain_text(s: &str) -> String {
    s.replace(smelt_buffer::ATTACHMENT_MARKER, "")
}

fn curated_grapheme(index: u8) -> &'static str {
    const GRAPHEMES: &[&str] = &[
        "e\u{301}",
        "9\u{fe0f}",
        "👩\u{200d}💻",
        "🇨🇦",
        "\u{600} ",
        "\u{915}\u{94d}\u{937}",
        "👨\u{200d}👩\u{200d}👧\u{200d}👦",
    ];
    GRAPHEMES[index as usize % GRAPHEMES.len()]
}

/// Paste `text` over `range` as the prompt does: one undo step, then the
/// cursor after the pasted text. Offsets snap to graphemes first, as a host's
/// stale offsets must.
fn host_paste(ui: &mut Ui, buf: BufId, win: WinId, range: std::ops::Range<usize>, text: &str) {
    let source = ui.buf(buf).unwrap().source().to_string();
    let start = smelt_text::snap_grapheme(&source, range.start.min(source.len()));
    let end = smelt_text::snap_grapheme(&source, range.end.min(source.len())).max(start);
    let buffer = ui.buf_mut(buf).unwrap();
    buffer.history.begin(UndoGroup::Own, start);
    buffer.text_mut().replace_range(start..end, text);
    let expected = format!(
        "{}{text}{}",
        smelt_text::slice(&source, 0..start),
        smelt_text::slice(&source, end..source.len())
    );
    assert_eq!(buffer.source(), expected, "paste did not splice its text");
    let cursor = smelt_text::ceil_grapheme(buffer.source(), start + text.len());
    buffer.sync_after_edit(WIDTH);
    let window = ui.win_mut(win).unwrap();
    window.clear_selection_anchor();
    window.set_cpos(cursor);
    window.clamp_anchors_to_source(&expected);
}

/// Apply vim `keys` without undo or redo from a clean Normal mode, then undo
/// until the text they started from comes back and redo as many steps.
fn undo_round_trip(ui: &mut Ui, buf: BufId, win: WinId, keys: &[u8]) {
    if !ui.win(win).unwrap().vim_enabled() || !reset_to_normal(ui, buf, win) {
        return;
    }
    let before = source(ui, buf);
    for &k in keys.iter().take(MAX_KEYS) {
        let event = vim_key(k);
        if !UNDO_KEYS.contains(&event) {
            press(ui, buf, event);
        }
    }
    if !reset_to_normal(ui, buf, win) {
        return;
    }
    let after = source(ui, buf);
    let mut undone = 0;
    while source(ui, buf) != before {
        assert!(
            undone < MAX_KEYS,
            "undo did not restore {before:?} from {after:?}; reached {:?}",
            source(ui, buf)
        );
        press(ui, buf, key(KeyCode::Char('u'), KeyModifiers::NONE));
        undone += 1;
    }
    for _ in 0..undone {
        press(ui, buf, key(KeyCode::Char('r'), KeyModifiers::CONTROL));
    }
    assert_eq!(
        source(ui, buf),
        after,
        "redoing {undone} undone steps from {before:?}"
    );
}

/// Escape out of insert, visual and pending commands. Returns whether the
/// window reached Normal mode.
fn reset_to_normal(ui: &mut Ui, buf: BufId, win: WinId) -> bool {
    for _ in 0..2 {
        press(ui, buf, key(KeyCode::Esc, KeyModifiers::NONE));
    }
    ui.win(win).unwrap().vim_mode() == VimMode::Normal
}

fn source(ui: &Ui, buf: BufId) -> String {
    ui.buf(buf).unwrap().source().to_string()
}

fn vim_key(k: u8) -> KeyEvent {
    let index = usize::from(k) % (VIM_KEYS.len() + VIM_CTRL_KEYS.len());
    match VIM_KEYS.get(index) {
        Some(0x1b) => key(KeyCode::Esc, KeyModifiers::NONE),
        Some(&c) => key(KeyCode::Char(char::from(c)), KeyModifiers::NONE),
        None => key(
            KeyCode::Char(VIM_CTRL_KEYS[index - VIM_KEYS.len()]),
            KeyModifiers::CONTROL,
        ),
    }
}

/// Dispatch a key. A key the editor passes through to its host, as it does
/// insert-mode typing, leaves the text alone.
fn press(ui: &mut Ui, buf: BufId, event: KeyEvent) {
    let before = source(ui, buf);
    if dispatch(ui, Event::Key(event)) == Status::Ignored {
        assert_eq!(
            source(ui, buf),
            before,
            "ignored key {event:?} changed the text"
        );
    }
}

fn dispatch(ui: &mut Ui, ev: Event) -> Status {
    let mut lua = lua_noop;
    ui.dispatch_event(ev, &mut lua)
}

fn lua_noop(_handle: smelt_edit::LuaHandle, _win: WinId, _payload: &smelt_edit::Payload) {}

const fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn mods(ctrl: bool, shift: bool, alt: bool) -> KeyModifiers {
    let mut m = KeyModifiers::NONE;
    if ctrl {
        m |= KeyModifiers::CONTROL;
    }
    if shift {
        m |= KeyModifiers::SHIFT;
    }
    if alt {
        m |= KeyModifiers::ALT;
    }
    m
}

fn mouse_kind(kind: u8, button: u8) -> MouseEventKind {
    let b = match button % 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        _ => MouseButton::Middle,
    };
    match kind % 8 {
        0 => MouseEventKind::Down(b),
        1 => MouseEventKind::Up(b),
        2 => MouseEventKind::Drag(b),
        3 => MouseEventKind::Moved,
        4 => MouseEventKind::ScrollDown,
        5 => MouseEventKind::ScrollUp,
        6 => MouseEventKind::ScrollLeft,
        _ => MouseEventKind::ScrollRight,
    }
}

fn assert_window_invariants(ui: &mut Ui, buf: BufId, win: WinId) {
    let source = source(ui, buf);
    let len = source.len();
    let w = ui.win_mut(win).unwrap();
    assert!(
        w.cpos() <= len,
        "cursor beyond source: {} > {len}",
        w.cpos()
    );
    assert_eq!(
        smelt_text::snap_grapheme(&source, w.cpos()),
        w.cpos(),
        "cursor inside grapheme"
    );
    if let Some(anchor) = w.selection_anchor() {
        assert!(
            anchor <= len,
            "selection anchor beyond source: {anchor} > {len}"
        );
        assert_eq!(
            smelt_text::snap_grapheme(&source, anchor),
            anchor,
            "selection anchor inside grapheme"
        );
    }
}
