//! The emulated screen.

use std::ops::Range;
use std::sync::mpsc;
use std::time::Instant;

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line as GridLine, Point};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as TermColor, CursorShape, NamedColor, Processor, Rgb};
use smelt_style::cell_width::graphemes;
use smelt_style::palette::{self, Layer};
use smelt_style::style::{Color, Style};
use smelt_term::grid::{display_width, GridSlice};
use smelt_term::kitty;

use crate::images::Images;
use crate::restore::{restore, Unfinished};
use crate::{Event, Outer, Size, Unit};

const HISTORY_ROWS: usize = 10_000;

/// Asks for the size of a cell in pixels.
const CELL_QUERY: &[u8] = b"\x1b[16t";

/// The size of a screen before it is first painted.
const UNSIZED: Size = Size {
    columns: 80,
    rows: 24,
};

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.rows.into()
    }

    fn columns(&self) -> usize {
        self.columns.into()
    }
}

struct Listener(mpsc::Sender<TermEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        // The receiver lives as long as the emulator.
        let _ = self.0.send(event);
    }
}

/// What a program did that the host does not know yet.
#[derive(Default)]
pub(crate) struct News {
    title: bool,
    /// The text copied last.
    copy: Option<String>,
    bell: bool,
}

impl News {
    pub(crate) fn is_empty(&self) -> bool {
        !self.title && self.copy.is_none() && !self.bell
    }

    pub(crate) fn take(&mut self) -> impl Iterator<Item = Event> {
        let Self { title, copy, bell } = std::mem::take(self);
        let title = title.then_some(Event::Title);
        let bell = bell.then_some(Event::Bell);
        title.into_iter().chain(copy.map(Event::Copy)).chain(bell)
    }
}

/// What a full-screen program says about the frame it drew last. smelt ends
/// each full one with `OSC 7635 ; frame ; <columns> ; <rows> BEL`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    /// It says nothing, as most programs.
    Untold,
    /// The screen has another size since.
    Outdated,
    For(Size),
}

impl Frame {
    /// The size in a sequence that tells one.
    fn read(sequence: &[u8]) -> Option<Self> {
        let sizes = sequence.strip_prefix(b"\x1b]7635;frame;")?;
        let sizes = std::str::from_utf8(sizes.strip_suffix(b"\x07")?).ok()?;
        let (columns, rows) = sizes.split_once(';')?;
        Some(Self::For(Size {
            columns: columns.parse().ok()?,
            rows: rows.parse().ok()?,
        }))
    }
}

pub(crate) struct Screen {
    term: Term<Listener>,
    parser: Processor,
    events: mpsc::Receiver<TermEvent>,
    title: String,
    /// The session that the program said it shows.
    session: Option<String>,
    images: Images,
    asked: Vec<Asked>,
    unfinished: Unfinished,
    frame: Frame,
}

/// What a program asked the terminal that the emulator does not answer.
enum Asked {
    /// Whether it shows images. The answer is for one that does.
    Images(String),
    CellSize,
}

/// The address in `OSC 7635 ; session ; <address> BEL`.
fn read_session(sequence: &[u8]) -> Option<String> {
    let address = sequence.strip_prefix(b"\x1b]7635;session;")?;
    let address = std::str::from_utf8(address.strip_suffix(b"\x07")?).ok()?;
    Some(address.to_owned())
}

impl Screen {
    pub(crate) fn new() -> Self {
        let (sender, events) = mpsc::channel();
        let config = Config {
            scrolling_history: HISTORY_ROWS,
            kitty_keyboard: true,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &UNSIZED, Listener(sender)),
            parser: Processor::new(),
            events,
            title: String::new(),
            session: None,
            images: Images::default(),
            asked: Vec::new(),
            unfinished: Unfinished::default(),
            frame: Frame::Untold,
        }
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub(crate) fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub(crate) fn resize(&mut self, size: Size) {
        self.term.resize(size);
        if self.frame != Frame::Untold {
            self.frame = Frame::Outdated;
        }
    }

    /// Whether what shows may be for the size of the screen. False only if the
    /// program says that it is not.
    pub(crate) fn fits(&self) -> bool {
        match self.frame {
            Frame::Untold => true,
            Frame::Outdated => false,
            Frame::For(size) => size == self.size(),
        }
    }

    pub(crate) fn receive(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
        self.unfinished.receive(bytes, |sequence| {
            if let Some(frame) = Frame::read(sequence) {
                self.frame = frame;
            } else if let Some(address) = read_session(sequence) {
                self.session = Some(address);
            } else if let Some(answer) = self.images.receive(sequence) {
                self.asked.push(Asked::Images(answer));
            } else if sequence == CELL_QUERY {
                self.asked.push(Asked::CellSize);
            }
        });
        // The program that follows may say nothing, and has its own images.
        if self.flush_at().is_none() && !self.mode().contains(TermMode::ALT_SCREEN) {
            if std::mem::replace(&mut self.frame, Frame::Untold) != Frame::Untold {
                self.session = None;
            }
            self.images.clear();
        }
    }

    /// The output that brings a new screen of the same size to this state. What
    /// the program writes from now on goes on from there.
    pub(crate) fn restore(&mut self) -> Vec<u8> {
        self.flush();
        let mut output = format!("\x1b]2;{}\x1b\\", self.title).into_bytes();
        output.extend(restore(&mut self.term).into_bytes());
        self.images.restore(&mut output);
        let drawn_for = match self.frame {
            Frame::Untold => None,
            // No screen has this size, so the frame is outdated there too.
            Frame::Outdated => Some((0, 0)),
            Frame::For(Size { columns, rows }) => Some((columns, rows)),
        };
        if let Some((columns, rows)) = drawn_for {
            output.extend(format!("\x1b]7635;frame;{columns};{rows}\x07").into_bytes());
        }
        if let Some(address) = &self.session {
            output.extend(format!("\x1b]7635;session;{address}\x07").into_bytes());
        }
        output.extend(self.unfinished.bytes());
        output
    }

    pub(crate) fn size(&self) -> Size {
        Size {
            columns: self.term.columns() as u16,
            rows: self.term.screen_lines() as u16,
        }
    }

    /// Show rows that are `rows` further up, or down if negative.
    pub(crate) fn scroll(&mut self, rows: i32) {
        self.term.scroll_display(Scroll::Delta(rows));
    }

    pub(crate) fn scroll_to_end(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// How many rows of the scrollback are below the ones shown.
    pub(crate) fn scrolled(&self) -> usize {
        self.term.grid().display_offset()
    }

    fn point(&self, column: u16, row: u16) -> Point {
        let grid = self.term.grid();
        let column = usize::from(column).min(grid.columns() - 1);
        let row = usize::from(row).min(grid.screen_lines() - 1);
        Point::new(
            GridLine(row as i32 - grid.display_offset() as i32),
            Column(column),
        )
    }

    pub(crate) fn select_from(&mut self, column: u16, row: u16, unit: Unit) {
        let unit = match unit {
            Unit::Cell => SelectionType::Simple,
            Unit::Word => SelectionType::Semantic,
            Unit::Line => SelectionType::Lines,
        };
        let point = self.point(column, row);
        self.term.selection = Some(Selection::new(unit, point, Direction::Left));
    }

    pub(crate) fn select_to(&mut self, column: u16, row: u16) {
        let point = self.point(column, row);
        if let Some(selection) = &mut self.term.selection {
            selection.update(point, Direction::Right);
        }
    }

    pub(crate) fn unselect(&mut self) {
        self.term.selection = None;
    }

    pub(crate) fn selected(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// When to call [`Self::flush`], while a synchronized update holds back
    /// output.
    pub(crate) fn flush_at(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    pub(crate) fn flush(&mut self) {
        if self.flush_at().is_some() {
            self.parser.stop_sync(&mut self.term);
        }
    }

    /// Add what the program did since the last call to `news`. Returns the
    /// replies to send it, on a terminal inside of `outer`.
    pub(crate) fn take_events(&mut self, news: &mut News, outer: Option<Outer>) -> Vec<u8> {
        let outer = || outer.unwrap_or_else(Outer::here);
        let mut replies = Vec::new();
        // Programs end such a question with one that every terminal answers.
        for asked in self.asked.drain(..) {
            let Some((width, height)) = outer().cell else {
                continue;
            };
            replies.extend(match asked {
                Asked::Images(answer) => answer.into_bytes(),
                Asked::CellSize => format!("\x1b[6;{height};{width}t").into_bytes(),
            });
        }
        while let Ok(event) = self.events.try_recv() {
            match event {
                TermEvent::PtyWrite(text) => replies.extend(text.into_bytes()),
                TermEvent::ColorRequest(index, reply) => {
                    let color = self.term.colors()[index];
                    let color = color.unwrap_or_else(|| terminal_color(index, outer()));
                    replies.extend(reply(color).into_bytes());
                }
                TermEvent::TextAreaSizeRequest(reply) => {
                    let (width, height) = outer().cell.unwrap_or_default();
                    let size = WindowSize {
                        num_lines: self.term.screen_lines() as u16,
                        num_cols: self.term.columns() as u16,
                        cell_width: width as u16,
                        cell_height: height as u16,
                    };
                    replies.extend(reply(size).into_bytes());
                }
                TermEvent::Title(title) => self.set_title(title, news),
                TermEvent::ResetTitle => self.set_title(String::new(), news),
                TermEvent::ClipboardStore(_, text) => news.copy = Some(text),
                TermEvent::Bell => news.bell = true,
                TermEvent::ClipboardLoad(..)
                | TermEvent::MouseCursorDirty
                | TermEvent::CursorBlinkingChange
                | TermEvent::Wakeup
                | TermEvent::Exit
                | TermEvent::ChildExit(_) => {}
            }
        }
        replies
    }

    fn set_title(&mut self, title: String, news: &mut News) {
        if self.title != title {
            self.title = title;
            news.title = true;
        }
    }

    pub(crate) fn paint(&self, slice: &mut GridSlice<'_>, base: Style, cursor: Option<Style>) {
        for row in 0..slice.height() {
            slice.fill_row(row, base);
        }
        let grid = self.term.grid();
        let rows = grid.screen_lines().min(slice.height().into());
        let columns = grid.columns().min(slice.width().into());
        let scrolled = grid.display_offset();
        let shows_images = kitty::cell_pixels().is_some();
        let selection = self.term.selection.as_ref();
        let selection = selection.and_then(|selection| selection.to_range(&self.term));
        for row in 0..rows {
            let line = GridLine(row as i32 - scrolled as i32);
            let cells = &grid[line];
            let cells = (0..columns).map(|column| &cells[Column(column)]);
            for_each_glyph(cells, |column, glyph, cell| {
                let mut style = cell_style(cell, self.term.colors(), base);
                let point = Point::new(line, Column(column));
                if selection.is_some_and(|selection| selection.contains(point)) {
                    style.reverse = !style.reverse;
                }
                let (x, y) = (column as u16, row as u16);
                match image_id(cell).map(|id| self.images.get(id)) {
                    Some(Some(image)) if shows_images => {
                        slice.set_image_symbol(x, y, glyph, style, image);
                    }
                    Some(_) => slice.set_symbol(x, y, " ", style),
                    None => slice.set_symbol(x, y, glyph, style),
                }
            });
        }
        if let (Some(style), Some(Point { line, column })) = (cursor, self.cursor()) {
            let (x, y) = (column.0, line.0 as usize + scrolled);
            if x < columns && y < rows {
                slice.restyle(x as u16, y as u16, style);
                slice.set_terminal_cursor_position(x as u16, y as u16);
            }
        }
    }

    /// The cell of the cursor, or `None` while the program hides it.
    fn cursor(&self) -> Option<Point> {
        let cursor = self.term.renderable_content().cursor;
        (cursor.shape != CursorShape::Hidden).then_some(cursor.point)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let grid = self.term.grid();
        let last_column = Column(grid.columns() - 1);
        let first = grid.topmost_line().0;
        let mut continues = false;
        let lines = (first..grid.screen_lines() as i32)
            .map(|line| {
                let cells = &grid[GridLine(line)];
                let wraps = cells[last_column].flags.contains(Flags::WRAPLINE);
                let cells = (0..=last_column.0).map(|column| &cells[Column(column)]);
                let mut line = styled_line(cells, wraps, self.term.colors());
                line.continues = std::mem::replace(&mut continues, wraps);
                line
            })
            .collect();
        let cursor = grid.cursor.point;
        Snapshot {
            lines,
            screen: (-first) as usize,
            cursor: ((cursor.line.0 - first) as usize, cursor.column.0 as u16),
        }
    }
}

/// The scrollback and the screen of a terminal as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// One line per row.
    pub lines: Vec<Line>,
    /// The first row of the screen, after the scrollback.
    pub screen: usize,
    /// The row and cell of the cursor.
    pub cursor: (usize, u16),
}

/// One row of a terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    /// Styles over cell ranges of `text`.
    pub spans: Vec<(Range<u16>, Style)>,
    /// The terminal wrapped the previous row onto this one.
    pub continues: bool,
}

impl Snapshot {
    /// The text without styles, with the rows the terminal wrapped joined.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for (row, line) in self.lines.iter().enumerate() {
            if row > 0 && !line.continues {
                text.push('\n');
            }
            text.push_str(&line.text);
        }
        text
    }

    /// Leave out blank rows at the end.
    pub(crate) fn trim(&mut self) {
        let blank = |line: &Line| line.text.is_empty();
        while self.lines.last().is_some_and(blank) {
            self.lines.pop();
        }
        let last = self.lines.len().saturating_sub(1);
        self.screen = self.screen.min(last);
        self.cursor.0 = self.cursor.0.min(last);
    }
}

/// The text of one row, without the blank cells at its end unless the row
/// `wraps` onto the next one.
fn styled_line<'a>(cells: impl Iterator<Item = &'a Cell>, wraps: bool, colors: &Colors) -> Line {
    let mut line = Line::default();
    // Cells and bytes up to the last one that shows.
    let (mut shown_cells, mut shown_bytes) = (0, 0);
    for_each_glyph(cells, |column, glyph, cell| {
        let (start, end) = (column as u16, column as u16 + display_width(glyph));
        let style = cell_style(cell, colors, Style::default());
        let glyph = image_id(cell).map_or(glyph, |_| " ");
        line.text.push_str(glyph);
        if style != Style::default() {
            match line.spans.last_mut() {
                Some((range, last)) if range.end == start && *last == style => range.end = end,
                _ => line.spans.push((start..end, style)),
            }
        }
        if wraps || glyph != " " || style.bg.is_some() || style.reverse || style.underline {
            (shown_cells, shown_bytes) = (end, line.text.len());
        }
    });
    line.text.truncate(shown_bytes);
    line.spans.retain_mut(|(range, _)| {
        range.end = range.end.min(shown_cells);
        range.start < range.end
    });
    line
}

/// Call `each` with every glyph of a row, the column it starts at and its
/// cell. The glyphs fill the columns of the row exactly, but for the gap a
/// wide glyph leaves at the end of a row it does not fit on.
///
/// The terminal gives each character of a sequence such as a family emoji
/// cells of its own, while others draw the sequence as one glyph. Such cells
/// become that glyph and blanks, or it would shift the rest of the row.
fn for_each_glyph<'a>(
    cells: impl Iterator<Item = &'a Cell>,
    mut each: impl FnMut(usize, &str, &'a Cell),
) {
    let spacers = Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
    let mut cells = cells
        .enumerate()
        .filter(|(_, cell)| !cell.flags.intersects(spacers))
        .peekable();
    let mut glyph = String::new();
    while let Some((start, cell)) = cells.next() {
        if cell.flags.contains(Flags::HIDDEN) || cell.c.is_control() {
            each(start, " ", cell);
            continue;
        }
        if cell.c.is_ascii() && cell.zerowidth().is_none_or(<[char]>::is_empty) {
            each(start, cell.c.encode_utf8(&mut [0; 4]), cell);
            continue;
        }
        glyph.clear();
        push_cell(cell, &mut glyph);
        if cell.c == kitty::PLACEHOLDER {
            each(start, &glyph, cell);
            continue;
        }
        let mut end = start + cell_width(cell);
        while let Some((column, next)) = cells.peek().filter(|(_, next)| !next.c.is_ascii()) {
            let own = glyph.len();
            push_cell(next, &mut glyph);
            if graphemes(&glyph).count() > 1 {
                glyph.truncate(own);
                break;
            }
            end = column + cell_width(next);
            cells.next();
        }
        if usize::from(display_width(&glyph)) > end - start {
            glyph.clear();
            glyph.push(cell.c);
        }
        let mut column = start;
        if usize::from(display_width(&glyph)) <= end - start {
            each(column, &glyph, cell);
            column += usize::from(display_width(&glyph));
        }
        for column in column..end {
            each(column, " ", cell);
        }
    }
}

fn push_cell(cell: &Cell, out: &mut String) {
    out.push(cell.c);
    out.extend(cell.zerowidth().into_iter().flatten());
}

/// The ID of the image that the cell shows a part of.
fn image_id(cell: &Cell) -> Option<u32> {
    match cell.fg {
        TermColor::Spec(Rgb { r, g, b }) if cell.c == kitty::PLACEHOLDER => {
            Some(u32::from_be_bytes([0, r, g, b]))
        }
        _ => None,
    }
}

fn cell_width(cell: &Cell) -> usize {
    if cell.flags.contains(Flags::WIDE_CHAR) {
        2
    } else {
        1
    }
}

fn cell_style(cell: &Cell, colors: &Colors, base: Style) -> Style {
    let flags = cell.flags;
    Style {
        fg: color(cell.fg, colors, base.fg),
        bg: color(cell.bg, colors, base.bg),
        bold: base.bold || flags.contains(Flags::BOLD),
        dim: base.dim || flags.contains(Flags::DIM),
        italic: base.italic || flags.contains(Flags::ITALIC),
        underline: base.underline || flags.intersects(Flags::ALL_UNDERLINES),
        crossedout: base.crossedout || flags.contains(Flags::STRIKEOUT),
        reverse: base.reverse != flags.contains(Flags::INVERSE),
    }
}

/// `default` stands for the default text and background colors, unless the
/// program changed them.
fn color(color: TermColor, colors: &Colors, default: Option<Color>) -> Option<Color> {
    let index = match color {
        TermColor::Spec(Rgb { r, g, b }) => return Some(Color::Rgb { r, g, b }),
        TermColor::Indexed(index) => usize::from(index),
        TermColor::Named(name) => name as usize,
    };
    if let Some(Rgb { r, g, b }) = colors[index] {
        return Some(Color::Rgb { r, g, b });
    }
    match u8::try_from(index) {
        Ok(index) => Some(palette::ansi_color(index)),
        Err(_) => default,
    }
}

/// The color that `outer` shows for `index`.
fn terminal_color(index: usize, outer: Outer) -> Rgb {
    let color = u8::try_from(index).ok().map(palette::ansi_color);
    let layer = if index == NamedColor::Background as usize {
        Layer::Bg
    } else {
        Layer::Fg
    };
    let (r, g, b) = outer.palette.rgb(color, layer);
    Rgb { r, g, b }
}
