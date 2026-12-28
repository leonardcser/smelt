use super::color_depth::color_depth;
use super::flush::flush_diff_at;
use super::grid::{Cell, Grid, RowSet};
use super::kitty;
use super::Notice;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::QueueableCommand;
use std::io::{BufWriter, Write};

/// Most grids a frame holds at once: the composed frame and its presented copy.
const MAX_SPARE_GRIDS: usize = 2;

/// Offscreen images the terminal keeps, in screens' worth of cells.
const OFFSCREEN_IMAGE_SCREENS: usize = 4;

/// Double-buffered terminal renderer. Diffs each frame against `previous`
/// and flushes only changed cells, scrolling the terminal first when whole
/// rows moved; `force_redraw` triggers a full repaint.
///
/// [`Self::begin_present`] draws over a base grid. When the screen already
/// shows that base, only the rows drawn over it are reverted, compared and
/// written.
#[derive(Clone)]
pub struct Compositor {
    /// Grids handed back after a frame, reused so frames do not allocate.
    spare: Vec<Grid>,
    previous: Grid,
    screen: Screen,
    next_loan: u64,
    /// Storage reused by every loan.
    reverted: Reverted,
    width: u16,
    height: u16,
    force_redraw: bool,
    images: kitty::ResidentImages,
    /// Where the last frame left the terminal's cursor, when it placed it.
    cursor: Option<(u16, u16)>,
}

/// What `previous` holds besides the last flushed frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Unknown,
    /// Presented over this base: its unwritten rows equal the base.
    Presented(u64),
    /// Lent to the present frame with this loan, and replaced by a placeholder.
    Lent(u64),
}

/// The rows a present reverted, and the cells they showed before, row by row.
#[derive(Clone, Default)]
struct Reverted {
    rows: RowSet,
    cells: Vec<Cell>,
}

/// A frame from [`Compositor::begin_present`], for [`Compositor::flush_present`].
pub struct PresentFrame {
    grid: Grid,
    base: u64,
    /// Set when `grid` is the lent screen grid rather than a copy of the base.
    loan: Option<Loan>,
}

struct Loan {
    id: u64,
    reverted: Reverted,
}

impl PresentFrame {
    pub fn grid_mut(&mut self) -> &mut Grid {
        &mut self.grid
    }
}

impl Compositor {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            spare: Vec::new(),
            previous: Grid::new(width, height),
            screen: Screen::Unknown,
            next_loan: 0,
            reverted: Reverted::default(),
            width,
            height,
            force_redraw: true,
            images: kitty::ResidentImages::default(),
            cursor: None,
        }
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.previous.resize(width, height);
        self.force_redraw = true;
    }

    /// Hand out a cleared grid at the current size for the next frame.
    ///
    /// The caller owns the grid while painting, so paint phases can release and
    /// reacquire other borrows freely. Pass it back to [`Self::flush_frame`].
    pub fn begin_frame(&mut self) -> Grid {
        let mut frame = self.take_spare();
        if frame.width() != self.width || frame.height() != self.height {
            frame.resize(self.width, self.height);
        } else {
            frame.clear_all();
        }
        frame
    }

    /// Hand out a copy of `source` for the next frame, in a reused grid.
    pub fn begin_copy(&mut self, source: &Grid) -> Grid {
        let mut frame = self.take_spare();
        frame.copy_from(source);
        frame
    }

    /// Return a grid from [`Self::begin_frame`] that will not be flushed.
    pub fn recycle(&mut self, grid: Grid) {
        if self.spare.len() < MAX_SPARE_GRIDS {
            self.spare.push(grid);
        }
    }

    fn take_spare(&mut self) -> Grid {
        self.spare.pop().unwrap_or_else(|| Grid::new(0, 0))
    }

    /// Start a frame drawn over `base`. Grids with the same `base_id` must be
    /// equal.
    pub fn begin_present(&mut self, base: &Grid, base_id: u64) -> PresentFrame {
        let size = (self.width, self.height);
        let incremental = self.screen == Screen::Presented(base_id)
            && !self.force_redraw
            && (base.width(), base.height()) == size
            && (self.previous.width(), self.previous.height()) == size;
        if !incremental {
            return PresentFrame {
                grid: self.begin_copy(base),
                base: base_id,
                loan: None,
            };
        }
        let placeholder = self.take_spare();
        let mut grid = std::mem::replace(&mut self.previous, placeholder);
        let mut reverted = std::mem::take(&mut self.reverted);
        grid.revert_written(base, &mut reverted.rows, &mut reverted.cells);
        let id = self.next_loan;
        self.next_loan = id.wrapping_add(1);
        self.screen = Screen::Lent(id);
        PresentFrame {
            grid,
            base: base_id,
            loan: Some(Loan { id, reverted }),
        }
    }

    /// Flush a frame from [`Self::begin_present`] drawn over `base`.
    pub fn flush_present<W: Write>(
        &mut self,
        w: &mut W,
        frame: PresentFrame,
        base: &Grid,
    ) -> std::io::Result<()> {
        let PresentFrame {
            grid,
            base: base_id,
            loan,
        } = frame;
        let Some(Loan { id, reverted }) = loan else {
            return self.flush_presented(w, grid, base_id);
        };
        let mut rows = reverted.rows.clone();
        rows.union_with(grid.written_rows());
        let size = (self.width, self.height);
        // A frame begun or flushed since, or an image to upload, needs a whole
        // frame.
        let incremental = self.screen == Screen::Lent(id)
            && (grid.width(), grid.height()) == size
            && (base.width(), base.height()) == size
            && !rows.iter().any(|y| grid.row_has_image(y));
        if !incremental {
            self.reverted = reverted;
            return self.flush_presented(w, grid, base_id);
        }
        let placeholder = std::mem::replace(&mut self.previous, grid);
        self.recycle(placeholder);
        let mut update = Update::new(w);
        let result = (|| {
            let depth = color_depth();
            let mut before = reverted.cells.chunks(usize::from(self.width).max(1));
            let updates = rows.iter().flat_map(|y| {
                let old = if reverted.rows.contains(y) {
                    before.next().unwrap_or_default()
                } else {
                    base.row(y)
                };
                self.previous.row_diff(y, old, depth)
            });
            flush_diff_at(&mut update, updates, depth)?;
            update.finish(self.cursor, self.previous.terminal_cursor_position())
        })();
        self.reverted = reverted;
        self.cursor = result.as_ref().copied().unwrap_or_default();
        if result.is_ok() {
            self.screen = Screen::Presented(base_id);
        } else {
            self.screen = Screen::Unknown;
            self.force_redraw = true;
        }
        result.map(drop)
    }

    fn flush_presented<W: Write>(
        &mut self,
        w: &mut W,
        grid: Grid,
        base_id: u64,
    ) -> std::io::Result<()> {
        let result = self.flush_frame(w, grid);
        if result.is_ok() {
            self.screen = Screen::Presented(base_id);
        }
        result
    }

    /// Flush a frame from [`Self::begin_frame`] and recycle its grid.
    pub fn flush_frame<W: Write>(&mut self, w: &mut W, mut frame: Grid) -> std::io::Result<()> {
        // A lent screen grid left a placeholder to diff against.
        self.force_redraw |= matches!(self.screen, Screen::Lent(_));
        self.screen = Screen::Unknown;
        let visible = frame.visible_images();
        let offscreen_cells =
            OFFSCREEN_IMAGE_SCREENS * usize::from(self.width) * usize::from(self.height);
        let changes = self
            .images
            .changes(&visible, self.force_redraw, offscreen_cells);
        let mut update = Update::new(w);
        let result = (|| {
            for id in &changes.deletes {
                kitty::delete_image(&mut update, *id)?;
            }
            for image in &changes.uploads {
                kitty::transmit_image(&mut update, image.id, image)?;
            }

            if self.force_redraw || !changes.uploads.is_empty() {
                flush_full(&frame, &mut update)?;
            } else {
                flush_changes(&frame, &mut self.previous, &mut update)?;
            }
            update.finish(self.cursor, frame.terminal_cursor_position())
        })();
        self.cursor = result.as_ref().copied().unwrap_or_default();

        if result.is_ok() {
            frame.swap_with(&mut self.previous);
            self.force_redraw = false;
            self.images.commit(&visible, &changes);
        } else {
            self.force_redraw = true;
        }
        self.recycle(frame);
        result.map(drop)
    }

    /// Render one frame. The hardware caret stays hidden for the lifetime of
    /// the app - any visible cursor is painted into the grid, so it rides the
    /// diff atomically with the rest of the frame. Its hidden position is still
    /// restored to the painted caret so terminal-managed preedit text has a
    /// stable anchor.
    pub fn render_with<W: Write, F: FnOnce(&mut Grid)>(
        &mut self,
        w: &mut W,
        paint: F,
    ) -> std::io::Result<()> {
        let mut frame = self.begin_frame();
        paint(&mut frame);
        self.flush_frame(w, frame)
    }

    pub fn set_terminal_focus(&mut self, focused: bool) {
        if self.images.set_focus(focused) && matches!(self.screen, Screen::Presented(_)) {
            // An incremental present skips unchanged image rows. Recheck
            // the whole grid without forcing uploads of other images.
            self.screen = Screen::Unknown;
        }
    }

    pub fn force_redraw(&mut self) {
        self.force_redraw = true;
    }

    /// The most recently flushed grid (snapshot harnesses read this after a discard-writer render).
    pub fn previous(&self) -> &Grid {
        &self.previous
    }
}

/// One synchronized terminal update. It opens with the first byte written, so
/// a frame that changes nothing sends nothing.
struct Update<'a, W: Write> {
    /// The diff arrives a cell at a time, and each write to a terminal is a
    /// system call.
    terminal: BufWriter<&'a mut W>,
    open: bool,
}

impl<'a, W: Write> Update<'a, W> {
    fn new(terminal: &'a mut W) -> Self {
        Self {
            terminal: BufWriter::new(terminal),
            open: false,
        }
    }

    /// Leaves the cursor, now at `from` unless the update wrote something, at
    /// `to`. Returns where the terminal's cursor is, when that is known.
    fn finish(
        &mut self,
        from: Option<(u16, u16)>,
        to: Option<(u16, u16)>,
    ) -> std::io::Result<Option<(u16, u16)>> {
        if !self.open && (to.is_none() || to == from) {
            return Ok(from);
        }
        if let Some((x, y)) = to {
            self.queue(crossterm::cursor::MoveTo(x, y))?;
        }
        self.terminal.queue(EndSynchronizedUpdate)?;
        self.terminal.flush()?;
        Ok(to)
    }
}

impl<W: Write> Write for Update<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.open {
            self.terminal.queue(BeginSynchronizedUpdate)?;
            self.open = true;
        }
        self.terminal.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.terminal.flush()
    }
}

/// Rows `top..bottom` whose content moved up by `dy` rows, down when negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scroll {
    top: u16,
    bottom: u16,
    dy: i16,
}

impl Scroll {
    /// Scrolls the terminal's copy of the rows. Rows that move in take the
    /// current background, so the style is reset first. Resetting the margins
    /// also homes the cursor, so the diff that follows positions it again.
    fn queue<W: Write>(self, w: &mut W) -> std::io::Result<()> {
        let rows = self.dy.unsigned_abs();
        let direction = if self.dy > 0 { 'S' } else { 'T' };
        write!(
            w,
            "\x1b[0m\x1b[{};{}r\x1b[{rows}{direction}\x1b[r",
            self.top + 1,
            self.bottom
        )
    }
}

fn flush_changes<W: Write>(frame: &Grid, previous: &mut Grid, w: &mut W) -> std::io::Result<()> {
    if frame.width() != previous.width() || frame.height() != previous.height() {
        return flush_full(frame, w);
    }
    let changed: Vec<usize> = (0..frame.height())
        .map(|y| {
            frame
                .row(y)
                .iter()
                .zip(previous.row(y))
                .filter(|(a, b)| a != b)
                .count()
        })
        .collect();
    let scroll = find_scroll(frame, previous, &changed);
    if let Some(scroll) = scroll {
        scroll.queue(w)?;
        previous.scroll_rows(scroll.top, scroll.bottom, scroll.dy);
    }
    // The scroll search already compared every row. Its counts stay valid
    // outside the scrolled region, where unchanged rows need no second pass.
    let depth = color_depth();
    let updates = (0..frame.height())
        .filter(|&y| {
            changed[y as usize] != 0 || scroll.is_some_and(|s| (s.top..s.bottom).contains(&y))
        })
        .flat_map(|y| frame.row_diff(y, previous.row(y), depth));
    flush_diff_at(w, updates, depth)
}

/// The scroll that spares the diff the most changed cells, when that is at
/// least a row's worth. A candidate is a run of rows with the text of the rows
/// `dy` away in `previous`, as when the transcript moves by whole lines. Their
/// colors may differ, as while new text fades in. Rows are matched by hash: a
/// collision costs cells, not correctness, because the diff that follows
/// repairs every cell the scroll got wrong.
fn find_scroll(frame: &Grid, previous: &Grid, changed: &[usize]) -> Option<Scroll> {
    let (width, height) = (frame.width(), frame.height());
    let mut best_saved = usize::from(width);
    if changed.iter().sum::<usize>() <= best_saved {
        return None;
    }
    let hashes = |grid: &Grid| (0..height).map(|y| grid.text_hash(y)).collect::<Vec<_>>();
    let (now, before) = (hashes(frame), hashes(previous));
    let mut best = None;
    for distance in 1..height as i16 {
        for dy in [distance, -distance] {
            let mut y = 0;
            while y < height {
                let moved = |y: u16| {
                    let source = y as i16 + dy;
                    (0..height as i16).contains(&source)
                        && now[y as usize] == before[source as usize]
                };
                if !moved(y) {
                    y += 1;
                    continue;
                }
                let start = y;
                while y < height && moved(y) {
                    y += 1;
                }
                let saved: usize = changed[start as usize..y as usize].iter().sum();
                if saved > best_saved {
                    best_saved = saved;
                    best = Some(if dy > 0 {
                        Scroll {
                            top: start,
                            bottom: y + dy as u16,
                            dy,
                        }
                    } else {
                        Scroll {
                            top: start - dy.unsigned_abs(),
                            bottom: y,
                            dy,
                        }
                    });
                }
            }
        }
    }
    best
}

fn flush_full<W: Write>(grid: &Grid, w: &mut W) -> std::io::Result<()> {
    use super::grid::Style;
    use crossterm::cursor::MoveTo;
    use crossterm::style::{Attribute, SetAttribute};

    w.queue(SetAttribute(Attribute::Reset))?;
    let depth = color_depth();
    let mut current_style = Style::default();
    for y in 0..grid.height() {
        w.queue(MoveTo(0, y))?;
        let mut terminal_col: u16 = 0;
        let mut x = 0u16;
        while x < grid.width() {
            let cell = grid.cell(x, y);
            // A continuation is normally skipped with its leading wide glyph. If
            // one is reached defensively, paint a space rather than a literal NUL.
            let is_printable = !cell.symbol.is_continuation()
                && !cell.symbol.as_str().chars().any(char::is_control);
            let symbol = if is_printable {
                cell.symbol.as_str()
            } else {
                " "
            };
            let width = if is_printable { cell.symbol.width() } else { 1 };

            // A wide grapheme at the right edge would wrap the terminal.
            let (symbol, emit_width) = if terminal_col + width > grid.width() {
                (" ", 1u16)
            } else {
                (symbol, width)
            };

            let style = depth.style(cell.style());
            if style != current_style {
                super::flush::emit_style_diff(w, &current_style, &style)?;
                current_style = style;
            }
            w.write_all(symbol.as_bytes())?;

            terminal_col += emit_width;
            // Skip the continuation cell so the grid cursor matches the terminal's visual width.
            x += emit_width;
        }
    }
    w.queue(SetAttribute(Attribute::Reset))?;
    write!(w, "{}", Notice::Frame(grid.width(), grid.height()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Style;
    use smelt_style::cell_width;
    use std::sync::Arc;
    use std::sync::{Mutex, OnceLock};

    fn registry_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn unowned_placeholder_is_not_mistaken_for_a_registered_image() {
        let mut compositor = Compositor::new(2, 1);
        let mut output = Vec::new();
        compositor
            .render_with(&mut output, |grid| {
                grid.as_mut_slice().set_symbol(
                    0,
                    0,
                    "\u{10eeee}\u{0305}\u{0305}",
                    Style::new().fg(crate::Color::Rgb { r: 1, g: 2, b: 3 }),
                );
            })
            .unwrap();
        assert!(!output.windows(4).any(|window| window == b"a=T,"));
    }

    #[test]
    fn full_redraw_reaches_the_terminal_in_few_writes() {
        #[derive(Default)]
        struct Terminal {
            writes: usize,
            bytes: usize,
        }
        impl Write for Terminal {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.bytes += bytes.len();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (width, height) = (80, 24);
        let mut terminal = Terminal::default();
        Compositor::new(width, height)
            .render_with(&mut terminal, |grid| {
                for y in 0..height {
                    for x in 0..width {
                        grid.as_mut_slice().set(x, y, 'x', Style::default());
                    }
                }
            })
            .unwrap();
        assert!(terminal.bytes >= usize::from(width * height));
        assert!(
            terminal.writes < usize::from(height),
            "{} writes",
            terminal.writes
        );
    }

    fn contains(output: &[u8], needle: &[u8]) -> bool {
        output.windows(needle.len()).any(|window| window == needle)
    }

    #[test]
    fn full_repaints_end_with_the_size_they_were_drawn_for() {
        let mut compositor = Compositor::new(8, 3);
        let mut draw = |size: Option<(u16, u16)>, mark: char| {
            if let Some((width, height)) = size {
                compositor.resize(width, height);
            }
            let mut out = Vec::new();
            compositor
                .render_with(&mut out, |grid| {
                    grid.as_mut_slice().set(0, 0, mark, Style::default());
                })
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        let end = |columns, rows| format!("\x1b]7635;frame;{columns};{rows}\x07\x1b[?2026l");
        assert!(draw(None, 'a').ends_with(&end(8, 3)));
        let changed = draw(None, 'b');
        assert!(changed.contains('b') && !changed.contains("7635"));
        draw(Some((20, 5)), 'b');
        assert!(draw(Some((12, 4)), 'b').ends_with(&end(12, 4)));
        // The terminal asked for a size, even if it is the one from before.
        assert!(draw(Some((12, 4)), 'b').ends_with(&end(12, 4)));
        assert_eq!(draw(None, 'b'), "");
    }

    fn paint_image(grid: &mut Grid, x: u16, y: u16, image: &Arc<crate::RasterImage>) {
        grid.as_mut_slice().set_image_symbol(
            x,
            y,
            "\u{10eeee}\u{0305}\u{0305}",
            Style::default(),
            image,
        );
    }

    #[test]
    fn focus_retries_only_images_uploaded_while_tmux_was_unfocused() {
        let _lock = registry_test_lock();
        let resident = kitty::register_image(101, "QUJDRA==".into(), 1, 1).unwrap();
        let new = kitty::register_image(102, "RUZHSA==".into(), 1, 1).unwrap();
        let mut compositor = Compositor::new(4, 2);
        let render = |compositor: &mut Compositor, show_new| {
            let mut out = Vec::new();
            compositor
                .render_with(&mut out, |grid| {
                    paint_image(grid, 0, 0, &resident);
                    if show_new {
                        paint_image(grid, 1, 0, &new);
                    }
                })
                .unwrap();
            out
        };
        compositor.set_terminal_focus(true);
        render(&mut compositor, false);
        compositor.set_terminal_focus(false);
        let upload = render(&mut compositor, true);
        assert!(contains(&upload, b"i=102,"));
        assert!(!contains(&render(&mut compositor, true), b"a=T,"));
        compositor.set_terminal_focus(true);
        let retry = render(&mut compositor, true);
        assert_eq!(contains(&retry, b"i=102,"), contains(&upload, b"Ptmux;"));
        assert!(!contains(&retry, b"i=101,"));
        assert!(!contains(&render(&mut compositor, true), b"a=T,"));
    }

    #[test]
    fn image_scrolled_back_into_view_is_not_sent_again() {
        let _lock = registry_test_lock();
        let id = 0x010204;
        let image = kitty::register_image(id, "QUJDRA==".into(), 2, 2).unwrap();
        let mut compositor = Compositor::new(4, 2);
        let mut first = Vec::new();
        compositor
            .render_with(&mut first, |grid| paint_image(grid, 0, 0, &image))
            .unwrap();
        assert!(contains(&first, b"a=T,"));

        let mut away = Vec::new();
        compositor.render_with(&mut away, |_| {}).unwrap();
        assert!(!contains(&away, b"a=d,"));

        let mut returned = Vec::new();
        compositor
            .render_with(&mut returned, |grid| paint_image(grid, 0, 1, &image))
            .unwrap();
        assert!(!contains(&returned, b"a=T,"));
        assert!(contains(&returned, "\u{10eeee}".as_bytes()));
    }

    #[test]
    fn redraw_releases_offscreen_images_and_resends_visible_ones() {
        let _lock = registry_test_lock();
        let shown = kitty::register_image(0x010206, "QUJDRA==".into(), 1, 1).unwrap();
        let hidden = kitty::register_image(0x010207, "QUJDRA==".into(), 1, 1).unwrap();
        let mut compositor = Compositor::new(4, 2);
        compositor
            .render_with(&mut Vec::new(), |grid| {
                paint_image(grid, 0, 0, &shown);
                paint_image(grid, 1, 0, &hidden);
            })
            .unwrap();

        compositor.force_redraw();
        let mut redrawn = Vec::new();
        compositor
            .render_with(&mut redrawn, |grid| paint_image(grid, 0, 0, &shown))
            .unwrap();
        assert!(contains(&redrawn, b"a=T,f=100,q=2,U=1,i=66054,"));
        assert!(contains(&redrawn, b"a=d,d=I,i=66055,"));
        assert!(!compositor.images.contains(hidden.id));
    }

    #[test]
    fn offscreen_image_is_released_once_nothing_retains_it() {
        let _lock = registry_test_lock();
        let id = 0x0a0b0c;
        let image = kitty::register_image(id, "QUJDRA==".into(), 1, 1).unwrap();
        let mut compositor = Compositor::new(2, 1);
        compositor
            .render_with(&mut Vec::new(), |grid| paint_image(grid, 0, 0, &image))
            .unwrap();
        compositor.render_with(&mut Vec::new(), |_| {}).unwrap();
        assert!(compositor.images.contains(id));

        drop(image);
        let mut released = Vec::new();
        compositor.render_with(&mut released, |_| {}).unwrap();
        assert!(contains(&released, b"a=d,d=I,i=658188,q=2;"));
        assert!(!compositor.images.contains(id));
    }

    #[test]
    fn offscreen_images_beyond_the_budget_are_released_oldest_first() {
        let _lock = registry_test_lock();
        // A 2x1 screen keeps OFFSCREEN_IMAGE_SCREENS * 2 offscreen cells.
        let cells = (OFFSCREEN_IMAGE_SCREENS * 2) as u16;
        let older = kitty::register_image(0x010208, "QUJDRA==".into(), cells, 1).unwrap();
        let newer = kitty::register_image(0x010209, "QUJDRA==".into(), cells, 1).unwrap();
        let mut compositor = Compositor::new(2, 1);
        for image in [&older, &newer] {
            compositor
                .render_with(&mut Vec::new(), |grid| paint_image(grid, 0, 0, image))
                .unwrap();
        }
        assert!(compositor.images.contains(older.id));

        let mut cleared = Vec::new();
        compositor.render_with(&mut cleared, |_| {}).unwrap();
        assert!(contains(&cleared, b"a=d,d=I,i=66056,"));
        assert!(!compositor.images.contains(older.id));
        assert!(compositor.images.contains(newer.id));
    }

    #[test]
    fn kitty_image_moves_with_virtual_viewport_and_reuploads_on_redraw() {
        let _lock = registry_test_lock();
        let id = 0x010203;
        let image = kitty::register_image(id, "QUJDRA==".into(), 2, 2).unwrap();
        let style = Style::new().fg(crate::Color::Rgb { r: 1, g: 2, b: 3 });
        let mut compositor = Compositor::new(4, 2);
        let mut first = Vec::new();
        compositor
            .render_with(&mut first, |grid| {
                grid.as_mut_slice().set_image_symbol(
                    0,
                    1,
                    "\u{10eeee}\u{030d}\u{0305}",
                    style,
                    &image,
                );
            })
            .unwrap();
        assert!(first
            .windows(b"a=T,f=100,q=2,U=1,i=66051,c=2,r=2,m=0;QUJDRA==".len())
            .any(|window| window == b"a=T,f=100,q=2,U=1,i=66051,c=2,r=2,m=0;QUJDRA=="));

        let mut scrolled = Vec::new();
        compositor
            .render_with(&mut scrolled, |grid| {
                grid.as_mut_slice().set_image_symbol(
                    0,
                    0,
                    "\u{10eeee}\u{030d}\u{0305}",
                    style,
                    &image,
                );
            })
            .unwrap();
        assert!(!scrolled.windows(4).any(|window| window == b"a=T,"));
        assert_eq!(
            compositor.previous().cell(0, 0).symbol.as_str(),
            "\u{10eeee}\u{030d}\u{0305}"
        );
        assert_eq!(compositor.previous().cell(0, 1).symbol, ' ');

        compositor.force_redraw();
        let mut restored = Vec::new();
        compositor
            .render_with(&mut restored, |grid| {
                grid.as_mut_slice().set_image_symbol(
                    0,
                    0,
                    "\u{10eeee}\u{030d}\u{0305}",
                    style,
                    &image,
                );
            })
            .unwrap();
        assert!(restored.windows(4).any(|window| window == b"a=T,"));
    }

    #[test]
    fn staged_paint_and_flush_matches_render_with() {
        let _lock = registry_test_lock();
        let mut direct = Compositor::new(4, 2);
        let mut staged = Compositor::new(4, 2);
        let mut direct_out = Vec::new();
        let mut staged_out = Vec::new();

        direct
            .render_with(&mut direct_out, |grid| {
                grid.as_mut_slice().set(1, 0, 'x', Style::default());
                grid.as_mut_slice().set(3, 1, 'y', Style::default());
            })
            .unwrap();
        let mut frame = staged.begin_frame();
        frame.as_mut_slice().set(1, 0, 'x', Style::default());
        frame.as_mut_slice().set(3, 1, 'y', Style::default());
        staged.flush_frame(&mut staged_out, frame).unwrap();

        assert_eq!(staged_out, direct_out);
        assert_eq!(staged.previous().cell(1, 0).symbol, 'x');
        assert_eq!(staged.previous().cell(3, 1).symbol, 'y');
    }

    #[test]
    fn flush_restores_the_hidden_terminal_cursor_inside_the_synchronized_update() {
        let _lock = registry_test_lock();
        let mut compositor = Compositor::new(4, 2);
        let mut output = Vec::new();

        compositor
            .render_with(&mut output, |grid| {
                grid.as_mut_slice().set(0, 0, 'x', Style::default());
                grid.set_terminal_cursor_position(2, 1);
            })
            .unwrap();

        assert!(
            output.ends_with(b"\x1b[2;3H\x1b[?2026l"),
            "cursor must be restored before the frame is displayed: {output:?}"
        );
    }

    #[test]
    fn a_frame_that_changes_nothing_sends_nothing() {
        let _lock = registry_test_lock();
        let mut compositor = Compositor::new(4, 2);
        let mut frame = |cursor: (u16, u16)| {
            let mut output = Vec::new();
            compositor
                .render_with(&mut output, |grid| {
                    grid.as_mut_slice().set(0, 0, 'x', Style::default());
                    grid.set_terminal_cursor_position(cursor.0, cursor.1);
                })
                .unwrap();
            output
        };
        assert!(!frame((2, 1)).is_empty());
        assert_eq!(frame((2, 1)), b"");
        assert_eq!(frame((3, 1)), b"\x1b[?2026h\x1b[2;4H\x1b[?2026l");
    }

    /// Renders each frame of `rows` per line through a compositor into a
    /// terminal emulator; returns what each frame wrote and the final screen.
    fn present(frames: &[Vec<&str>]) -> (Vec<Vec<u8>>, Vec<String>) {
        let (width, height) = (12, frames[0].len() as u16);
        let mut compositor = Compositor::new(width, height);
        let size = |n: u16| std::num::NonZeroU16::new(n).unwrap();
        let mut terminal = vt100::Parser::new(size(height), size(width), 0);
        let mut writes = Vec::new();
        for rows in frames {
            let mut output = Vec::new();
            compositor
                .render_with(&mut output, |grid| {
                    for (y, text) in rows.iter().enumerate() {
                        grid.as_mut_slice()
                            .put_str(0, y as u16, text, Style::default());
                    }
                })
                .unwrap();
            terminal.process(&output);
            writes.push(output);
        }
        let screen = terminal
            .screen()
            .rows(0, width)
            .map(|row| row.trim_end().to_owned())
            .collect();
        (writes, screen)
    }

    #[test]
    fn text_moving_by_whole_rows_scrolls_and_draws_only_new_rows() {
        let _lock = registry_test_lock();
        let before = vec!["first", "second", "third", "fourth", "fifth", "> prompt"];
        // The last "fifth" is unchanged before the scroll, but the scroll clears it.
        let after = vec!["third", "fourth", "fifth", "sixth", "fifth", "> prompt"];
        let (writes, screen) = present(&[before, after.clone()]);
        assert_eq!(screen, after);
        let scrolled = String::from_utf8_lossy(&writes[1]);
        assert!(scrolled.contains("\x1b[1;5r\x1b[2S\x1b[r"), "{scrolled:?}");
        assert!(!scrolled.contains("third") && !scrolled.contains("prompt"));
    }

    #[test]
    fn text_that_changes_color_while_it_moves_scrolls() {
        let _lock = registry_test_lock();
        crossterm::style::force_color_output(true);
        let mut compositor = Compositor::new(12, 4);
        let mut frame = |lines: [&str; 4], faded: u16| {
            let mut output = Vec::new();
            compositor
                .render_with(&mut output, |grid| {
                    for (y, line) in lines.iter().enumerate() {
                        let y = y as u16;
                        let style = if y == faded {
                            Style::new().dim()
                        } else {
                            Style::default()
                        };
                        grid.as_mut_slice().put_str(0, y, line, style);
                    }
                })
                .unwrap();
            String::from_utf8(output).unwrap()
        };
        frame(["first line", "second line", "third line", "> prompt"], 2);
        let scrolled = frame(["second line", "third line", "fourth line", "> prompt"], 2);
        assert!(scrolled.contains("\x1b[1;3r\x1b[1S\x1b[r"), "{scrolled:?}");
        assert!(!scrolled.contains("second"), "{scrolled:?}");
        assert!(scrolled.contains("third line"), "{scrolled:?}");
    }

    #[test]
    fn text_moving_down_scrolls_back() {
        let _lock = registry_test_lock();
        let before = vec!["third", "fourth", "fifth", "sixth", "seventh", "> prompt"];
        let after = vec!["first", "second", "third", "fourth", "fifth", "> prompt"];
        let (writes, screen) = present(&[before, after.clone()]);
        assert_eq!(screen, after);
        assert!(String::from_utf8_lossy(&writes[1]).contains("\x1b[1;5r\x1b[2T\x1b[r"));
    }

    #[test]
    fn visible_image_scrolls_with_its_text() {
        let _lock = registry_test_lock();
        let image = kitty::register_image(0x01020a, "QUJDRA==".into(), 4, 1).unwrap();
        let row = kitty::placeholder_row(0, 4);
        let paint = |grid: &mut Grid, image_y: u16| {
            for y in 0..4 {
                let line = char::from(b'a' + (y + 4 - image_y) as u8);
                grid.as_mut_slice()
                    .put_str(4, y, &line.to_string().repeat(4), Style::default());
            }
            for (x, cell) in cell_width::graphemes(&row).enumerate() {
                grid.as_mut_slice().set_image_symbol(
                    x as u16,
                    image_y,
                    cell,
                    Style::default(),
                    &image,
                );
            }
        };
        let mut compositor = Compositor::new(8, 4);
        compositor
            .render_with(&mut Vec::new(), |grid| paint(grid, 3))
            .unwrap();
        let mut scrolled = Vec::new();
        compositor
            .render_with(&mut scrolled, |grid| paint(grid, 2))
            .unwrap();
        assert!(contains(&scrolled, b"\x1b[1S"));
        assert!(!contains(&scrolled, "\u{10eeee}".as_bytes()));
    }

    #[test]
    fn unrelated_rows_do_not_scroll() {
        let _lock = registry_test_lock();
        let before = vec!["alpha", "beta", "gamma", "delta"];
        let after = vec!["one", "two", "three", "four"];
        let (writes, screen) = present(&[before, after.clone()]);
        assert_eq!(screen, after);
        assert!(!String::from_utf8_lossy(&writes[1]).contains("r\x1b["));
    }

    #[test]
    fn scrolled_frames_show_what_a_full_redraw_shows() {
        let _lock = registry_test_lock();
        let (width, height) = (10u16, 8u16);
        let size = |n: u16| std::num::NonZeroU16::new(n).unwrap();
        let cells = |parser: &vt100::Parser| {
            let screen = parser.screen();
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (y, x)))
                .map(|(y, x)| {
                    let cell = screen.cell(y, x).unwrap();
                    // A scrolled-in cell is empty; a redrawn one holds a space.
                    let text = Some(cell.contents()).filter(|t| !t.is_empty());
                    (text.unwrap_or(" ").to_owned(), cell.bgcolor(), cell.bold())
                })
                .collect::<Vec<_>>()
        };
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut rows: Vec<u64> = (0..height as u64).collect();
        let mut compositor = Compositor::new(width, height);
        let mut terminal = vt100::Parser::new(size(height), size(width), 0);
        let mut scrolled = 0;
        for frame in 0..400 {
            let top = next(height as u64 - 1) as usize;
            let bottom = top + 1 + next((height as usize - top) as u64) as usize;
            let dy = 1 + next((bottom - top) as u64) as usize;
            match next(4) {
                0 => rows[top..bottom].rotate_left(dy.min(bottom - top)),
                1 => rows[top..bottom].rotate_right(dy.min(bottom - top)),
                _ => {}
            }
            rows[next(height as u64) as usize] = 100 + frame;
            let paint = |grid: &mut Grid| {
                for (y, row) in rows.iter().enumerate() {
                    let style = match row % 3 {
                        0 => Style::new().bg(crate::Color::AnsiValue(4)),
                        1 => Style::new().bold(),
                        _ => Style::default(),
                    };
                    grid.as_mut_slice().put_str(
                        0,
                        y as u16,
                        &format!("r{row} {}", row * 7919),
                        style,
                    );
                }
            };
            let mut output = Vec::new();
            compositor.render_with(&mut output, paint).unwrap();
            terminal.process(&output);
            scrolled += output.windows(3).any(|w| w == b"\x1b[r") as usize;
            let mut redraw = vt100::Parser::new(size(height), size(width), 0);
            let mut full = Vec::new();
            Compositor::new(width, height)
                .render_with(&mut full, paint)
                .unwrap();
            redraw.process(&full);
            assert_eq!(cells(&terminal), cells(&redraw), "frame {frame}");
        }
        assert!(scrolled > 50, "only {scrolled} frames scrolled");
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("injected flush failure"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected flush failure"))
        }
    }

    #[test]
    fn failed_flush_recycles_frame_and_forces_full_redraw() {
        let _lock = registry_test_lock();
        let mut compositor = Compositor::new(3, 1);
        let mut failed = compositor.begin_frame();
        failed.as_mut_slice().set(0, 0, 'x', Style::default());

        assert!(compositor.flush_frame(&mut FailingWriter, failed).is_err());
        assert!(compositor.force_redraw);
        assert_eq!(compositor.previous().cell(0, 0).symbol, ' ');

        let mut recovered = compositor.begin_frame();
        assert_eq!(recovered.width(), 3);
        assert_eq!(recovered.height(), 1);
        assert_eq!(recovered.cell(0, 0).symbol, ' ');
        recovered.as_mut_slice().set(1, 0, 'y', Style::default());
        compositor.flush_frame(&mut Vec::new(), recovered).unwrap();

        assert!(!compositor.force_redraw);
        assert_eq!(compositor.previous().cell(0, 0).symbol, ' ');
        assert_eq!(compositor.previous().cell(1, 0).symbol, 'y');
    }

    /// A base grid with a numbered line on every row, some with wide glyphs.
    fn base_grid(width: u16, height: u16, seed: u64) -> Grid {
        let mut grid = Grid::new(width, height);
        for y in 0..height {
            let wide = if (seed + u64::from(y)) % 3 == 0 {
                "界"
            } else {
                ""
            };
            let text = format!("b{seed}{wide} row{y}");
            grid.as_mut_slice().put_str(0, y, &text, Style::default());
        }
        grid
    }

    /// The screen the terminal shows after `bytes`, as text and bold per cell.
    fn screen_after(width: u16, height: u16, bytes: &[u8]) -> Vec<(String, bool)> {
        let size = |n: u16| std::num::NonZeroU16::new(n).unwrap();
        let mut terminal = vt100::Parser::new(size(height), size(width), 0);
        terminal.process(bytes);
        let screen = terminal.screen();
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (y, x)))
            .map(|(y, x)| {
                let cell = screen.cell(y, x).unwrap();
                let text = Some(cell.contents()).filter(|t| !t.is_empty());
                (text.unwrap_or(" ").to_owned(), cell.bold())
            })
            .collect()
    }

    #[test]
    fn presents_over_a_base_show_what_a_full_redraw_shows() {
        let _lock = registry_test_lock();
        let (width, height) = (12u16, 9u16);
        let mut seed = 11u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut compositor = Compositor::new(width, height);
        let mut output = Vec::new();
        let (mut base, mut base_id) = (base_grid(width, height, 0), 0);
        for frame in 0..300 {
            if next(8) == 0 {
                base_id += 1;
                base = base_grid(width, height, base_id);
            }
            let marks: Vec<(u16, u16, char)> = (0..next(4))
                .map(|_| {
                    (
                        next(u64::from(width)) as u16,
                        next(u64::from(height)) as u16,
                        if next(3) == 0 { '界' } else { '*' },
                    )
                })
                .collect();
            let paint = |grid: &mut Grid| {
                for &(x, y, mark) in &marks {
                    grid.as_mut_slice().set(x, y, mark, Style::new().bold());
                }
            };
            let mut present = compositor.begin_present(&base, base_id);
            paint(present.grid_mut());
            compositor
                .flush_present(&mut output, present, &base)
                .unwrap();

            let mut expected = base.clone();
            paint(&mut expected);
            let mut full = Vec::new();
            Compositor::new(width, height)
                .render_with(&mut full, |grid| grid.copy_from(&expected))
                .unwrap();
            assert_eq!(
                screen_after(width, height, &output),
                screen_after(width, height, &full),
                "frame {frame}"
            );
        }
    }

    #[test]
    fn present_over_the_same_base_writes_only_the_cells_drawn_over_it() {
        let _lock = registry_test_lock();
        let base = base_grid(12, 6, 0);
        let mut compositor = Compositor::new(12, 6);
        let mut present = |x: Option<u16>| {
            let mut frame = compositor.begin_present(&base, 7);
            if let Some(x) = x {
                frame
                    .grid_mut()
                    .as_mut_slice()
                    .set(x, 2, '*', Style::default());
            }
            let mut output = Vec::new();
            compositor.flush_present(&mut output, frame, &base).unwrap();
            String::from_utf8(output).unwrap()
        };
        assert!(
            present(Some(0)).contains("row5"),
            "the first present draws the base"
        );

        let moved = present(Some(4));
        assert_eq!(moved.matches('*').count(), 1);
        assert!(!moved.contains("row"), "{moved:?}");

        let unchanged = present(Some(4));
        assert!(!unchanged.contains('*'), "{unchanged:?}");
    }

    /// The screen a fresh terminal shows for `grid` drawn in full.
    fn full_screen(grid: &Grid) -> Vec<(String, bool)> {
        let mut full = Vec::new();
        Compositor::new(grid.width(), grid.height())
            .render_with(&mut full, |frame| frame.copy_from(grid))
            .unwrap();
        screen_after(grid.width(), grid.height(), &full)
    }

    /// `base` with a bold `*` at `(x, 0)`.
    fn marked(base: &Grid, x: u16) -> Grid {
        let mut grid = base.clone();
        grid.as_mut_slice().set(x, 0, '*', Style::new().bold());
        grid
    }

    fn present_mark(
        compositor: &mut Compositor,
        out: &mut impl Write,
        base: &Grid,
        x: u16,
    ) -> std::io::Result<()> {
        let mut frame = compositor.begin_present(base, 1);
        frame
            .grid_mut()
            .as_mut_slice()
            .set(x, 0, '*', Style::new().bold());
        compositor.flush_present(out, frame, base)
    }

    #[test]
    fn present_after_a_failed_write_redraws_in_full() {
        let _lock = registry_test_lock();
        let base = base_grid(12, 4, 0);
        let mut compositor = Compositor::new(12, 4);
        present_mark(&mut compositor, &mut Vec::new(), &base, 0).unwrap();
        present_mark(&mut compositor, &mut Vec::new(), &base, 2).unwrap();
        assert!(present_mark(&mut compositor, &mut FailingWriter, &base, 4).is_err());

        let mut retry = Vec::new();
        present_mark(&mut compositor, &mut retry, &base, 6).unwrap();
        assert_eq!(screen_after(12, 4, &retry), full_screen(&marked(&base, 6)));
    }

    #[test]
    fn present_whose_screen_changed_meanwhile_redraws_in_full() {
        let _lock = registry_test_lock();
        let base = base_grid(12, 4, 0);
        let mut compositor = Compositor::new(12, 4);
        let mut output = Vec::new();
        present_mark(&mut compositor, &mut output, &base, 0).unwrap();
        present_mark(&mut compositor, &mut output, &base, 2).unwrap();

        let mut stale = compositor.begin_present(&base, 1);
        stale
            .grid_mut()
            .as_mut_slice()
            .set(4, 0, '*', Style::new().bold());
        let other = base_grid(12, 4, 9);
        compositor
            .render_with(&mut output, |grid| grid.copy_from(&other))
            .unwrap();
        compositor.flush_present(&mut output, stale, &base).unwrap();
        assert_eq!(screen_after(12, 4, &output), full_screen(&marked(&base, 4)));
    }

    #[test]
    fn abandoned_present_leaves_the_next_frame_correct() {
        let _lock = registry_test_lock();
        let base = base_grid(12, 4, 0);
        let mut compositor = Compositor::new(12, 4);
        let mut output = Vec::new();
        present_mark(&mut compositor, &mut output, &base, 0).unwrap();
        present_mark(&mut compositor, &mut output, &base, 2).unwrap();

        drop(compositor.begin_present(&base, 1));
        present_mark(&mut compositor, &mut output, &base, 6).unwrap();
        assert_eq!(screen_after(12, 4, &output), full_screen(&marked(&base, 6)));
    }

    #[test]
    fn image_drawn_over_a_presented_base_is_uploaded_and_stays_resident() {
        let _lock = registry_test_lock();
        let id = 0x010205;
        let image = kitty::register_image(id, "QUJDRA==".into(), 2, 2).unwrap();
        let style = Style::new().fg(crate::Color::Rgb { r: 1, g: 2, b: 5 });
        let base = base_grid(12, 4, 0);
        let mut compositor = Compositor::new(12, 4);
        let mut output = Vec::new();
        present_mark(&mut compositor, &mut output, &base, 0).unwrap();
        present_mark(&mut compositor, &mut output, &base, 2).unwrap();

        let mut with_image = compositor.begin_present(&base, 1);
        with_image.grid_mut().as_mut_slice().set_image_symbol(
            0,
            2,
            "\u{10eeee}\u{030d}\u{0305}",
            style,
            &image,
        );
        let mut uploaded = Vec::new();
        compositor
            .flush_present(&mut uploaded, with_image, &base)
            .unwrap();
        assert!(uploaded.windows(4).any(|window| window == b"a=T,"));
        assert!(compositor.images.contains(id));

        let mut hidden = Vec::new();
        present_mark(&mut compositor, &mut hidden, &base, 6).unwrap();
        assert!(compositor.images.contains(id));
        output.extend_from_slice(&uploaded);
        output.extend_from_slice(&hidden);
        assert_eq!(screen_after(12, 4, &output), full_screen(&marked(&base, 6)));
    }
}
