//! Differential fuzzing of `smelt_text`, the one home of UTF-8 boundary and
//! grapheme handling. Stale byte offsets reach these helpers from kill-ring
//! ranges, vim anchors and completer state, so every query and edit runs at
//! arbitrary offsets, including mid-char and past the end.
//!
//! Every result is compared with [`crate::text_model`], which walks chars and
//! the whole-text grapheme segmentation instead of snapping locally. Text
//! comes from [`arb::text`], so offsets land inside combining sequences, ZWJ
//! emoji, flags and wide characters.

use crate::arb;
use crate::text_model as model;
use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Serialize};
use smelt_text::{
    byte_of_char, byte_to_cell, ceil_grapheme, cell_to_byte, char_pos, contained_grapheme_range,
    covering_grapheme_range, display_text, grapheme_prefix, grapheme_suffix, insert, insert_str,
    joining_grapheme_prefix_len, line_start_offsets, next_char_boundary, next_grapheme_boundary,
    prev_char_boundary, prev_grapheme_boundary, replace_range, slice, slice_cells,
    slice_snapped_graphemes, snap, snap_grapheme, snap_grapheme_in_line, snapped_grapheme_range,
    trim_end_whitespace, trim_start_whitespace, trim_whitespace, CellCursor, DisplayOffsets,
};

/// A query at a byte offset, as `smelt_text` answers it or the model does.
type Query = fn(&str, usize) -> usize;

fn text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    arb::text(u, 24)
}

/// Offsets index the current text modulo its length plus a few bytes past
/// the end; `u32::MAX` stands for `usize::MAX`, the stalest offset.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum TextOp {
    Replace {
        start: u32,
        end: u32,
        #[arbitrary(with = text)]
        with: String,
    },
    InsertChar {
        pos: u32,
        #[arbitrary(with = arb::char)]
        ch: char,
    },
    InsertStr {
        pos: u32,
        #[arbitrary(with = text)]
        s: String,
    },
    /// Char snapping and stepping, and char-index round trips.
    Chars {
        pos: u32,
        index: u32,
    },
    /// Grapheme snapping and stepping.
    Graphemes {
        pos: u32,
    },
    /// Byte ranges and their grapheme-aligned forms.
    Range {
        start: u32,
        end: u32,
    },
    /// Whole-grapheme prefixes and suffixes within a byte budget.
    Budget {
        max_bytes: u32,
    },
    /// Byte and cell coordinates, and cell slices.
    Cells {
        byte: u32,
        start: u32,
        end: u32,
    },
    /// One `CellCursor` asked for these offsets in order.
    CellCursor {
        bytes: Vec<u32>,
    },
    /// One `DisplayOffsets` asked for these offsets in order.
    DisplayOffsets {
        bytes: Vec<u32>,
    },
    /// Graphemes joining across a split of the text, and across the text and
    /// `next`.
    Join {
        split: u32,
        #[arbitrary(with = text)]
        next: String,
    },
    Trim,
    /// Snapping over the text split into lines.
    SnapInLine {
        pos: u32,
    },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    #[arbitrary(with = text)]
    initial: String,
    ops: Vec<TextOp>,
}

const MAX_OPS: usize = 64;
const MAX_TEXT_BYTES: usize = 4096;

fn at(s: &str, pos: u32) -> usize {
    if pos == u32::MAX {
        usize::MAX
    } else {
        pos as usize % (s.len() + 3)
    }
}

fn cells(s: &str, cell: u32) -> usize {
    cell as usize % (model::byte_to_cell(s, s.len()) + 3)
}

pub fn run(input: Input) {
    let mut s = input.initial;
    for op in input.ops.into_iter().take(MAX_OPS) {
        if s.len() > MAX_TEXT_BYTES {
            break;
        }
        apply(&mut s, op);
    }
    let lines: Vec<String> = s.split('\n').map(str::to_owned).collect();
    let starts: Vec<usize> = std::iter::once(0)
        .chain(s.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    assert_eq!(line_start_offsets(&lines), starts, "line_start_offsets");
}

fn apply(s: &mut String, op: TextOp) {
    match op {
        TextOp::Replace { start, end, with } => {
            let (start, end) = (at(s, start), at(s, end));
            let a = model::snap(s, start);
            let b = model::snap(s, end).max(a);
            let expected = format!("{}{with}{}", &s[..a], &s[b..]);
            replace_range(s, start..end, &with);
            assert_eq!(*s, expected, "replace_range({start}..{end}, {with:?})");
        }
        TextOp::InsertChar { pos, ch } => {
            let pos = at(s, pos);
            let p = model::snap(s, pos);
            let expected = format!("{}{ch}{}", &s[..p], &s[p..]);
            assert_eq!(insert(s, pos, ch), p, "insert({pos}) offset");
            assert_eq!(*s, expected, "insert({pos}, {ch:?})");
        }
        TextOp::InsertStr { pos, s: ins } => {
            let pos = at(s, pos);
            let p = model::snap(s, pos);
            let expected = format!("{}{ins}{}", &s[..p], &s[p..]);
            assert_eq!(insert_str(s, pos, &ins), p, "insert_str({pos}) offset");
            assert_eq!(*s, expected, "insert_str({pos}, {ins:?})");
        }
        TextOp::Chars { pos, index } => check_chars(s, at(s, pos), index),
        TextOp::Graphemes { pos } => {
            let pos = at(s, pos);
            let checks: [(&str, Query, Query); 4] = [
                ("snap_grapheme", snap_grapheme, model::floor_grapheme),
                ("ceil_grapheme", ceil_grapheme, model::ceil_grapheme),
                (
                    "prev_grapheme_boundary",
                    prev_grapheme_boundary,
                    model::prev_grapheme_boundary,
                ),
                (
                    "next_grapheme_boundary",
                    next_grapheme_boundary,
                    model::next_grapheme_boundary,
                ),
            ];
            for (name, actual, expected) in checks {
                assert_eq!(actual(s, pos), expected(s, pos), "{name}({pos}) in {s:?}");
            }
        }
        TextOp::Range { start, end } => check_range(s, at(s, start)..at(s, end)),
        TextOp::Budget { max_bytes } => {
            let max = at(s, max_bytes);
            assert_eq!(
                grapheme_prefix(s, max),
                model::grapheme_prefix(s, max),
                "grapheme_prefix({max}) of {s:?}"
            );
            assert_eq!(
                grapheme_suffix(s, max),
                model::grapheme_suffix(s, max),
                "grapheme_suffix({max}) of {s:?}"
            );
        }
        TextOp::Cells { byte, start, end } => {
            let byte = at(s, byte);
            let cell = byte_to_cell(s, byte);
            assert_eq!(cell, model::byte_to_cell(s, byte), "byte_to_cell({byte})");
            assert_eq!(
                byte_to_cell(s, cell_to_byte(s, cell)),
                cell,
                "byte {byte} at cell {cell} does not round-trip in {s:?}"
            );
            let (start, end) = (cells(s, start), cells(s, end));
            for c in [start, end] {
                let b = cell_to_byte(s, c);
                assert_eq!(b, model::cell_to_byte(s, c), "cell_to_byte({c}) in {s:?}");
                assert!(byte_to_cell(s, b) <= c, "cell_to_byte({c}) overshoots");
            }
            let expected = model::slice(
                s,
                model::cell_to_byte(s, start)..model::cell_to_byte(s, end),
            );
            assert_eq!(
                slice_cells(s, start, end),
                expected,
                "slice_cells({start}, {end})"
            );
        }
        TextOp::CellCursor { bytes } => {
            let mut cursor = CellCursor::new(s);
            for byte in bytes {
                let byte = at(s, byte);
                assert_eq!(
                    cursor.cell(byte),
                    model::byte_to_cell(s, byte),
                    "CellCursor::cell({byte}) in {s:?}"
                );
            }
        }
        TextOp::DisplayOffsets { bytes } => {
            let display = display_text(s);
            assert!(!display.chars().any(char::is_control), "{display:?}");
            assert_eq!(
                matches!(display, std::borrow::Cow::Borrowed(_)),
                !s.chars().any(char::is_control),
                "display_text borrows exactly the text without controls"
            );
            let mut offsets = DisplayOffsets::default();
            for byte in bytes {
                let byte = at(s, byte);
                let expected = display_text(&s[..model::snap(s, byte)]).len();
                assert_eq!(
                    offsets.display(s, byte),
                    expected,
                    "DisplayOffsets::display({byte}) in {s:?}"
                );
            }
        }
        TextOp::Join { split, next } => {
            let split = model::snap(s, at(s, split));
            let (previous, rest) = s.split_at(split);
            assert_eq!(
                joining_grapheme_prefix_len(previous, rest),
                model::joining_grapheme_prefix_len(previous, rest),
                "joining_grapheme_prefix_len({previous:?}, {rest:?})"
            );
            assert_eq!(
                joining_grapheme_prefix_len(s, &next),
                model::joining_grapheme_prefix_len(s, &next),
                "joining_grapheme_prefix_len({s:?}, {next:?})"
            );
        }
        TextOp::Trim => {
            let start = model::trim_start_whitespace(s);
            let end = model::trim_end_whitespace(s);
            assert_eq!(trim_start_whitespace(s), start, "trim_start_whitespace");
            assert_eq!(trim_end_whitespace(s), end, "trim_end_whitespace");
            assert_eq!(
                trim_whitespace(s),
                model::trim_end_whitespace(start),
                "trim_whitespace"
            );
        }
        TextOp::SnapInLine { pos } => {
            let pos = at(s, pos).min(s.len());
            let (before, after) = s.as_bytes().split_at(pos);
            let start = before
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            let end = after.iter().position(|&b| b == b'\n').map(|i| pos + i);
            let line = &s[start..end.unwrap_or(s.len())];
            assert_eq!(
                start + snap_grapheme_in_line(line, pos - start, end.is_some()),
                model::floor_grapheme(s, pos),
                "snap_grapheme_in_line({pos}) of {s:?}"
            );
        }
    }
}

fn check_chars(s: &str, pos: usize, index: u32) {
    let checks: [(&str, Query, Query); 4] = [
        ("snap", snap, model::snap),
        (
            "prev_char_boundary",
            prev_char_boundary,
            model::prev_char_boundary,
        ),
        (
            "next_char_boundary",
            next_char_boundary,
            model::next_char_boundary,
        ),
        ("char_pos", char_pos, model::char_pos),
    ];
    for (name, actual, expected) in checks {
        assert_eq!(actual(s, pos), expected(s, pos), "{name}({pos}) in {s:?}");
    }
    assert_eq!(
        byte_of_char(s, char_pos(s, pos)),
        model::snap(s, pos),
        "byte_of_char(char_pos({pos}))"
    );
    let count = s.chars().count();
    let index = index as usize % (count + 2);
    assert_eq!(
        char_pos(s, byte_of_char(s, index)),
        index.min(count),
        "char_pos(byte_of_char({index}))"
    );
}

fn check_range(s: &str, range: core::ops::Range<usize>) {
    let (start, end) = (range.start, range.end);
    assert_eq!(
        slice(s, range.clone()),
        model::slice(s, range.clone()),
        "slice({start}..{end})"
    );
    let floor = |pos| model::floor_grapheme(s, pos);
    let ceil = |pos| model::ceil_grapheme(s, pos);
    let snapped = floor(start)..floor(end).max(floor(start));
    assert_eq!(
        snapped_grapheme_range(s, range.clone()),
        snapped,
        "snapped_grapheme_range({start}..{end}) in {s:?}"
    );
    assert_eq!(
        slice_snapped_graphemes(s, range.clone()),
        &s[snapped],
        "slice_snapped_graphemes({start}..{end})"
    );
    assert_eq!(
        covering_grapheme_range(s, range.clone()),
        floor(start)..ceil(end).max(floor(start)),
        "covering_grapheme_range({start}..{end}) in {s:?}"
    );
    assert_eq!(
        contained_grapheme_range(s, range),
        ceil(start)..floor(end).max(ceil(start)),
        "contained_grapheme_range({start}..{end}) in {s:?}"
    );
}
