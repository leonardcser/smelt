//! Random paint sequences over `smelt_term::Grid`, presented frame by frame
//! the way the app presents them.
//!
//! After every op the wide-grapheme invariant holds: a continuation cell sits
//! only right of a two-cell grapheme, and every two-cell grapheme has one.
//!
//! At every frame:
//!   - the frame's snapshot text and styles parse back to the same frame;
//!   - the bytes `Compositor::flush_frame` writes, fed to `vt100` across all
//!     frames so far, show every cell of the frame with its style;
//!   - the bytes `flush_diff` writes for `Grid::diff` against the previous
//!     frame turn a terminal showing that frame into one showing this one.
//!
//! `vt100` measures some graphemes differently from smelt (ZWJ sequences,
//! flags), so a frame holding one is presented unchecked and the next frame
//! the terminal can show is redrawn in full and checked again.

use crate::arb;
use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smelt_style::style::{Color, Style};
use smelt_term::geometry::Rect;
use smelt_term::grid::Grid;
use smelt_term::{display_width, flush_diff, ColorDepth, Compositor, SnapshotFrame};
use std::collections::HashMap;
use std::num::NonZeroU16;

/// Scalars for the APIs that take one `char`, lone combining marks included.
const SCALARS: &[char] = &[' ', '.', 'a', '#', '漢', '🌟', '\u{308}', '\u{fe0f}'];

const MAX_OPS: usize = 128;
const MAX_WIDTH: u16 = 20;
const MAX_HEIGHT: u16 = 8;

#[derive(Debug, Serialize, Deserialize)]
enum Op {
    SetSymbol {
        x: u16,
        y: u16,
        symbol: String,
        #[serde(with = "StyleDef")]
        style: Style,
    },
    PutStr {
        x: u16,
        y: u16,
        text: String,
        #[serde(with = "StyleDef")]
        style: Style,
    },
    PutChar {
        x: u16,
        y: u16,
        ch: char,
        #[serde(with = "ColorDef")]
        fg: Color,
    },
    PutStrFg {
        x: u16,
        y: u16,
        text: String,
        #[serde(with = "ColorDef")]
        fg: Color,
    },
    Fill {
        #[serde(with = "RectDef")]
        rect: Rect,
        ch: char,
        #[serde(with = "StyleDef")]
        style: Style,
    },
    Clear {
        #[serde(with = "RectDef")]
        rect: Rect,
    },
    ClearAll,
    /// `Grid::scroll_rows` over the rows `top..bottom`, as a transcript
    /// scrolls; out-of-range values wrap into the grid.
    ScrollRows {
        top: u16,
        bottom: u16,
        dy: i16,
    },
    /// Resize the grid and the terminal.
    Resize {
        width: u16,
        height: u16,
    },
    /// Make the next frame a full redraw.
    Redraw,
    /// Present the grid and check it, then keep painting over it.
    Frame,
}

impl<'a> Arbitrary<'a> for Op {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let x = |u: &mut Unstructured<'_>| u.int_in_range(0..=MAX_WIDTH - 1);
        let y = |u: &mut Unstructured<'_>| u.int_in_range(0..=MAX_HEIGHT - 1);
        Ok(match u.int_in_range(0..=12u8)? {
            0 | 1 => Op::SetSymbol {
                x: x(u)?,
                y: y(u)?,
                symbol: arb::grapheme(u)?.to_owned(),
                style: arb::style(u)?,
            },
            2 | 3 => Op::PutStr {
                x: x(u)?,
                y: y(u)?,
                text: graphemes(u)?,
                style: arb::style(u)?,
            },
            4 => Op::PutChar {
                x: x(u)?,
                y: y(u)?,
                ch: *u.choose(SCALARS)?,
                fg: arb::color(u)?.unwrap_or(Color::Reset),
            },
            5 => Op::PutStrFg {
                x: x(u)?,
                y: y(u)?,
                text: graphemes(u)?,
                fg: arb::color(u)?.unwrap_or(Color::Reset),
            },
            6 => Op::Fill {
                rect: rect(u)?,
                ch: *u.choose(SCALARS)?,
                style: arb::style(u)?,
            },
            7 => Op::Clear { rect: rect(u)? },
            8 => Op::ClearAll,
            9 => Op::ScrollRows {
                top: y(u)?,
                bottom: y(u)?,
                dy: u.int_in_range(-4..=4)?,
            },
            10 => {
                if u.ratio(1, 4)? {
                    Op::Resize {
                        width: u.int_in_range(1..=MAX_WIDTH)?,
                        height: u.int_in_range(1..=MAX_HEIGHT)?,
                    }
                } else {
                    Op::Redraw
                }
            }
            _ => Op::Frame,
        })
    }
}

/// Serde mirrors of the foreign grid types carried by [`Op`].
#[derive(Serialize, Deserialize)]
#[serde(remote = "Color")]
enum ColorDef {
    Reset,
    Black,
    DarkGrey,
    Red,
    DarkRed,
    Green,
    DarkGreen,
    Yellow,
    DarkYellow,
    Blue,
    DarkBlue,
    Magenta,
    DarkMagenta,
    Cyan,
    DarkCyan,
    White,
    Grey,
    Rgb { r: u8, g: u8, b: u8 },
    AnsiValue(u8),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Style")]
struct StyleDef {
    #[serde(with = "optional_color")]
    fg: Option<Color>,
    #[serde(with = "optional_color")]
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    crossedout: bool,
    reverse: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Rect")]
struct RectDef {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

mod optional_color {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Wrapped(#[serde(with = "ColorDef")] Color);

    pub fn serialize<S: Serializer>(color: &Option<Color>, s: S) -> Result<S::Ok, S::Error> {
        color.map(Wrapped).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Color>, D::Error> {
        Ok(Option::<Wrapped>::deserialize(d)?.map(|Wrapped(color)| color))
    }
}

fn rect(u: &mut Unstructured<'_>) -> arbitrary::Result<Rect> {
    Ok(Rect::new(
        u.int_in_range(0..=MAX_WIDTH - 1)?,
        u.int_in_range(0..=MAX_HEIGHT - 1)?,
        u.int_in_range(0..=10)?,
        u.int_in_range(0..=4)?,
    ))
}

fn graphemes(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    (0..u.int_in_range(0..=8)?)
        .map(|_| arb::grapheme(u))
        .collect()
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    width: u8,
    height: u8,
    ops: Vec<Op>,
}

pub fn run(input: Input) {
    // Colors must reach the terminal even under NO_COLOR.
    crossterm::style::force_color_output(true);
    let width = (u16::from(input.width) % MAX_WIDTH).max(1);
    let height = (u16::from(input.height) % MAX_HEIGHT).max(1);
    let mut grid = Grid::new(width, height);
    let mut terminal = Terminal::new(width, height);
    for op in input.ops.into_iter().take(MAX_OPS) {
        apply(&mut grid, &mut terminal, op);
        assert_wide_invariant(&grid);
    }
    terminal.present(&grid);
}

fn apply(grid: &mut Grid, terminal: &mut Terminal, op: Op) {
    match op {
        Op::SetSymbol {
            x,
            y,
            symbol,
            style,
        } => grid.as_mut_slice().set_symbol(x, y, &symbol, style),
        Op::PutStr { x, y, text, style } => {
            grid.as_mut_slice().put_str(x, y, &text, style);
        }
        Op::PutChar { x, y, ch, fg } => grid.as_mut_slice().put_char(x, y, ch, fg),
        Op::PutStrFg { x, y, text, fg } => {
            grid.as_mut_slice().put_str_fg(x, y, &text, fg);
        }
        Op::Fill { rect, ch, style } => grid.as_mut_slice().fill(rect, ch, style),
        Op::Clear { rect } => grid.slice_mut(rect).clear(),
        Op::ClearAll => grid.clear_all(),
        Op::ScrollRows { top, bottom, dy } => {
            let height = grid.height();
            let top = top % height;
            let bottom = top + 1 + bottom % (height - top);
            let rows = bottom - top;
            if rows >= 2 && dy != 0 {
                let distance = 1 + dy.unsigned_abs() % (rows - 1);
                let dy = distance as i16 * dy.signum();
                grid.scroll_rows(top, bottom, dy);
            }
        }
        Op::Resize { width, height } => {
            let width = width.clamp(1, MAX_WIDTH);
            let height = height.clamp(1, MAX_HEIGHT);
            grid.resize(width, height);
            terminal.resize(width, height);
        }
        Op::Redraw => terminal.compositor.force_redraw(),
        Op::Frame => terminal.present(grid),
    }
}

fn assert_wide_invariant(grid: &Grid) {
    for y in 0..grid.height() {
        for x in 0..grid.width() {
            let symbol = &grid.cell(x, y).symbol;
            if symbol.is_continuation() {
                assert!(x > 0, "continuation at column 0 of row {y}");
                let lead = &grid.cell(x - 1, y).symbol;
                assert_eq!(
                    lead.width(),
                    2,
                    "orphaned continuation at ({x},{y}) after {lead:?}"
                );
            }
            if symbol.width() == 2 {
                assert!(
                    x + 1 < grid.width() && grid.cell(x + 1, y).symbol.is_continuation(),
                    "two-cell {symbol:?} at ({x},{y}) has no continuation"
                );
            }
        }
    }
}

/// The compositor, the terminal it writes to, and the last frame presented.
struct Terminal {
    compositor: Compositor,
    screen: vt100::Parser,
    /// Whether `screen` shows the last frame cell for cell.
    in_sync: bool,
    previous: Option<Grid>,
    /// Whether `vt100` shows each symbol as smelt measures it.
    shows: HashMap<String, bool>,
}

fn parser(width: u16, height: u16) -> vt100::Parser {
    let size = |n: u16| NonZeroU16::new(n).expect("grids are at least 1x1");
    vt100::Parser::new(size(height), size(width), 0)
}

/// The bytes a fresh compositor writes to draw `grid`.
fn full_redraw(grid: &Grid) -> Vec<u8> {
    let mut compositor = Compositor::new(grid.width(), grid.height());
    let frame = compositor.begin_copy(grid);
    let mut out = Vec::new();
    compositor
        .flush_frame(&mut out, frame)
        .expect("write to a Vec");
    out
}

impl Terminal {
    fn new(width: u16, height: u16) -> Self {
        Self {
            compositor: Compositor::new(width, height),
            screen: parser(width, height),
            in_sync: true,
            previous: None,
            shows: HashMap::new(),
        }
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.compositor.resize(width, height);
        // Content left on a resized terminal is unspecified; the compositor
        // redraws all of it.
        self.screen = parser(width, height);
        self.previous = None;
    }

    /// Whether `vt100` shows every symbol of `grid` as smelt measures it.
    fn can_show(&mut self, grid: &Grid) -> bool {
        (0..grid.height()).all(|y| {
            grid.row(y).iter().all(|cell| {
                let symbol = cell.symbol.as_str();
                cell.symbol.is_continuation()
                    || *self
                        .shows
                        .entry(symbol.to_owned())
                        .or_insert_with(|| shows_as_measured(symbol))
            })
        })
    }

    fn present(&mut self, grid: &Grid) {
        assert_snapshot_round_trip(grid);
        let showable = self.can_show(grid);
        if showable && !self.in_sync {
            self.compositor.force_redraw();
            self.screen = parser(grid.width(), grid.height());
        }
        let frame = self.compositor.begin_copy(grid);
        let mut out = Vec::new();
        self.compositor
            .flush_frame(&mut out, frame)
            .expect("write to a Vec");
        self.screen.process(&out);
        self.in_sync = showable;
        if showable {
            assert_screen_shows(self.screen.screen(), grid, "compositor");
        }

        if let Some(previous) = self.previous.take() {
            if showable
                && (previous.width(), previous.height()) == (grid.width(), grid.height())
                && self.can_show(&previous)
            {
                let mut screen = parser(grid.width(), grid.height());
                screen.process(&full_redraw(&previous));
                let mut out = Vec::new();
                flush_diff(&mut out, grid.diff(&previous)).expect("write to a Vec");
                screen.process(&out);
                assert_screen_shows(screen.screen(), grid, "flush_diff");
            }
        }
        self.previous = Some(grid.clone());
    }
}

/// Whether `vt100` draws `symbol` as one cell of smelt's width for it.
fn shows_as_measured(symbol: &str) -> bool {
    let width = display_width(symbol);
    let mut screen = parser(4, 1);
    screen.process(symbol.as_bytes());
    let screen = screen.screen();
    let cell = screen.cell(0, 0).expect("cell 0,0");
    cell.contents() == symbol
        && screen.cursor_position() == (0, width)
        && cell.is_wide() == (width == 2)
}

/// Assert that `screen` shows every cell of `grid`, as text and style.
fn assert_screen_shows(screen: &vt100::Screen, grid: &Grid, path: &str) {
    let depth = smelt_term::color_depth();
    for y in 0..grid.height() {
        for x in 0..grid.width() {
            let cell = grid.cell(x, y);
            let shown = screen.cell(y, x).expect("screen matches the grid size");
            let at = format!("({x},{y}) through {path}");
            if cell.symbol.is_continuation() {
                assert!(shown.is_wide_continuation(), "{at}: no continuation");
                continue;
            }
            let contents = Some(shown.contents()).filter(|c| !c.is_empty());
            assert_eq!(
                contents.unwrap_or(" "),
                cell.symbol.as_str(),
                "{at}: wrong text"
            );
            let mut style = cell.style();
            if depth == ColorDepth::Palette256 {
                style.fg = style.fg.map(Color::to_palette);
                style.bg = style.bg.map(Color::to_palette);
            }
            crate::vt::assert_style(shown, style, &at);
        }
    }
}

fn assert_snapshot_round_trip(grid: &Grid) {
    let frame = SnapshotFrame::from_grid(grid);
    let (text, styles) = (frame.text(), frame.styles_text());
    let parsed = SnapshotFrame::parse(&text, &styles);
    assert_eq!(
        (parsed.width, parsed.height),
        (frame.width, frame.height),
        "snapshot size drifted:\n{styles}"
    );
    assert_eq!(parsed.rows, frame.rows, "snapshot text drifted:\n{text}");
    assert_eq!(
        parsed.styles, frame.styles,
        "snapshot styles drifted:\n{styles}"
    );
}
