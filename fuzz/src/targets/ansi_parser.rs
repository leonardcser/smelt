//! ANSI transcript parsing (`smelt_ansi`) and its wrap and emit path in
//! `smelt_transcript`. Three inputs reach it: raw process bytes after the
//! product's lossy UTF-8 conversion, text mixed with whole, broken and
//! unterminated escape sequences, and lines of well-formed sequences that a
//! terminal emulator reads the same way.
//!
//! Every text must parse into spans with no empty span, no two neighbours of
//! one style, and no control char but tab. Parsing it whole must give the
//! lines that parsing it line by line gives, and the state-only scan must
//! carry the same style from line to line. Wrap ranges must cover the text in
//! order on grapheme boundaries within the width, and emitting them must
//! print that text. The well-formed lines must also show the same text with
//! the same styles in `vt100`.

use crate::arb;
use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Serialize};
use smelt_ansi::{
    advance_ansi_state, parse_ansi, parse_ansi_lines, parse_ansi_with_state, AnsiSpan, AnsiState,
};
use smelt_core::buffer::{BufCreateOpts, BufId, Buffer};
use smelt_core::theme::Theme;
use smelt_style::cell_width;
use smelt_transcript::content::ansi::{emit_ansi_row, wrap_ansi};
use smelt_transcript::content::builder::render_into;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    width: u8,
    /// Lines of well-formed escape sequences and plain text.
    #[arbitrary(with = terminal_lines)]
    lines: Vec<Vec<Piece>>,
    #[arbitrary(with = ansi_text)]
    text: String,
    /// Raw process output, decoded lossily.
    #[arbitrary(with = raw_bytes)]
    bytes: Vec<u8>,
}

/// One part of a well-formed line. Fields are sanitized when the line is
/// built, so any JSON value stays a sequence `vt100` reads like the parser.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Piece {
    /// Text in [`TERMINAL_CHARS`].
    Text(String),
    Sgr(Vec<Sgr>),
    /// A control sequence that changes no cell: a final byte `vt100` ignores,
    /// after parameter and intermediate bytes.
    Csi {
        params: String,
        final_byte: u8,
    },
    /// An OSC ended by BEL or ST.
    Osc {
        payload: String,
        bel: bool,
    },
    /// A DCS, SOS, PM or APC string (`kind` picks one) ended by ST.
    ControlString {
        kind: u8,
        payload: String,
    },
    /// An escape with intermediates, such as `ESC ( B`, or a two-byte escape
    /// that changes no cell.
    Escape {
        intermediates: String,
        final_byte: u8,
    },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Sgr {
    /// An empty parameter, which resets.
    Empty,
    /// A code from [`SGR_CODES`].
    Code(u8),
    Fg256 {
        index: u8,
        colon: bool,
    },
    Bg256 {
        index: u8,
        colon: bool,
    },
    FgRgb {
        r: u8,
        g: u8,
        b: u8,
        colon: bool,
    },
    BgRgb {
        r: u8,
        g: u8,
        b: u8,
        colon: bool,
    },
}

/// SGR codes `vt100` applies as the parser does, or ignores, as the parser
/// ignores them or sets only crossed-out, which `vt100` does not track.
const SGR_CODES: &[u8] = &[
    0, 1, 2, 3, 4, 5, 7, 8, 9, 22, 23, 24, 27, 29, 30, 31, 32, 33, 34, 35, 36, 37, 39, 40, 41, 42,
    43, 44, 45, 46, 47, 49, 53, 90, 91, 92, 93, 94, 95, 96, 97, 100, 101, 102, 103, 104, 105, 106,
    107,
];

/// CSI final bytes `vt100` ignores, with or without a private marker.
const INERT_CSI_FINALS: &[u8] = b"INOQRUVWYZ\\]^_acegijknopqsuvwxyz{|}~";

/// Two-byte escapes `vt100` ignores or that only switch keypad modes.
const INERT_ESC_FINALS: &[u8] =
    b"0123456<=>?@ABCDEFGHIJKLNOQRSTUVWYZ\\`abdefghijklmnopqrstuvwxyz{|}~";

/// Text chars one cell wide or two in both `vt100` and smelt, none zero-width,
/// so every cell holds exactly one of them.
const TERMINAL_CHARS: &[char] = &['é', 'ß', '→', 'ｱ', '中', '界'];

fn raw_bytes(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<u8>> {
    arb::short_bytes(u, 1024)
}

/// Escape sequences whole, cut short, and run into text and line breaks.
const ESCAPE_FRAGMENTS: &[&str] = &[
    "\x1b",
    "\x1b[",
    "\x1b[0m",
    "\x1b[m",
    "\x1b[1;31m",
    "\x1b[38;5;208m",
    "\x1b[48:2::1:2:3m",
    "\x1b[4:3m",
    "\x1b[>4;2m",
    "\x1b[?25l",
    "\x1b[2J",
    "\x1b[1;1H",
    "\x1b[3",
    "\x1b]0;title\x07",
    "\x1b]8;;https://example.com\x1b\\",
    "\x1b]",
    "\x1bPq#0;2;0;0;0\x1b\\",
    "\x1bP",
    "\x1b_Gi=1;OK\x1b\\",
    "\x1bX",
    "\x1b^",
    "\x1b\\",
    "\x1b(B",
    "\x1b(",
    "\x1b#8",
    "\x1b%G",
    "\x1b7",
    "\x1bM",
    "\x07",
    "\x18",
    "\x1a",
    "\x08",
    "\r",
    "\r\n",
    "\n",
];

fn ansi_text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    let parts = u.int_in_range(0..=48)?;
    let mut text = String::new();
    for _ in 0..parts {
        match u.int_in_range(0u8..=5)? {
            0 | 1 => text.push_str(&arb::text(u, 3)?),
            2 | 3 => text.push_str(u.choose(ESCAPE_FRAGMENTS)?),
            4 => {
                text.push_str("\x1b[");
                for _ in 0..u.int_in_range(0..=6)? {
                    text.push(*u.choose(&['0', '1', '2', '5', '8', '9', ';', ':'])?);
                }
                text.push('m');
            }
            _ => {
                let byte = u.int_in_range(0x20u8..=0x7e)?;
                text.push('\x1b');
                text.push(char::from(byte));
            }
        }
    }
    Ok(text)
}

fn terminal_lines(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<Vec<Piece>>> {
    let lines = u.int_in_range(0..=6)?;
    (0..lines)
        .map(|_| {
            let pieces = u.int_in_range(0..=8)?;
            (0..pieces).map(|_| piece(u)).collect()
        })
        .collect()
}

fn piece(u: &mut Unstructured<'_>) -> arbitrary::Result<Piece> {
    Ok(match u.int_in_range(0u8..=7)? {
        0..=2 => {
            let len = u.int_in_range(1..=6)?;
            let text = (0..len)
                .map(|_| {
                    Ok(if u.ratio(1, 4)? {
                        *u.choose(TERMINAL_CHARS)?
                    } else {
                        char::from(u.int_in_range(0x20u8..=0x7e)?)
                    })
                })
                .collect::<arbitrary::Result<_>>()?;
            Piece::Text(text)
        }
        3 | 4 => {
            let params = u.int_in_range(0..=4)?;
            Piece::Sgr(
                (0..params)
                    .map(|_| {
                        Ok(match u.int_in_range(0u8..=7)? {
                            0 => Sgr::Empty,
                            1..=3 => Sgr::Code(*u.choose(SGR_CODES)?),
                            4 => Sgr::Fg256 {
                                index: u.arbitrary()?,
                                colon: u.arbitrary()?,
                            },
                            5 => Sgr::Bg256 {
                                index: u.arbitrary()?,
                                colon: u.arbitrary()?,
                            },
                            6 => Sgr::FgRgb {
                                r: u.arbitrary()?,
                                g: u.arbitrary()?,
                                b: u.arbitrary()?,
                                colon: u.arbitrary()?,
                            },
                            _ => Sgr::BgRgb {
                                r: u.arbitrary()?,
                                g: u.arbitrary()?,
                                b: u.arbitrary()?,
                                colon: u.arbitrary()?,
                            },
                        })
                    })
                    .collect::<arbitrary::Result<_>>()?,
            )
        }
        5 => Piece::Csi {
            params: ascii(u, 0x20..=0x3f, 6)?,
            final_byte: *u.choose(INERT_CSI_FINALS)?,
        },
        6 => {
            let payload = ascii(u, 0x20..=0x7e, 12)?;
            if u.arbitrary()? {
                Piece::Osc {
                    payload,
                    bel: u.arbitrary()?,
                }
            } else {
                Piece::ControlString {
                    kind: *u.choose(b"PX^_")?,
                    payload,
                }
            }
        }
        _ => {
            let intermediates = ascii(u, 0x20..=0x2f, 2)?;
            let final_byte = if intermediates.is_empty() {
                *u.choose(INERT_ESC_FINALS)?
            } else {
                u.int_in_range(0x30..=0x7e)?
            };
            Piece::Escape {
                intermediates,
                final_byte,
            }
        }
    })
}

/// Up to `max` chars from `range`.
fn ascii(
    u: &mut Unstructured<'_>,
    range: std::ops::RangeInclusive<u8>,
    max: usize,
) -> arbitrary::Result<String> {
    let len = u.int_in_range(0..=max)?;
    (0..len)
        .map(|_| Ok(char::from(u.int_in_range(range.clone())?)))
        .collect()
}

/// `byte` if it is in `range`, else moved into it by remainder.
fn within(byte: u8, range: std::ops::RangeInclusive<u8>) -> char {
    if range.contains(&byte) {
        return char::from(byte);
    }
    let span = range.end() - range.start() + 1;
    char::from(range.start() + byte % span)
}

/// `byte` if `allowed` holds it, else an allowed byte picked by remainder.
fn one_of(byte: u8, allowed: &[u8]) -> char {
    if allowed.contains(&byte) {
        return char::from(byte);
    }
    char::from(allowed[usize::from(byte) % allowed.len()])
}

/// A control-string payload: ASCII, since a terminal reads a string byte by
/// byte and takes 0x9C inside a UTF-8 char as ST, and no byte that would end
/// the string or the line.
fn payload(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .filter(|c| c.is_ascii() && !matches!(c, '\x07' | '\x18' | '\x1a' | '\x1b' | '\n'))
}

impl Piece {
    fn write(&self, out: &mut String) {
        match self {
            Piece::Text(text) => out.extend(
                text.chars()
                    .filter(|c| c.is_ascii_graphic() || *c == ' ' || TERMINAL_CHARS.contains(c)),
            ),
            Piece::Sgr(params) => {
                out.push_str("\x1b[");
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        out.push(';');
                    }
                    param.write(out);
                }
                out.push('m');
            }
            Piece::Csi { params, final_byte } => {
                out.push_str("\x1b[");
                out.extend(params.bytes().map(|b| within(b, 0x20..=0x3f)));
                out.push(one_of(*final_byte, INERT_CSI_FINALS));
            }
            Piece::Osc { payload: text, bel } => {
                out.push_str("\x1b]");
                out.extend(payload(text));
                out.push_str(if *bel { "\x07" } else { "\x1b\\" });
            }
            Piece::ControlString {
                kind,
                payload: text,
            } => {
                out.push('\x1b');
                out.push(one_of(*kind, b"PX^_"));
                out.extend(payload(text));
                out.push_str("\x1b\\");
            }
            Piece::Escape {
                intermediates,
                final_byte,
            } => {
                out.push('\x1b');
                if intermediates.is_empty() {
                    out.push(one_of(*final_byte, INERT_ESC_FINALS));
                } else {
                    out.extend(intermediates.bytes().map(|b| within(b, 0x20..=0x2f)));
                    out.push(within(*final_byte, 0x30..=0x7e));
                }
            }
        }
    }
}

impl Sgr {
    fn write(&self, out: &mut String) {
        let sep = |colon: bool| if colon { ':' } else { ';' };
        match *self {
            Sgr::Empty => {}
            Sgr::Code(code) => {
                if SGR_CODES.contains(&code) {
                    out.push_str(&code.to_string());
                }
            }
            Sgr::Fg256 { index, colon } | Sgr::Bg256 { index, colon } => {
                let base = if matches!(self, Sgr::Fg256 { .. }) {
                    38
                } else {
                    48
                };
                let s = sep(colon);
                out.push_str(&format!("{base}{s}5{s}{index}"));
            }
            Sgr::FgRgb { r, g, b, colon } | Sgr::BgRgb { r, g, b, colon } => {
                let base = if matches!(self, Sgr::FgRgb { .. }) {
                    38
                } else {
                    48
                };
                let s = sep(colon);
                out.push_str(&format!("{base}{s}2{s}{r}{s}{g}{s}{b}"));
            }
        }
    }
}

pub fn run(input: Input) {
    let width = usize::from(input.width % 80);
    let raw_text = String::from_utf8_lossy(&input.bytes);
    for text in [raw_text.as_ref(), &input.text] {
        check_text(text, width);
    }
    let lines: Vec<String> = input
        .lines
        .iter()
        .take(16)
        .map(|pieces| {
            // A leading cell keeps zero-width text off column 0, where a
            // terminal drops it.
            let mut line = String::from("X");
            for piece in pieces {
                piece.write(&mut line);
            }
            line
        })
        .collect();
    if !lines.is_empty() {
        let text = lines.join("\r\n");
        check_text(&text, width);
        check_terminal(&text, lines.len());
    }
}

fn check_text(text: &str, width: usize) {
    check_spans(text, &parse_ansi(text));

    // A line feed ends a line and a CR before it belongs to the break.
    let mut lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    for line in &mut lines[..last] {
        *line = line.strip_suffix('\r').unwrap_or(line);
    }
    let mut rendered = AnsiState::default();
    let mut scanned = AnsiState::default();
    let mut expected = Vec::new();
    for line in &lines {
        let spans = parse_ansi_with_state(line, &mut rendered);
        check_spans(line, &spans);
        advance_ansi_state(line, &mut scanned);
        assert_eq!(scanned, rendered, "state scan differs after {line:?}");
        expected.push(spans);
        check_wrap(line, width);
    }
    if text.is_empty() {
        expected.clear();
    }
    assert_eq!(
        parse_ansi_lines(text),
        expected,
        "whole text parses differently from its lines: {text:?}"
    );
}

fn check_spans(text: &str, spans: &[AnsiSpan]) {
    for span in spans {
        assert!(!span.text.is_empty(), "empty span from {text:?}");
        assert!(
            !span.text.chars().any(|ch| ch.is_control() && ch != '\t'),
            "control char in span {span:?} from {text:?}"
        );
    }
    for pair in spans.windows(2) {
        assert_ne!(
            pair[0].style, pair[1].style,
            "neighbour spans share a style in {text:?}"
        );
    }
}

fn check_wrap(line: &str, width: usize) {
    let (spans, ranges, boundaries) = wrap_ansi(line, width);
    let plain: String = spans.iter().map(|s| s.text.as_str()).collect();
    let mut offset = 0;
    assert_eq!(boundaries[0], 0);
    for (span, bounds) in spans.iter().zip(boundaries.windows(2)) {
        offset += span.text.len();
        assert_eq!(bounds[1], offset, "span boundaries of {line:?}");
    }
    assert_eq!(boundaries.len(), spans.len() + 1);

    let graphemes = crate::text_model::grapheme_boundaries(&plain);
    let mut covered = 0;
    for &(start, end) in &ranges {
        assert!(
            covered <= start && start <= end,
            "wrap ranges {ranges:?} out of order"
        );
        assert!(
            plain[covered..start].chars().all(|c| c == ' '),
            "wrap of {plain:?} skips more than spaces: {ranges:?}"
        );
        for edge in [start, end] {
            assert!(
                graphemes.contains(&edge),
                "wrap of {plain:?} splits a grapheme at {edge}: {ranges:?}"
            );
        }
        // Only a grapheme too wide for any row may overflow one.
        let row = &plain[start..end];
        let visible = cell_width::graphemes(row)
            .filter(|g| cell_width::text_width(g) > 0)
            .count();
        assert!(
            width == 0 || cell_width::text_width(row) <= width || visible == 1,
            "row {row:?} wider than {width}"
        );
        covered = end;
    }
    assert_eq!(
        covered,
        plain.len(),
        "wrap of {plain:?} drops its end: {ranges:?}"
    );

    let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
    render_into(&mut buf, width as u16, &Theme::default(), |out| {
        for &(start, end) in &ranges {
            emit_ansi_row(out, &spans, &boundaries, start, end);
            out.newline();
        }
    });
    for (row, &(start, end)) in ranges.iter().enumerate() {
        assert_eq!(
            buf.get_line(row),
            Some(&plain[start..end]),
            "emitted row {row} of {plain:?}"
        );
    }
}

/// `text`, whose lines hold only well-formed sequences and one-cell or
/// two-cell chars, must show in `vt100` as the parser reads it.
fn check_terminal(text: &str, rows: usize) {
    let parsed = parse_ansi_lines(text);
    assert_eq!(parsed.len(), rows, "line count of {text:?}");
    let cols = parsed
        .iter()
        .map(|spans| {
            spans
                .iter()
                .map(|s| cell_width::text_width(&s.text))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0)
        + 2;
    let size = |n: usize| std::num::NonZeroU16::new(n as u16).unwrap();
    let mut terminal = vt100::Parser::new(size(rows), size(cols), 0);
    terminal.process(text.as_bytes());
    let screen = terminal.screen();
    for (row, spans) in parsed.iter().enumerate() {
        let mut chars = spans
            .iter()
            .flat_map(|span| span.text.chars().map(move |ch| (ch, span.style)));
        for col in 0..cols as u16 {
            let cell = screen.cell(row as u16, col).unwrap();
            if cell.is_wide_continuation() {
                continue;
            }
            let Some((ch, style)) = chars.next() else {
                assert!(
                    !cell.has_contents(),
                    "vt100 shows {:?} past the end of row {row} of {text:?}",
                    cell.contents()
                );
                continue;
            };
            assert_eq!(
                cell.contents(),
                ch.to_string(),
                "row {row} col {col} of {text:?}"
            );
            crate::vt::assert_style(cell, style, &format!("row {row} col {col} of {text:?}"));
        }
    }
}
