use super::color_depth::{color_depth, ColorDepth};
use super::grid::{to_crossterm_color, CellSymbol, CellUpdate, Style};
use crossterm::style::{Attribute, Color, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::{cursor, QueueableCommand};
use std::io::Write;

pub fn flush_diff<'a, W: Write>(
    w: &mut W,
    updates: impl Iterator<Item = CellUpdate<'a>>,
) -> std::io::Result<()> {
    flush_diff_at(w, updates, color_depth())
}

/// [`flush_diff`] for an explicit color depth instead of the detected one.
pub fn flush_diff_at<'a, W: Write>(
    w: &mut W,
    updates: impl Iterator<Item = CellUpdate<'a>>,
    depth: ColorDepth,
) -> std::io::Result<()> {
    let mut current = Style::default();
    let mut cursor_x: u16 = u16::MAX;
    let mut cursor_y: u16 = u16::MAX;

    for update in updates {
        if update.y != cursor_y || update.x < cursor_x {
            w.queue(cursor::MoveTo(update.x, update.y))?;
        } else if update.x > cursor_x {
            w.queue(cursor::MoveRight(update.x - cursor_x))?;
        }
        let style = depth.style(update.cell.style());
        if style != current {
            emit_style_diff(w, &current, &style)?;
            current = style;
        }
        let printable = printable_symbol(&update.cell.symbol);
        let width = update.cell.symbol.width();
        let overflow = update.x.saturating_add(width) > update.row_width;
        let (symbol, width) = if overflow {
            (" ", 1)
        } else {
            (printable, width)
        };
        w.write_all(symbol.as_bytes())?;
        cursor_x = update.x.saturating_add(width);
        cursor_y = update.y;
    }

    if cursor_x != u16::MAX {
        w.queue(SetAttribute(Attribute::Reset))?;
    }

    Ok(())
}

fn printable_symbol(symbol: &CellSymbol) -> &str {
    if symbol.as_str().chars().any(char::is_control) {
        " "
    } else {
        symbol.as_str()
    }
}

pub(crate) fn emit_style_diff<W: Write>(
    w: &mut W,
    from: &Style,
    to: &Style,
) -> std::io::Result<()> {
    let need_unbold = from.bold && !to.bold;
    let need_undim = from.dim && !to.dim;
    let need_unitalic = from.italic && !to.italic;
    let need_uncrossed = from.crossedout && !to.crossedout;
    let need_unreverse = from.reverse && !to.reverse;
    let need_ununderline = from.underline && !to.underline;

    let unsets = need_unbold as u8
        + need_undim as u8
        + need_unitalic as u8
        + need_uncrossed as u8
        + need_unreverse as u8
        + need_ununderline as u8;
    let intensity_conflict = (need_unbold && to.dim) || (need_undim && to.bold);

    if unsets >= 2 || intensity_conflict {
        w.queue(SetAttribute(Attribute::Reset))?;

        if let Some(fg) = to.fg {
            w.queue(SetForegroundColor(to_crossterm_color(fg)))?;
        }
        if let Some(bg) = to.bg {
            w.queue(SetBackgroundColor(to_crossterm_color(bg)))?;
        }
        if to.bold {
            w.queue(SetAttribute(Attribute::Bold))?;
        }
        if to.dim {
            w.queue(SetAttribute(Attribute::Dim))?;
        }
        if to.italic {
            w.queue(SetAttribute(Attribute::Italic))?;
        }
        if to.crossedout {
            w.queue(SetAttribute(Attribute::CrossedOut))?;
        }
        if to.reverse {
            w.queue(SetAttribute(Attribute::Reverse))?;
        }
        if to.underline {
            w.queue(SetAttribute(Attribute::Underlined))?;
        }
        return Ok(());
    }

    if need_unbold || need_undim {
        w.queue(SetAttribute(Attribute::NormalIntensity))?;
        if need_unbold && to.dim {
            w.queue(SetAttribute(Attribute::Dim))?;
        }
        if need_undim && to.bold {
            w.queue(SetAttribute(Attribute::Bold))?;
        }
    }
    if need_unitalic {
        w.queue(SetAttribute(Attribute::NoItalic))?;
    }
    if need_uncrossed {
        w.queue(SetAttribute(Attribute::NotCrossedOut))?;
    }
    if need_unreverse {
        w.queue(SetAttribute(Attribute::NoReverse))?;
    }
    if need_ununderline {
        w.queue(SetAttribute(Attribute::NoUnderline))?;
    }

    if !from.bold && to.bold {
        w.queue(SetAttribute(Attribute::Bold))?;
    }
    if !from.dim && to.dim {
        w.queue(SetAttribute(Attribute::Dim))?;
    }
    if !from.italic && to.italic {
        w.queue(SetAttribute(Attribute::Italic))?;
    }
    if !from.crossedout && to.crossedout {
        w.queue(SetAttribute(Attribute::CrossedOut))?;
    }
    if !from.reverse && to.reverse {
        w.queue(SetAttribute(Attribute::Reverse))?;
    }
    if !from.underline && to.underline {
        w.queue(SetAttribute(Attribute::Underlined))?;
    }

    if from.fg != to.fg {
        if let Some(fg) = to.fg {
            w.queue(SetForegroundColor(to_crossterm_color(fg)))?;
        } else {
            w.queue(SetForegroundColor(Color::Reset))?;
        }
    }
    if from.bg != to.bg {
        if let Some(bg) = to.bg {
            w.queue(SetBackgroundColor(to_crossterm_color(bg)))?;
        } else {
            w.queue(SetBackgroundColor(Color::Reset))?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::Grid;
    use smelt_style::style::Color;

    #[test]
    fn flush_empty_diff_produces_no_output() {
        let a = Grid::new(5, 3);
        let b = Grid::new(5, 3);
        let mut out = Vec::new();
        flush_diff(&mut out, a.diff(&b)).unwrap();
        assert!(out.is_empty());
    }

    /// Run `flush_diff` over the diff between `curr` and `prev` and return the bytes
    /// crossterm wrote. Tests assert on the exact byte sequence to pin SGR + cursor codes.
    fn flush_to_string(curr: &Grid, prev: &Grid) -> String {
        flush_to_string_at(curr, prev, ColorDepth::TrueColor)
    }

    fn flush_to_string_at(curr: &Grid, prev: &Grid, depth: ColorDepth) -> String {
        crossterm::style::force_color_output(true);
        let mut out = Vec::new();
        let updates = (0..curr.height()).flat_map(|y| curr.row_diff(y, prev.row(y), depth));
        flush_diff_at(&mut out, updates, depth).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn flush_single_cell_moves_cursor_and_writes_char() {
        let prev = Grid::new(5, 3);
        let mut curr = Grid::new(5, 3);
        curr.as_mut_slice().set(2, 1, 'X', Style::default());
        let s = flush_to_string(&curr, &prev);
        // MoveTo(2, 1) emits "\x1b[2;3H" (1-based, row-first).
        assert!(
            s.starts_with("\x1b[2;3H"),
            "expected MoveTo before char, got {s:?}"
        );
        // Char follows; final reset closes the run.
        assert!(s.contains("\x1b[2;3HX"));
        assert!(s.ends_with("\x1b[0m"));
    }

    #[test]
    fn flush_styled_cell_emits_an_sgr_before_the_char() {
        let prev = Grid::new(5, 1);
        let mut curr = Grid::new(5, 1);
        curr.as_mut_slice()
            .set(0, 0, 'A', Style::new().fg(Color::Red));
        let s = flush_to_string(&curr, &prev);
        // We don't pin the exact bytes (crossterm picks the encoding for
        // named colors). The contract: a styled cell emits *some* SGR
        // sequence before the char, distinct from the default empty.
        let a_pos = s.find('A').expect("A in output");
        let before_a = &s[..a_pos];
        assert!(
            before_a.contains("\x1b[") && before_a.matches("\x1b[").count() >= 2,
            "expected at least one SGR escape before A (after the MoveTo), got {before_a:?}"
        );
    }

    #[test]
    fn flush_resets_style_at_end() {
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice().set(0, 0, 'A', Style::new().bold());
        let mut out = Vec::new();
        flush_diff(&mut out, curr.diff(&prev)).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.ends_with("\x1b[0m"));
        assert_eq!(s.matches("\x1b[0m").count(), 1);
    }

    #[test]
    fn flush_never_emits_cell_control_characters() {
        let prev = Grid::new(4, 1);
        let mut curr = Grid::new(4, 1);
        curr.as_mut_slice().set(0, 0, 'A', Style::default());
        curr.as_mut_slice().set(1, 0, '\r', Style::default());
        curr.as_mut_slice().set(2, 0, '\x1b', Style::default());
        curr.as_mut_slice().set(3, 0, 'B', Style::default());

        let s = flush_to_string(&curr, &prev);
        assert!(
            !s.contains('\r'),
            "carriage return leaked into flush bytes: {s:?}"
        );
        assert!(
            s.contains("A  B"),
            "control cells should render as spaces: {s:?}"
        );
    }

    // ── Color encodings ───────────────────────────────────────────────────

    #[test]
    fn flush_emits_ansi_palette_color_code() {
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice()
            .set(0, 0, 'A', Style::new().fg(Color::AnsiValue(208)));
        let s = flush_to_string(&curr, &prev);
        // Crossterm encodes ANSI palette fg as "\x1b[38;5;<n>m".
        assert!(s.contains("\x1b[38;5;208m"), "got {s:?}");
    }

    #[test]
    fn flush_emits_rgb_color_code() {
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice().set(
            0,
            0,
            'A',
            Style::new().fg(Color::Rgb {
                r: 10,
                g: 20,
                b: 30,
            }),
        );
        let s = flush_to_string(&curr, &prev);
        // Crossterm encodes truecolor fg as "\x1b[38;2;r;g;bm".
        assert!(s.contains("\x1b[38;2;10;20;30m"), "got {s:?}");
    }

    #[test]
    fn flush_snaps_rgb_to_the_palette_on_a_256_color_terminal() {
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice().set(
            0,
            0,
            'A',
            Style::new()
                .fg(Color::Rgb { r: 255, g: 0, b: 0 })
                .bg(Color::Rgb {
                    r: 128,
                    g: 128,
                    b: 128,
                }),
        );
        let palette = flush_to_string_at(&curr, &prev, ColorDepth::Palette256);
        assert!(palette.contains("\x1b[38;5;196m"), "got {palette:?}");
        assert!(palette.contains("\x1b[48;5;244m"), "got {palette:?}");
        assert!(!palette.contains(";2;"), "got {palette:?}");

        let truecolor = flush_to_string_at(&curr, &prev, ColorDepth::TrueColor);
        assert!(
            truecolor.contains("\x1b[38;2;255;0;0m"),
            "got {truecolor:?}"
        );
        assert!(
            truecolor.contains("\x1b[48;2;128;128;128m"),
            "got {truecolor:?}"
        );
    }

    #[test]
    fn palette_diff_compares_displayed_colors_without_losing_attribute_changes() {
        let mut prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        let red = Style::new()
            .fg(Color::Rgb { r: 255, g: 0, b: 0 })
            .bg(Color::AnsiValue(244));
        let near = Style::new()
            .fg(Color::Rgb { r: 254, g: 0, b: 0 })
            .bg(Color::Rgb {
                r: 128,
                g: 128,
                b: 128,
            });
        prev.as_mut_slice().put_str(0, 0, "abc", red);
        curr.as_mut_slice().put_str(0, 0, "abc", near);
        assert!(flush_to_string_at(&curr, &prev, ColorDepth::Palette256).is_empty());
        assert!(flush_to_string(&curr, &prev).contains("abc"));
        curr.as_mut_slice().set(1, 0, 'b', near.bold());
        curr.as_mut_slice().set(2, 0, 'X', red.bold());
        let palette = flush_to_string_at(&curr, &prev, ColorDepth::Palette256);
        assert!(palette.starts_with("\x1b[1;2H"), "{palette:?}");
        assert!(palette.contains("bX"), "{palette:?}");
    }

    #[test]
    fn flush_leaves_named_and_palette_colors_alone_on_a_256_color_terminal() {
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice()
            .set(0, 0, 'A', Style::new().fg(Color::AnsiValue(208)));
        curr.as_mut_slice()
            .set(1, 0, 'B', Style::new().fg(Color::Red));
        let truecolor = flush_to_string_at(&curr, &prev, ColorDepth::TrueColor);
        let palette = flush_to_string_at(&curr, &prev, ColorDepth::Palette256);
        assert_eq!(truecolor, palette);
    }

    #[test]
    fn flush_emits_distinct_sgr_for_fg_vs_bg() {
        // A cell that only sets bg must produce different bytes than one
        // that only sets fg with the same color - fg/bg can't collapse.
        let render = |s: Style| {
            let prev = Grid::new(3, 1);
            let mut curr = Grid::new(3, 1);
            curr.as_mut_slice().set(0, 0, 'A', s);
            flush_to_string(&curr, &prev)
        };
        let fg_only = render(Style::new().fg(Color::Blue));
        let bg_only = render(Style::new().bg(Color::Blue));
        assert_ne!(fg_only, bg_only);
    }

    // ── Text attributes ──────────────────────────────────────────────────

    #[test]
    fn flush_emits_each_text_attribute() {
        let cases = [
            (Style::new().bold(), "\x1b[1m"),
            (Style::new().dim(), "\x1b[2m"),
            (Style::new().italic(), "\x1b[3m"),
            (Style::new().underline(), "\x1b[4m"),
            (Style::new().reverse(), "\x1b[7m"),
            (Style::new().crossedout(), "\x1b[9m"),
        ];
        for (style, sgr) in cases {
            let prev = Grid::new(3, 1);
            let mut curr = Grid::new(3, 1);
            curr.as_mut_slice().set(0, 0, 'A', style);
            let s = flush_to_string(&curr, &prev);
            assert!(s.contains(sgr), "{style:?}: got {s:?}");
        }
    }

    // ── Transitions & cursor ─────────────────────────────────────────────

    #[test]
    fn flush_re_emits_sgr_when_style_changes_mid_run() {
        // Two adjacent cells with different styles must not share one SGR
        // run - there must be an escape between them.
        let prev = Grid::new(3, 1);
        let mut curr = Grid::new(3, 1);
        curr.as_mut_slice().set(0, 0, 'A', Style::default());
        curr.as_mut_slice()
            .set(1, 0, 'B', Style::new().fg(Color::Red));
        let s = flush_to_string(&curr, &prev);
        let a_pos = s.find('A').expect("A in output");
        let b_pos = s.find('B').expect("B in output");
        let between = &s[a_pos + 1..b_pos];
        assert!(
            between.contains("\x1b["),
            "expected an SGR escape between unstyled A and styled B, got {between:?}"
        );
    }

    #[test]
    fn flush_noncontiguous_cells_emit_moveto_between() {
        let prev = Grid::new(10, 2);
        let mut curr = Grid::new(10, 2);
        curr.as_mut_slice().set(0, 0, 'A', Style::default());
        curr.as_mut_slice().set(5, 1, 'B', Style::default());
        let s = flush_to_string(&curr, &prev);
        // 'A' at (0,0) → MoveTo(0,0) = "\x1b[1;1H". Then 'B' at (5,1) →
        // MoveTo(5,1) = "\x1b[2;6H".
        assert!(s.contains("\x1b[1;1HA"), "got {s:?}");
        assert!(s.contains("\x1b[2;6HB"), "got {s:?}");
    }

    #[test]
    fn flush_contiguous_cells_share_one_moveto() {
        let prev = Grid::new(10, 1);
        let mut curr = Grid::new(10, 1);
        curr.as_mut_slice().set(0, 0, 'A', Style::default());
        curr.as_mut_slice().set(1, 0, 'B', Style::default());
        curr.as_mut_slice().set(2, 0, 'C', Style::default());
        let s = flush_to_string(&curr, &prev);
        // Only one MoveTo at the start; the rest stream after.
        assert!(s.contains("\x1b[1;1HABC"), "got {s:?}");
    }

    #[test]
    fn flush_advances_across_unchanged_cells_after_wide_glyphs() {
        let prev = Grid::new(10, 1);
        let mut curr = Grid::new(10, 1);
        curr.as_mut_slice().set(0, 0, '漢', Style::default());
        curr.as_mut_slice().set(3, 0, 'A', Style::default());
        curr.as_mut_slice().set(9, 0, 'Z', Style::default());
        let s = flush_to_string(&curr, &prev);
        assert!(s.contains("漢\x1b[1CA\x1b[5CZ"), "{s:?}");
        let size = |n| std::num::NonZeroU16::new(n).unwrap();
        let mut terminal = vt100::Parser::new(size(1), size(10), 0);
        terminal.process(s.as_bytes());
        assert_eq!(terminal.screen().contents(), "漢 A     Z");
    }

    #[test]
    fn flush_tracks_cursor_after_wide_glyphs() {
        let prev = Grid::new(10, 1);
        let mut curr = Grid::new(10, 1);
        curr.as_mut_slice().set(0, 0, '漢', Style::default());
        curr.as_mut_slice().set(2, 0, 'A', Style::default());
        let s = flush_to_string(&curr, &prev);

        assert!(
            s.contains("\x1b[1;1H漢A"),
            "wide glyph and following cell should stream in one run, got {s:?}"
        );
    }

    #[test]
    fn flush_streams_complete_graphemes_and_tracks_their_width() {
        for (grapheme, width) in [
            ("a\u{308}", 1),
            ("\u{1f1e8}", 2),
            ("\u{1f1e8}\u{1f1e6}\u{1f1fa}", 4),
            ("👩\u{200d}💻", 2),
            ("9\u{fe0f}", 2),
            ("🇨🇦", 2),
        ] {
            let prev = Grid::new(10, 1);
            let mut curr = Grid::new(10, 1);
            let end = curr
                .as_mut_slice()
                .put_str(0, 0, grapheme, Style::default());
            assert_eq!(end, width);
            curr.as_mut_slice().set(end, 0, 'X', Style::default());

            let s = flush_to_string(&curr, &prev);

            assert!(
                s.contains(&format!("\x1b[1;1H{grapheme}X")),
                "grapheme and following cell should stream in one run: {s:?}"
            );
        }
    }

    #[test]
    fn flush_streams_private_use_icons_as_narrow_glyphs() {
        let prev = Grid::new(10, 1);
        let mut curr = Grid::new(10, 1);
        curr.as_mut_slice().set(0, 0, '\u{e6b2}', Style::default());
        curr.as_mut_slice().set(1, 0, 'A', Style::default());
        let s = flush_to_string(&curr, &prev);

        assert!(
            s.contains("\x1b[1;1H\u{e6b2}A"),
            "private-use icon and following cell should stream as narrow glyphs, got {s:?}"
        );
    }

    #[test]
    fn flush_does_not_emit_wide_glyph_at_right_edge() {
        let prev = Grid::new(2, 1);
        let mut curr = Grid::new(2, 1);
        let cell = curr.cell_mut(1, 0).expect("right edge cell");
        cell.symbol = CellSymbol::new("漢");
        cell.set_style(Style::default());

        let s = flush_to_string(&curr, &prev);
        assert!(
            !s.contains('漢'),
            "right-edge wide glyph would force terminal wrap: {s:?}"
        );
        assert!(
            s.contains("\x1b[1;2H "),
            "expected a clearing space, got {s:?}"
        );
    }

    #[test]
    fn flush_clears_wide_glyph_continuation() {
        for glyph in ["\u{6f22}", "\u{1f1e8}", "\u{1f1e8}\u{1f1e6}"] {
            let mut prev = Grid::new(10, 1);
            let end = prev.as_mut_slice().put_str(0, 0, glyph, Style::default());
            assert_eq!(end, 2);
            prev.as_mut_slice().set(end, 0, 'A', Style::default());
            let curr = Grid::new(10, 1);
            let s = flush_to_string(&curr, &prev);

            assert!(
                s.contains("\x1b[1;1H   "),
                "clearing a wide glyph must rewrite its continuation cell, got {s:?}"
            );
        }
    }
}
