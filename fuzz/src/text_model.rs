//! Reference models of the `smelt_text` boundary helpers. Each one walks
//! `char_indices` or the whole-text grapheme segmentation, so it is slow but
//! plainly correct; the helpers it checks snap locally with byte tricks and
//! grapheme cursors.

use smelt_style::cell_width;

fn char_starts(s: &str) -> impl Iterator<Item = usize> + '_ {
    s.char_indices().map(|(i, _)| i)
}

/// Largest char boundary at or before `pos`, clamped to the text.
pub fn snap(s: &str, pos: usize) -> usize {
    char_starts(s)
        .chain([s.len()])
        .take_while(|&i| i <= pos)
        .last()
        .unwrap_or(0)
}

/// Largest char boundary strictly before `pos` clamped to the text, or 0.
pub fn prev_char_boundary(s: &str, pos: usize) -> usize {
    let pos = pos.min(s.len());
    char_starts(s).take_while(|&i| i < pos).last().unwrap_or(0)
}

/// Smallest char boundary strictly after `pos`, or the end of the text.
pub fn next_char_boundary(s: &str, pos: usize) -> usize {
    char_starts(s)
        .chain([s.len()])
        .find(|&i| i > pos)
        .unwrap_or(s.len())
}

/// Chars that end at or before `byte`.
pub fn char_pos(s: &str, byte: usize) -> usize {
    s.char_indices()
        .filter(|(i, c)| i + c.len_utf8() <= byte)
        .count()
}

/// `s[range]` with both ends snapped; empty when inverted.
pub fn slice(s: &str, range: core::ops::Range<usize>) -> &str {
    let start = snap(s, range.start);
    &s[start..snap(s, range.end).max(start)]
}

/// Every grapheme start of the whole-text segmentation, then `s.len()`.
pub fn grapheme_boundaries(s: &str) -> Vec<usize> {
    cell_width::grapheme_indices(s)
        .map(|(i, _)| i)
        .chain([s.len()])
        .collect()
}

/// Largest grapheme boundary at or before `pos`.
pub fn floor_grapheme(s: &str, pos: usize) -> usize {
    grapheme_boundaries(s)
        .into_iter()
        .take_while(|&b| b <= pos)
        .last()
        .unwrap_or(0)
}

/// Smallest grapheme boundary at or after `pos`, clamped to the text.
pub fn ceil_grapheme(s: &str, pos: usize) -> usize {
    grapheme_boundaries(s)
        .into_iter()
        .find(|&b| b >= pos.min(s.len()))
        .unwrap_or(s.len())
}

/// The grapheme boundary before the char boundary `pos` snaps to, or 0.
pub fn prev_grapheme_boundary(s: &str, pos: usize) -> usize {
    let pos = snap(s, pos);
    grapheme_boundaries(s)
        .into_iter()
        .take_while(|&b| b < pos)
        .last()
        .unwrap_or(0)
}

/// The grapheme boundary after the char boundary `pos` snaps to, or the end.
pub fn next_grapheme_boundary(s: &str, pos: usize) -> usize {
    let pos = snap(s, pos);
    grapheme_boundaries(s)
        .into_iter()
        .find(|&b| b > pos)
        .unwrap_or(s.len())
}

/// Bytes of `next` that the grapheme straddling the seam of
/// `previous + next` takes from `next`.
pub fn joining_grapheme_prefix_len(previous: &str, next: &str) -> usize {
    let joined = format!("{previous}{next}");
    let seam = previous.len();
    cell_width::grapheme_indices(&joined)
        .find_map(|(start, grapheme)| {
            let end = start + grapheme.len();
            (start < seam && end > seam).then(|| end - seam)
        })
        .unwrap_or(0)
}

/// Longest prefix made of whole graphemes and at most `max_bytes` long.
pub fn grapheme_prefix(s: &str, max_bytes: usize) -> &str {
    &s[..floor_grapheme(s, max_bytes)]
}

/// Longest suffix made of whole graphemes and at most `max_bytes` long.
pub fn grapheme_suffix(s: &str, max_bytes: usize) -> &str {
    let start = grapheme_boundaries(s)
        .into_iter()
        .find(|&b| s.len() - b <= max_bytes)
        .unwrap_or(s.len());
    &s[start..]
}

fn is_blank(grapheme: &str) -> bool {
    grapheme.chars().all(char::is_whitespace)
}

/// `s` without its leading graphemes made only of whitespace.
pub fn trim_start_whitespace(s: &str) -> &str {
    let start = cell_width::grapheme_indices(s)
        .find(|(_, g)| !is_blank(g))
        .map_or(s.len(), |(i, _)| i);
    &s[start..]
}

/// `s` without its trailing graphemes made only of whitespace.
pub fn trim_end_whitespace(s: &str) -> &str {
    let end = cell_width::grapheme_indices(s)
        .rev()
        .find(|(_, g)| !is_blank(g))
        .map_or(0, |(i, g)| i + g.len());
    &s[..end]
}

/// Each grapheme boundary with the cells of the text before it.
fn cell_boundaries(s: &str) -> Vec<(usize, usize)> {
    let mut cells = 0;
    let mut out = vec![(0, 0)];
    for (start, grapheme) in cell_width::grapheme_indices(s) {
        cells += cell_width::text_width(grapheme);
        out.push((start + grapheme.len(), cells));
    }
    out
}

/// Cells before the grapheme that holds `byte`.
pub fn byte_to_cell(s: &str, byte: usize) -> usize {
    let byte = snap(s, byte);
    cell_boundaries(s)
        .into_iter()
        .take_while(|&(b, _)| b <= byte)
        .last()
        .map_or(0, |(_, cells)| cells)
}

/// Last grapheme boundary whose preceding text fits in `cell` columns. Column
/// 0 is the start of the text, before any zero-width graphemes.
pub fn cell_to_byte(s: &str, cell: usize) -> usize {
    if cell == 0 {
        return 0;
    }
    cell_boundaries(s)
        .into_iter()
        .take_while(|&(_, cells)| cells <= cell)
        .last()
        .map_or(0, |(b, _)| b)
}
