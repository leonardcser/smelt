//! Width-independent positions of rows inside a rendered block.
//!
//! A row is placed by the text it starts at, so the same text keeps the
//! viewport top across a reflow. Text is counted in visible characters, which
//! wrapping never adds or removes. Three things otherwise move text between
//! widths, and each has its own rule:
//!
//! - Elision markers. A cap keeps rows at its edges and leaves the middle out,
//!   so a row after a marker is counted from the end of the block and a row
//!   before one from the start.
//! - Rows without text, such as the blank rows between paragraphs. A row keeps
//!   its index within the run of rows that start at the same text.
//! - Atomic groups, such as images and diagrams, whose height follows the
//!   width. A row inside one keeps its fraction of the group's height.

use smelt_buffer::buffer::Buffer;
use smelt_edit::RowIndex;

use super::selectable_byte_ranges;

/// Which edge of a block a [`BlockRowPosition`] counts text from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEdge {
    Start,
    End,
}

/// A row of a block, by the text it starts at. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRowPosition {
    edge: TextEdge,
    /// Visible characters between `edge` and the start of the row.
    chars: usize,
    /// Rows above the row, or above its atomic group, that start at the same
    /// text.
    run_row: usize,
    /// The row's index in its atomic group, and the group's height.
    atomic_row: Option<(usize, usize)>,
}

#[derive(Clone, Copy)]
enum RowKind {
    Text {
        chars: usize,
    },
    Elision,
    /// Row `row` of an atomic group `rows` tall.
    Atomic {
        row: usize,
        rows: usize,
    },
}

impl RowKind {
    /// Visible characters this row adds. An atomic group adds one on its last
    /// row, so the rows after it start a new run.
    fn chars(self) -> usize {
        match self {
            Self::Text { chars } => chars,
            Self::Elision => 0,
            Self::Atomic { row, rows } => usize::from(row + 1 == rows),
        }
    }
}

struct BlockRows {
    kinds: Vec<RowKind>,
    /// Visible characters before each row, and the total at the end.
    starts: Vec<usize>,
}

impl BlockRows {
    fn new(buf: &Buffer, rows: usize) -> Self {
        let mut kinds: Vec<RowKind> = (0..rows).map(|row| row_kind(buf, row)).collect();
        let mut row = 0;
        while row < kinds.len() {
            if !matches!(kinds[row], RowKind::Atomic { .. }) {
                row += 1;
                continue;
            }
            let end = (row + 1..kinds.len())
                .find(|&next| {
                    !matches!(kinds[next], RowKind::Atomic { .. })
                        || !buf.decoration_at(next).copy_continuation
                })
                .unwrap_or(kinds.len());
            for (index, kind) in kinds[row..end].iter_mut().enumerate() {
                *kind = RowKind::Atomic {
                    row: index,
                    rows: end - row,
                };
            }
            row = end;
        }
        let starts = std::iter::once(0)
            .chain(kinds.iter().scan(0usize, |total, kind| {
                *total = total.saturating_add(kind.chars());
                Some(*total)
            }))
            .collect();
        Self { kinds, starts }
    }

    fn len(&self) -> usize {
        self.kinds.len()
    }

    fn total(&self) -> usize {
        self.starts[self.len()]
    }

    fn first_elision(&self) -> Option<usize> {
        self.kinds
            .iter()
            .position(|kind| matches!(kind, RowKind::Elision))
    }

    fn last_elision(&self) -> Option<usize> {
        self.kinds
            .iter()
            .rposition(|kind| matches!(kind, RowKind::Elision))
    }

    /// The first row of the run in `range` that holds `row`: the rows that
    /// start at the same text.
    fn run_start(&self, range_start: usize, row: usize) -> usize {
        let chars = self.starts[row];
        (range_start..row)
            .rev()
            .take_while(|&above| self.starts[above] == chars)
            .last()
            .unwrap_or(row)
    }

    fn position(&self, row: usize) -> BlockRowPosition {
        let (edge, range_start) = match (self.first_elision(), self.last_elision()) {
            (Some(first), Some(last)) if row >= first => (TextEdge::End, last.min(row)),
            _ => (TextEdge::Start, 0),
        };
        let (unit_row, atomic_row) = match self.kinds[row] {
            RowKind::Atomic { row: index, rows } => (row - index, Some((index, rows))),
            _ => (row, None),
        };
        let chars = match edge {
            TextEdge::Start => self.starts[row],
            TextEdge::End => self.total() - self.starts[row],
        };
        BlockRowPosition {
            edge,
            chars,
            run_row: unit_row - self.run_start(range_start, unit_row),
            atomic_row,
        }
    }

    fn row(&self, position: BlockRowPosition) -> usize {
        let last_row = self.len().saturating_sub(1);
        let (range, target) = match position.edge {
            TextEdge::Start => {
                let end = self.first_elision().unwrap_or(self.len());
                if position.chars > self.starts[end] {
                    return end.min(last_row);
                }
                (0..end, position.chars)
            }
            TextEdge::End => {
                let start = self.last_elision().unwrap_or(0);
                let after = self.total() - self.starts[start];
                let Some(before) = after.checked_sub(position.chars) else {
                    return start;
                };
                (start..self.len(), self.starts[start] + before)
            }
        };
        let in_range = &self.starts[range.clone()];
        let run_start = range.start + in_range.partition_point(|&chars| chars < target);
        if run_start == range.end && target >= self.starts[range.end] {
            // The text starts where the range ends: on the elision after it.
            return range.end.min(last_row);
        }
        if run_start == range.end || self.starts[run_start] != target {
            // The text starts inside the row above.
            return run_start.saturating_sub(1).max(range.start);
        }
        let run_end = range.start + in_range.partition_point(|&chars| chars <= target);
        let row = (run_start + position.run_row).min(run_end.saturating_sub(1));
        match (self.kinds[row], position.atomic_row) {
            (RowKind::Atomic { row: 0, rows }, Some((index, old_rows))) => {
                row + (index * rows + old_rows / 2) / old_rows.max(1)
            }
            _ => row,
        }
        .min(last_row)
    }
}

fn row_kind(buf: &Buffer, row: usize) -> RowKind {
    let decoration = buf.decoration_at(row);
    if decoration.elision {
        return RowKind::Elision;
    }
    if decoration.atomic_source_text.is_some() {
        return RowKind::Atomic { row: 0, rows: 1 };
    }
    let (line, ranges) = selectable_byte_ranges(buf, row);
    let chars = ranges
        .into_iter()
        .map(|range| {
            smelt_buffer::text::slice(line, range)
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .count()
        })
        .sum();
    RowKind::Text { chars }
}

/// The position of `row` among the first `rows` rows of `buf`.
pub(super) fn row_position(buf: &Buffer, rows: usize, row: RowIndex) -> BlockRowPosition {
    let block = BlockRows::new(buf, rows);
    if block.len() == 0 {
        return BlockRowPosition {
            edge: TextEdge::Start,
            chars: 0,
            run_row: 0,
            atomic_row: None,
        };
    }
    block.position((row as usize).min(block.len() - 1))
}

/// The row among the first `rows` rows of `buf` that holds `position`.
pub(super) fn position_row(buf: &Buffer, rows: usize, position: BlockRowPosition) -> RowIndex {
    let block = BlockRows::new(buf, rows);
    if block.len() == 0 {
        return 0;
    }
    block.row(position) as RowIndex
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_buffer::buffer::{BufCreateOpts, BufId, LineDecoration};
    use std::sync::Arc;

    enum Row<'a> {
        Text(&'a str),
        Elision,
        Image,
    }

    fn buffer(rows: &[Row]) -> Buffer {
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(
            rows.iter()
                .map(|row| match row {
                    Row::Text(text) => text.to_string(),
                    Row::Elision => "… 3 lines omitted …".into(),
                    Row::Image => "▀▀▀▀".into(),
                })
                .collect(),
        );
        let mut previous_image = false;
        for (index, row) in rows.iter().enumerate() {
            let decoration = match row {
                Row::Text(_) => LineDecoration::default(),
                Row::Elision => LineDecoration {
                    elision: true,
                    ..LineDecoration::default()
                },
                Row::Image => LineDecoration {
                    atomic_source_text: Some(Arc::from("image")),
                    copy_continuation: previous_image,
                    ..LineDecoration::default()
                },
            };
            previous_image = matches!(row, Row::Image);
            buf.set_decoration(index, decoration);
        }
        buf
    }

    /// The row of `to` that holds the text `row` of `from` starts at.
    fn reflow(from: &[Row], row: RowIndex, to: &[Row]) -> RowIndex {
        let position = row_position(&buffer(from), from.len(), row);
        position_row(&buffer(to), to.len(), position)
    }

    #[test]
    fn wrapped_text_keeps_the_row_that_holds_its_first_character() {
        use Row::Text;
        let wide = [Text("alpha beta gamma"), Text("delta epsilon")];
        let narrow = [Text("alpha beta"), Text("gamma delta"), Text("epsilon")];
        assert_eq!(reflow(&wide, 1, &narrow), 1);
        assert_eq!(reflow(&narrow, 2, &wide), 1);
    }

    #[test]
    fn rows_without_text_keep_their_place_in_the_run() {
        use Row::Text;
        let wide = [Text("one two"), Text(""), Text(""), Text("three")];
        let narrow = [Text("one"), Text("two"), Text(""), Text(""), Text("three")];
        assert_eq!(reflow(&wide, 2, &narrow), 3);
        assert_eq!(reflow(&wide, 3, &narrow), 4);
    }

    #[test]
    fn rows_after_an_elision_count_from_the_end() {
        use Row::{Elision, Text};
        let wide = [Text("a b"), Elision, Text("x y"), Text("z")];
        let narrow = [Text("a"), Elision, Text("y"), Text("z")];
        assert_eq!(reflow(&wide, 3, &narrow), 3);
        assert_eq!(reflow(&narrow, 2, &wide), 2);
    }

    #[test]
    fn text_a_cap_left_out_lands_on_its_elision() {
        use Row::{Elision, Text};
        let wide = [Text("a b"), Elision, Text("x y"), Text("z")];
        let narrow = [Text("a"), Elision, Text("z")];
        assert_eq!(reflow(&wide, 2, &narrow), 1);
        let head_only = [Text("a"), Elision, Text("b x y z")];
        assert_eq!(reflow(&[Text("a"), Text("b c")], 1, &head_only[..2]), 1);
    }

    #[test]
    fn rows_inside_an_image_keep_their_fraction_of_its_height() {
        use Row::{Image, Text};
        let tall = [Text("caption"), Image, Image, Image, Image, Text("after")];
        let short = [Text("caption"), Image, Image, Text("after")];
        assert_eq!(reflow(&tall, 3, &short), 2);
        assert_eq!(reflow(&tall, 5, &short), 3);
        assert_eq!(reflow(&short, 2, &tall), 3);
    }
}
