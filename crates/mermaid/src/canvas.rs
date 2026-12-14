//! Cell grid with mergeable box-drawing lines and per-cell paint. Text is
//! placed by grapheme cluster, each taking the cells a terminal gives it.

use crate::text::{graphemes, width};
use crate::{Diagram, Paint, Rgb, Span};

pub(crate) const UP: u8 = 1;
pub(crate) const RIGHT: u8 = 2;
pub(crate) const DOWN: u8 = 4;
pub(crate) const LEFT: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stroke {
    Solid,
    Dotted,
    Thick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cell {
    Empty,
    Char(char),
    /// Multi-character grapheme cluster, an index into `Canvas::clusters`.
    Cluster(u32),
    /// Cell covered by the wide character or cluster to its left.
    Wide,
    /// Line segments leaving the cell center. `dotted` and `thick` mark
    /// which of those directions use that stroke.
    Line {
        mask: u8,
        dotted: u8,
        thick: u8,
    },
}

pub(crate) struct Canvas {
    width: usize,
    cells: Vec<Vec<Cell>>,
    clusters: Vec<Box<str>>,
    paints: Vec<Vec<Paint>>,
    /// Paint given to the cells drawn next.
    pen: Paint,
}

impl Canvas {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            cells: vec![vec![Cell::Empty; width]; height],
            clusters: Vec::new(),
            paints: vec![vec![Paint::default(); width]; height],
            pen: Paint::default(),
        }
    }

    /// Draws with `pen` until the next call.
    pub(crate) fn set_pen(&mut self, pen: Paint) {
        self.pen = pen;
    }

    /// Sets the background of a rectangle, keeping its content.
    pub(crate) fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, bg: Rgb) {
        for row in self.paints.iter_mut().skip(y).take(h) {
            for paint in row.iter_mut().skip(x).take(w) {
                paint.bg = Some(bg);
            }
        }
    }

    fn cell_mut(&mut self, x: usize, y: usize) -> Option<&mut Cell> {
        self.cells.get_mut(y).and_then(|row| row.get_mut(x))
    }

    /// Writes one character, clearing any wide text it overlaps.
    pub(crate) fn put(&mut self, x: usize, y: usize, c: char) {
        self.put_cluster(x, y, c.encode_utf8(&mut [0; 4]));
    }

    /// Writes one grapheme cluster over the cells it takes, clearing any
    /// wide text it overlaps. Clusters that take no cells are skipped.
    fn put_cluster(&mut self, x: usize, y: usize, cluster: &str) {
        let w = width(cluster);
        if w == 0 || x + w > self.width || y >= self.cells.len() {
            return;
        }
        for cx in x..x + w {
            self.clear_span(cx, y);
        }
        let mut chars = cluster.chars();
        self.cells[y][x] = match (chars.next(), chars.next()) {
            (Some(c), None) => Cell::Char(c),
            _ => {
                self.clusters.push(cluster.into());
                Cell::Cluster(self.clusters.len() as u32 - 1)
            }
        };
        self.paints[y][x] = self.pen;
        for cell in &mut self.cells[y][x + 1..x + w] {
            *cell = Cell::Wide;
        }
    }

    /// Empties every cell of the wide text covering column `x`, so no
    /// half-drawn character is left behind.
    fn clear_span(&mut self, x: usize, y: usize) {
        let row = &mut self.cells[y];
        let start = row[..=x]
            .iter()
            .rposition(|cell| *cell != Cell::Wide)
            .unwrap_or(0);
        let end = row[x + 1..]
            .iter()
            .position(|cell| *cell != Cell::Wide)
            .map_or(row.len(), |n| x + 1 + n);
        if end - start > 1 {
            row[start..end].fill(Cell::Empty);
        }
    }

    /// Writes text left to right starting at `x`. Returns the end column.
    pub(crate) fn text(&mut self, x: usize, y: usize, s: &str) -> usize {
        let mut col = x;
        for cluster in graphemes(s) {
            self.put_cluster(col, y, cluster);
            col += width(cluster);
        }
        col
    }

    pub(crate) fn text_centered(&mut self, x: usize, w: usize, y: usize, s: &str) {
        let pad = w.saturating_sub(width(s)) / 2;
        self.text(x + pad, y, s);
    }

    /// Adds line directions to a cell. A box border character in the cell
    /// grows a junction toward `dirs` when one exists; other characters are
    /// left alone.
    pub(crate) fn line(&mut self, x: usize, y: usize, dirs: u8, stroke: Stroke) {
        let pen = self.pen;
        if let Some(paint) = self.paints.get_mut(y).and_then(|row| row.get_mut(x)) {
            // A port grown on a border keeps the border's paint.
            if !matches!(self.cells[y][x], Cell::Char(_) | Cell::Cluster(_)) {
                *paint = pen;
            }
        }
        let Some(cell) = self.cell_mut(x, y) else {
            return;
        };
        let (dotted, thick) = match stroke {
            Stroke::Solid => (0, 0),
            Stroke::Dotted => (dirs, 0),
            Stroke::Thick => (0, dirs),
        };
        match cell {
            Cell::Empty => {
                *cell = Cell::Line {
                    mask: dirs,
                    dotted,
                    thick,
                }
            }
            Cell::Line {
                mask,
                dotted: d,
                thick: t,
            } => {
                *d = (*d & !dirs) | dotted;
                *t = (*t & !dirs) | thick;
                *mask |= dirs;
            }
            Cell::Char(c) => {
                if let Some(j) = join(*c, dirs) {
                    *c = j;
                }
            }
            Cell::Cluster(_) | Cell::Wide => {}
        }
    }

    /// Draws an axis-aligned run from `a` to `b`, both inclusive, with the
    /// end cells only receiving the half that points inward.
    pub(crate) fn run(&mut self, a: (usize, usize), b: (usize, usize), stroke: Stroke) {
        let (ax, ay) = a;
        let (bx, by) = b;
        if ay == by {
            let (lo, hi) = (ax.min(bx), ax.max(bx));
            for x in lo..=hi {
                let mut dirs = 0;
                if x > lo {
                    dirs |= LEFT;
                }
                if x < hi {
                    dirs |= RIGHT;
                }
                if dirs != 0 {
                    self.line(x, ay, dirs, stroke);
                }
            }
        } else if ax == bx {
            let (lo, hi) = (ay.min(by), ay.max(by));
            for y in lo..=hi {
                let mut dirs = 0;
                if y > lo {
                    dirs |= UP;
                }
                if y < hi {
                    dirs |= DOWN;
                }
                if dirs != 0 {
                    self.line(ax, y, dirs, stroke);
                }
            }
        }
    }

    /// Draws a rectangle border with the given corner and edge glyphs.
    pub(crate) fn frame(&mut self, x: usize, y: usize, w: usize, h: usize, glyphs: &Frame) {
        if w < 2 || h < 2 {
            return;
        }
        let (r, b) = (x + w - 1, y + h - 1);
        for cx in x + 1..r {
            self.put(cx, y, glyphs.top);
            self.put(cx, b, glyphs.bottom);
        }
        for cy in y + 1..b {
            self.put(x, cy, glyphs.left);
            self.put(r, cy, glyphs.right);
        }
        self.put(x, y, glyphs.corners[0]);
        self.put(r, y, glyphs.corners[1]);
        self.put(x, b, glyphs.corners[2]);
        self.put(r, b, glyphs.corners[3]);
    }

    /// First column in `from..to` that starts `len` cells of plain
    /// horizontal line on row `y`, with nothing crossing them.
    pub(crate) fn plain_run(&self, y: usize, from: usize, to: usize, len: usize) -> Option<usize> {
        let row = self.cells.get(y)?;
        let plain =
            |x: usize| matches!(row.get(x), Some(Cell::Line { mask, .. }) if *mask == LEFT | RIGHT);
        (from..to.saturating_sub(len) + 1).find(|&x| (x..x + len).all(plain))
    }

    pub(crate) fn clear_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let right = (x + w).min(self.width);
        if x < right {
            for row in y..(y + h).min(self.cells.len()) {
                self.clear_span(x, row);
                self.clear_span(right - 1, row);
            }
        }
        for row in self.cells.iter_mut().skip(y).take(h) {
            for cell in row.iter_mut().skip(x).take(w) {
                *cell = Cell::Empty;
            }
        }
        for row in self.paints.iter_mut().skip(y).take(h) {
            for paint in row.iter_mut().skip(x).take(w) {
                *paint = Paint::default();
            }
        }
    }

    fn glyph(&self, x: usize, y: usize) -> char {
        let Cell::Line {
            mask,
            dotted,
            thick,
        } = self.cells[y][x]
        else {
            return ' ';
        };
        line_glyph(mask, dotted, thick)
    }

    /// Rows of styled spans without trailing blanks or blank edge rows.
    /// Blank cells with a background count as content.
    pub(crate) fn render(&self) -> Diagram {
        let mut rows: Vec<Vec<(Glyph, Paint)>> = (0..self.cells.len())
            .map(|y| {
                let mut row = Vec::new();
                for (x, cell) in self.cells[y].iter().enumerate() {
                    let glyph = match cell {
                        Cell::Empty => Glyph::Char(' '),
                        Cell::Char(c) => Glyph::Char(*c),
                        Cell::Cluster(i) => Glyph::Cluster(&self.clusters[*i as usize]),
                        Cell::Wide => continue,
                        Cell::Line { .. } => Glyph::Char(self.glyph(x, y)),
                    };
                    row.push((glyph, self.paints[y][x]));
                }
                while row.last().is_some_and(|&(glyph, paint)| {
                    matches!(glyph, Glyph::Char(c) if c.is_whitespace()) && paint.bg.is_none()
                }) {
                    row.pop();
                }
                row
            })
            .collect();
        while rows.last().is_some_and(Vec::is_empty) {
            rows.pop();
        }
        let lead = rows.iter().take_while(|r| r.is_empty()).count();
        rows.drain(..lead);
        Diagram::new(rows.into_iter().map(spans).collect())
    }
}

/// What one drawn cell shows.
#[derive(Clone, Copy)]
enum Glyph<'a> {
    Char(char),
    Cluster(&'a str),
}

/// Joins neighboring cells with the same paint into spans.
fn spans(cells: Vec<(Glyph, Paint)>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for (glyph, paint) in cells {
        let mut buf = [0; 4];
        let glyph = match glyph {
            Glyph::Char(c) => c.encode_utf8(&mut buf),
            Glyph::Cluster(s) => s,
        };
        match out.last_mut() {
            Some(span) if span.paint == paint => span.text.push_str(glyph),
            _ => out.push(Span {
                text: glyph.to_owned(),
                paint,
            }),
        }
    }
    out
}

pub(crate) struct Frame {
    pub top: char,
    pub bottom: char,
    pub left: char,
    pub right: char,
    /// Top-left, top-right, bottom-left, bottom-right.
    pub corners: [char; 4],
}

impl Frame {
    pub(crate) const fn new(h: char, v: char, corners: [char; 4]) -> Self {
        Self {
            top: h,
            bottom: h,
            left: v,
            right: v,
            corners,
        }
    }
}

pub(crate) const SQUARE: Frame = Frame::new('─', '│', ['┌', '┐', '└', '┘']);
pub(crate) const ROUNDED: Frame = Frame::new('─', '│', ['╭', '╮', '╰', '╯']);

fn line_glyph(mask: u8, dotted: u8, thick: u8) -> char {
    let vertical = mask & !(UP | DOWN) == 0;
    let horizontal = mask & !(LEFT | RIGHT) == 0;
    if vertical || horizontal {
        let all = |m: u8| m & mask == mask;
        return match (vertical, all(thick), all(dotted)) {
            (true, true, _) => '┃',
            (true, _, true) => '┆',
            (true, _, _) => '│',
            (false, true, _) => '━',
            (false, _, true) => '┄',
            (false, _, _) => '─',
        };
    }
    let heavy = thick & mask == mask;
    let solid = [
        ' ', ' ', ' ', '└', ' ', '│', '┌', '├', ' ', '┘', '─', '┴', '┐', '┤', '┬', '┼',
    ];
    let bold = [
        ' ', ' ', ' ', '┗', ' ', '┃', '┏', '┣', ' ', '┛', '━', '┻', '┓', '┫', '┳', '╋',
    ];
    if heavy {
        bold[mask as usize]
    } else {
        solid[mask as usize]
    }
}

/// Border character grown toward `dirs` by an attached line.
fn join(c: char, dirs: u8) -> Option<char> {
    let j = match (c, dirs) {
        ('─', DOWN) => '┬',
        ('─', UP) => '┴',
        ('│', RIGHT) => '├',
        ('│', LEFT) => '┤',
        ('═', DOWN) => '╤',
        ('═', UP) => '╧',
        ('║', RIGHT) => '╟',
        ('║', LEFT) => '╢',
        ('┬', UP) | ('┴', DOWN) | ('├', LEFT) | ('┤', RIGHT) => '┼',
        _ => return None,
    };
    Some(j)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_merge_into_junctions() {
        let mut c = Canvas::new(5, 3);
        c.run((0, 1), (4, 1), Stroke::Solid);
        c.run((2, 0), (2, 2), Stroke::Solid);
        c.run((4, 1), (4, 2), Stroke::Dotted);
        assert_eq!(c.render().to_string(), "  │\n──┼─┐\n  │ ┆");
    }

    #[test]
    fn border_grows_port() {
        let mut c = Canvas::new(3, 4);
        c.frame(0, 0, 3, 3, &SQUARE);
        c.run((1, 2), (1, 3), Stroke::Solid);
        assert_eq!(c.render().to_string(), "┌─┐\n│ │\n└┬┘\n │");
    }

    #[test]
    fn wide_chars_take_two_cells() {
        let mut c = Canvas::new(6, 1);
        c.text(0, 0, "请求x");
        c.put(1, 0, 'a');
        assert_eq!(c.render().to_string(), " a求x");
    }

    #[test]
    fn clusters_take_their_terminal_width() {
        let mut c = Canvas::new(8, 2);
        assert_eq!(c.text(0, 0, "👨\u{200d}👩\u{200d}👧e\u{301}x"), 4);
        c.text(0, 1, "🇫🇷🇫x");
        c.put(1, 1, 'a');
        assert_eq!(
            c.render().to_string(),
            "👨\u{200d}👩\u{200d}👧e\u{301}x\n a🇫x"
        );
    }
}
