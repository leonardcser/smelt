//! Pure text-motion helpers over `&str` buffers and byte positions.

pub use smelt_buffer::text::{
    byte_of_char, byte_to_cell, ceil_grapheme, cell_to_byte, char_pos, contained_grapheme_range,
    covering_grapheme_range, next_char_boundary, next_grapheme_boundary, prev_char_boundary,
    prev_grapheme_boundary, slice, slice_snapped_graphemes, snap, snap_grapheme,
    snap_grapheme_in_lines, snapped_grapheme_range,
};
pub use smelt_buffer::wrap::wrap_line;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharClass {
    /// vim "word" boundaries: alphanumeric+underscore vs punctuation vs whitespace.
    Word,
    /// vim "WORD" boundaries: non-whitespace vs whitespace.
    #[allow(clippy::upper_case_acronyms)]
    WORD,
}

/// Move `cpos` by `delta_lines` in `buf`, preserving the preferred display column (`curswant`).
/// Returns `(new_cpos, new_curswant)`. Columns are in terminal display cells (wide-char safe).
pub fn vertical_move(
    buf: &str,
    cpos: usize,
    delta_lines: isize,
    curswant: Option<usize>,
) -> (usize, usize) {
    let cpos = snap(buf, cpos);
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (i, &b) in buf.as_bytes().iter().enumerate() {
        if b == b'\n' {
            lines.push((start, i));
            start = i + 1;
        }
    }
    lines.push((start, buf.len()));
    let cur_line = lines
        .iter()
        .position(|&(s, e)| cpos >= s && cpos <= e)
        .unwrap_or(lines.len() - 1);
    let (cur_sol, _) = lines[cur_line];
    let cur_col = byte_to_cell(&buf[cur_sol..], cpos - cur_sol);
    let want = curswant.unwrap_or(cur_col);
    if delta_lines == 0 {
        return (cpos, want);
    }
    let target_line = if delta_lines > 0 {
        (cur_line + delta_lines as usize).min(lines.len() - 1)
    } else {
        cur_line.saturating_sub((-delta_lines) as usize)
    };
    let (sol, eol) = lines[target_line];
    let byte_in_line = cell_to_byte(&buf[sol..eol], want);
    (sol + byte_in_line, want)
}

pub fn char_class(c: char, mode: CharClass) -> u8 {
    match mode {
        CharClass::Word => {
            if c.is_alphanumeric() || c == '_' {
                1
            } else if c.is_whitespace() {
                0
            } else {
                2
            }
        }
        CharClass::WORD => {
            if c.is_whitespace() {
                0
            } else {
                1
            }
        }
    }
}

fn grapheme_class(grapheme: &str, mode: CharClass) -> u8 {
    grapheme
        .chars()
        .next()
        .map(|ch| char_class(ch, mode))
        .unwrap_or(0)
}

pub fn word_forward_pos(buf: &str, cpos: usize, mode: CharClass) -> usize {
    let cpos = snap_grapheme(buf, cpos);
    let graphemes: Vec<(usize, &str)> =
        smelt_buffer::cell_width::grapheme_indices(&buf[cpos..]).collect();
    if graphemes.is_empty() {
        return cpos;
    }
    let mut i = 0;
    let start_class = grapheme_class(graphemes[0].1, mode);
    while i < graphemes.len() && grapheme_class(graphemes[i].1, mode) == start_class {
        i += 1;
    }
    while i < graphemes.len() && grapheme_class(graphemes[i].1, mode) == 0 {
        i += 1;
    }
    if i < graphemes.len() {
        cpos + graphemes[i].0
    } else {
        buf.len()
    }
}

pub fn word_backward_pos(buf: &str, cpos: usize, mode: CharClass) -> usize {
    let cpos = snap_grapheme(buf, cpos);
    if cpos == 0 {
        return 0;
    }
    let graphemes: Vec<(usize, &str)> =
        smelt_buffer::cell_width::grapheme_indices(&buf[..cpos]).collect();
    if graphemes.is_empty() {
        return 0;
    }
    let mut i = graphemes.len() - 1;
    while i > 0 && grapheme_class(graphemes[i].1, mode) == 0 {
        i -= 1;
    }
    let target_class = grapheme_class(graphemes[i].1, mode);
    while i > 0 && grapheme_class(graphemes[i - 1].1, mode) == target_class {
        i -= 1;
    }
    graphemes[i].0
}

pub fn word_end_pos(buf: &str, cpos: usize, mode: CharClass) -> usize {
    let cpos = snap_grapheme(buf, cpos);
    let next = next_grapheme_boundary(buf, cpos);
    if next >= buf.len() {
        return cpos;
    }
    let graphemes: Vec<(usize, &str)> =
        smelt_buffer::cell_width::grapheme_indices(&buf[next..]).collect();
    if graphemes.is_empty() {
        return cpos;
    }
    let mut i = 0;
    while i < graphemes.len() && grapheme_class(graphemes[i].1, mode) == 0 {
        i += 1;
    }
    if i >= graphemes.len() {
        return prev_grapheme_boundary(buf, buf.len());
    }
    let target_class = grapheme_class(graphemes[i].1, mode);
    while i + 1 < graphemes.len() && grapheme_class(graphemes[i + 1].1, mode) == target_class {
        i += 1;
    }
    next + graphemes[i].0
}

/// End of the previous word (vim `ge`): the last character of the closest word
/// that ends before `cpos`.
pub fn word_end_backward_pos(buf: &str, cpos: usize, mode: CharClass) -> usize {
    let cpos = snap_grapheme(buf, cpos);
    let graphemes: Vec<(usize, &str)> =
        smelt_buffer::cell_width::grapheme_indices(&buf[..cpos]).collect();
    let mut i = graphemes.len();
    let under = buf[cpos..]
        .chars()
        .next()
        .map_or(0, |ch| char_class(ch, mode));
    while i > 0 && under != 0 && grapheme_class(graphemes[i - 1].1, mode) == under {
        i -= 1;
    }
    while i > 0 && grapheme_class(graphemes[i - 1].1, mode) == 0 {
        i -= 1;
    }
    if i == 0 {
        0
    } else {
        graphemes[i - 1].0
    }
}

pub fn line_start(buf: &str, cpos: usize) -> usize {
    let cpos = snap(buf, cpos);
    buf[..cpos].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

pub fn line_end(buf: &str, cpos: usize) -> usize {
    let cpos = snap(buf, cpos);
    cpos + buf[cpos..].find('\n').unwrap_or(buf.len() - cpos)
}

/// Word boundaries around `pos` (`[a-zA-Z0-9_]` runs).
/// `transparent` byte positions (sorted) are crossed as if they were word chars
/// (for soft-wrap `\n` so a wrapped word selects as one unit). Leading/trailing
/// transparent bytes are trimmed. Returns `None` on whitespace or out of bounds.
pub fn word_range_at_transparent(
    buf: &str,
    pos: usize,
    transparent: &[usize],
) -> Option<(usize, usize)> {
    token_range_at_transparent(buf, pos, transparent, |c| c.is_alphanumeric() || c == '_')
}

/// Vim WORD boundaries: any contiguous run of non-whitespace.
pub fn big_word_range_at_transparent(
    buf: &str,
    pos: usize,
    transparent: &[usize],
) -> Option<(usize, usize)> {
    token_range_at_transparent(buf, pos, transparent, |c| !c.is_whitespace())
}

/// The word a pointer double-click selects at `pos`: the WORD there,
/// without the quotes, brackets and sentence punctuation that enclose or end
/// it in prose, so `"/tmp/a.rs";` selects `/tmp/a.rs` and `end.` selects
/// `end`. A pointer on that punctuation itself gets the whole WORD.
pub fn pointer_word_range_at(
    buf: &str,
    pos: usize,
    transparent: &[usize],
) -> Option<(usize, usize)> {
    let (start, end) = big_word_range_at_transparent(buf, pos, transparent)?;
    let (from, to) = trim_word_punctuation(slice(buf, start..end));
    let trimmed = (start + from, start + to);
    let pos = snap_grapheme(buf, pos);
    Some(if trimmed.0 <= pos && pos < trimmed.1 {
        trimmed
    } else {
        (start, end)
    })
}

/// The part of `word` left after taking off, one at a time, trailing
/// sentence punctuation, an unpaired leading opener or trailing closer, and
/// a pair enclosing all of it. Never empty for a non-empty word.
fn trim_word_punctuation(word: &str) -> (usize, usize) {
    const PAIRS: [(char, char); 7] = [
        ('(', ')'),
        ('[', ']'),
        ('{', '}'),
        ('<', '>'),
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
    ];
    let unpaired = |text: &str, open: char, close: char| {
        if open == close {
            text.matches(open).count() % 2 == 1
        } else {
            text.matches(open).count() != text.matches(close).count()
        }
    };
    let (mut from, mut to) = (0, word.len());
    loop {
        let text = slice(word, from..to);
        let (Some(first), Some(last)) = (text.chars().next(), text.chars().next_back()) else {
            break;
        };
        let (next_from, next_to) = if ".,;:!?".contains(last)
            || PAIRS
                .iter()
                .any(|&(open, close)| last == close && unpaired(text, open, close))
        {
            (from, to - last.len_utf8())
        } else if PAIRS
            .iter()
            .any(|&(open, close)| first == open && unpaired(text, open, close))
        {
            (from + first.len_utf8(), to)
        } else if text.len() > first.len_utf8()
            && PAIRS.contains(&(first, last))
            && !unpaired(
                slice(text, first.len_utf8()..text.len() - last.len_utf8()),
                first,
                last,
            )
        {
            (from + first.len_utf8(), to - last.len_utf8())
        } else {
            break;
        };
        if next_from >= next_to {
            break;
        }
        (from, to) = (next_from, next_to);
    }
    (from, to)
}

fn token_range_at_transparent<F>(
    buf: &str,
    pos: usize,
    transparent: &[usize],
    is_word: F,
) -> Option<(usize, usize)>
where
    F: Fn(char) -> bool,
{
    let pos = snap_grapheme(buf, pos);
    let is_trans = |p: usize| transparent.binary_search(&p).is_ok();
    if pos >= buf.len() {
        return None;
    }
    let first = buf[pos..].chars().next()?;
    if !is_word(first) && !is_trans(pos) {
        return None;
    }
    let mut start = pos;
    while start > 0 {
        let prev = prev_grapheme_boundary(buf, start);
        let c = buf[prev..].chars().next()?;
        if !is_word(c) && !is_trans(prev) {
            break;
        }
        start = prev;
    }
    let mut end = pos;
    while end < buf.len() {
        let c = buf[end..].chars().next()?;
        if !is_word(c) && !is_trans(end) {
            break;
        }
        end = next_grapheme_boundary(buf, end);
    }
    while start < end {
        let c = buf[start..].chars().next()?;
        if is_trans(start) && !is_word(c) {
            start = next_grapheme_boundary(buf, start);
        } else {
            break;
        }
    }
    while end > start {
        let prev = prev_grapheme_boundary(buf, end);
        let c = buf[prev..].chars().next()?;
        if is_trans(prev) && !is_word(c) {
            end = prev;
        } else {
            break;
        }
    }
    if start == end {
        return None;
    }
    if !buf[start..end].chars().any(is_word) {
        return None;
    }
    Some((start, end))
}

/// Source-line span at `pos`, bounded by surrounding hard breaks (excluded).
/// `hard_breaks` lists `\n` byte positions that are real line breaks, sorted ascending.
/// Returns `None` on an empty buffer. The returned range excludes the trailing `\n`.
pub(crate) fn line_range_at(
    buf: &str,
    pos: usize,
    hard_breaks: &[usize],
) -> Option<(usize, usize)> {
    if buf.is_empty() {
        return None;
    }
    let pos = pos.min(buf.len());
    let start = match hard_breaks.binary_search(&pos) {
        Ok(_) => pos + 1,
        Err(idx) => {
            if idx == 0 {
                0
            } else {
                hard_breaks[idx - 1] + 1
            }
        }
    };
    let end = match hard_breaks.binary_search(&pos) {
        Ok(_) => pos,
        Err(idx) => {
            if idx < hard_breaks.len() {
                hard_breaks[idx]
            } else {
                buf.len()
            }
        }
    };
    if end <= start {
        return None;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_range_at_plain() {
        let s = "hello world";
        assert_eq!(word_range_at_transparent(s, 0, &[]), Some((0, 5)));
        assert_eq!(word_range_at_transparent(s, 4, &[]), Some((0, 5)));
        assert_eq!(word_range_at_transparent(s, 6, &[]), Some((6, 11)));
        assert_eq!(word_range_at_transparent(s, 5, &[]), None); // on the space
    }

    #[test]
    fn word_motions_and_ranges_do_not_split_graphemes() {
        let text = "confirme\u{301}e next";
        let next = text.find("next").unwrap();
        let accent = text.find('\u{301}').unwrap();

        assert_eq!(word_forward_pos(text, 0, CharClass::Word), next);
        assert_eq!(word_backward_pos(text, next, CharClass::Word), 0);
        assert_eq!(
            word_range_at_transparent(text, accent, &[]),
            Some((0, next - 1))
        );
    }

    #[test]
    fn word_range_at_treats_newline_as_non_word() {
        assert_eq!(
            word_range_at_transparent("hello\nworld", 6, &[]),
            Some((6, 11))
        );
    }

    #[test]
    fn word_range_at_transparent_crosses_soft_wrap() {
        let s = "very\nlong";
        let transparent = [4usize];
        assert_eq!(word_range_at_transparent(s, 0, &transparent), Some((0, 9)));
        assert_eq!(word_range_at_transparent(s, 5, &transparent), Some((0, 9)));
        assert_eq!(word_range_at_transparent(s, 4, &transparent), Some((0, 9)));
    }

    #[test]
    fn word_range_at_transparent_trims_trailing_wrap() {
        let s = "end\n\nrest";
        let transparent = [3usize]; // first \n is soft
        assert_eq!(word_range_at_transparent(s, 0, &transparent), Some((0, 3)));
    }

    #[test]
    fn word_range_at_transparent_returns_none_on_punctuation() {
        assert_eq!(word_range_at_transparent("a, b", 1, &[]), None);
    }

    #[test]
    fn word_range_at_transparent_snaps_mid_char_position() {
        let s = "abc日def";
        assert_eq!(word_range_at_transparent(s, 4, &[]), Some((0, s.len())));
        assert_eq!(big_word_range_at_transparent(s, 5, &[]), Some((0, s.len())));
    }

    #[test]
    fn line_range_at_single_line() {
        let b = "just one line";
        assert_eq!(line_range_at(b, 0, &[]), Some((0, 13)));
        assert_eq!(line_range_at(b, 6, &[]), Some((0, 13)));
    }

    #[test]
    fn line_range_at_multiple_lines() {
        let b = "first\nsecond\nthird";
        let hard = [5usize, 12];
        assert_eq!(line_range_at(b, 2, &hard), Some((0, 5)));
        assert_eq!(line_range_at(b, 6, &hard), Some((6, 12)));
        assert_eq!(line_range_at(b, 13, &hard), Some((13, 18)));
    }

    #[test]
    fn line_range_at_joins_soft_wrapped_rows() {
        let b = "one long\nparagraph\nnext";
        let hard = [18usize]; // only the second \n is hard
        assert_eq!(line_range_at(b, 4, &hard), Some((0, 18)));
        assert_eq!(line_range_at(b, 10, &hard), Some((0, 18)));
        assert_eq!(line_range_at(b, 19, &hard), Some((19, 23)));
    }

    #[test]
    fn line_range_at_on_hard_break_returns_empty_line() {
        let b = "a\n\nb";
        let hard = [1usize, 2];
        assert_eq!(line_range_at(b, 1, &hard), None);
        assert_eq!(line_range_at(b, 2, &hard), None);
    }

    #[test]
    fn pointer_word_drops_the_punctuation_prose_wraps_it_in() {
        let word = |text: &str, at: &str| {
            let pos = text.find(at).unwrap();
            let (start, end) = pointer_word_range_at(text, pos, &[]).unwrap();
            text[start..end].to_string()
        };
        assert_eq!(word(r#"let p = "/tmp/a.rs";"#, "tmp"), "/tmp/a.rs");
        assert_eq!(word("call(path);", "path"), "call(path)");
        assert_eq!(word("println!(path);", "pa"), "println!(path)");
        assert_eq!(word("see (the docs).", "docs"), "docs");
        assert_eq!(word("ends here.", "here"), "here");
        assert_eq!(
            word("open <https://x.dev/a?b=c>,", "https"),
            "https://x.dev/a?b=c"
        );
        assert_eq!(word("don't stop", "don"), "don't");
        assert_eq!(word("file.rs:12: error", "file"), "file.rs:12");
    }

    #[test]
    fn pointer_word_on_its_punctuation_takes_the_whole_word() {
        let text = "x = \"quoted\";";
        let pos = text.find(';').unwrap();
        assert_eq!(pointer_word_range_at(text, pos, &[]), Some((4, text.len())));
        assert_eq!(pointer_word_range_at("...", 1, &[]), Some((0, 3)));
    }
}
