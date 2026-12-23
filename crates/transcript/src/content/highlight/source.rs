//! Random-access syntax colours for one source, shared by every renderer.
//!
//! A request parses from a nearby sync point instead of the source start: an
//! unindented line up to `LOOKBACK_LINES` above it, where a fresh parse almost
//! always matches a full one. The parsed window then grows forward, so
//! scrolling continues the same parse. Caches hold scopes, not colours, so a
//! theme change recolours without parsing again.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;

use syntect::highlighting::Highlighter;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference};

use super::{syntax_theme, InlineSyntaxSpan, SYNTAX_SET};
use crate::style::Color;

const CHECKPOINT_LINES: usize = 128;
// A handful of wide lines can already consume a frame's reveal budget.
const CANCEL_CHECK_LINES: usize = 4;
/// Longer lines show as plain text, bounding parse cost on minified files.
pub(crate) const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;
const LOOKBACK_LINES: usize = 2048;
const MAX_LOOKBACK_BYTES: usize = 128 * 1024;
// Without an unindented line, a window starts this far past the lookback.
const SYNC_LINES: usize = 1024;
/// How far `Lookback::Nearby` seeks an unindented line.
const NEARBY_LINES: usize = 64;
/// Parse at most this many lines to find where an edit stops mattering.
const MAX_EDIT_LINES: usize = 4 * CHECKPOINT_LINES;
// Windows keep at most this many lines; older ones are dropped from the front.
const MAX_WINDOW_LINES: usize = 16 * 1024;

/// Lines of one source. `None` marks a line that is not highlighted and
/// restarts parsing, such as an elided gap or an oversized line.
pub(crate) trait LineSource {
    fn line_count(&self) -> usize;
    fn line(&self, index: usize) -> Option<Cow<'_, str>>;
}

impl LineSource for [&str] {
    fn line_count(&self) -> usize {
        self.len()
    }

    fn line(&self, index: usize) -> Option<Cow<'_, str>> {
        self.get(index).map(|line| Cow::Borrowed(*line))
    }
}

impl LineSource for [String] {
    fn line_count(&self) -> usize {
        self.len()
    }

    fn line(&self, index: usize) -> Option<Cow<'_, str>> {
        self.get(index)
            .filter(|line| line.len() <= MAX_HIGHLIGHT_LINE_BYTES)
            .map(|line| Cow::Borrowed(line.as_str()))
    }
}

/// The syntect syntax of one language.
#[derive(Clone, Copy)]
pub(crate) struct Syntax(&'static SyntaxReference);

impl Syntax {
    /// A file extension such as `rs`; unknown extensions are plain text.
    pub(crate) fn for_ext(ext: &str) -> Self {
        Self(
            SYNTAX_SET
                .find_syntax_by_extension(ext)
                .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text()),
        )
    }

    /// A markdown fence or language token such as `rust` or `bash`.
    pub(crate) fn for_lang(lang: &str) -> Self {
        Self(
            SYNTAX_SET
                .find_syntax_by_extension(super::lang_to_ext(lang))
                .or_else(|| SYNTAX_SET.find_syntax_by_name(lang))
                .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text()),
        )
    }

    /// A file path, by its full name (`Makefile`) or its extension.
    pub(crate) fn for_path(path: &str) -> Self {
        let path = std::path::Path::new(path);
        Self(
            [path.file_name(), path.extension()]
                .into_iter()
                .flatten()
                .filter_map(|name| SYNTAX_SET.find_syntax_by_extension(name.to_str()?))
                .next()
                .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text()),
        )
    }

    pub(crate) fn is_plain(self) -> bool {
        std::ptr::eq(self.0, SYNTAX_SET.find_syntax_plain_text())
    }
}

/// Stateful, theme-independent tokenization of one source, line by line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyntaxParser {
    parse: ParseState,
    scopes: ScopeStack,
}

impl SyntaxParser {
    pub(crate) fn new(syntax: Syntax) -> Self {
        Self {
            parse: ParseState::new(syntax.0),
            scopes: ScopeStack::new(),
        }
    }

    /// `line` includes its newline. Emitted ranges are byte offsets in it.
    pub(crate) fn line(&mut self, line: &str, mut emit: impl FnMut(Range<usize>, &[Scope])) {
        let mut start = 0;
        if let Ok(ops) = self.parse.parse_line(line, &SYNTAX_SET) {
            for (end, op) in ops {
                if start < end {
                    emit(start..end, self.scopes.as_slice());
                }
                let _ = self.scopes.apply(&op);
                start = end;
            }
        }
        if start < line.len() {
            emit(start..line.len(), self.scopes.as_slice());
        }
    }
}

/// Runs of one line: `(end byte, scope stack id)`, covering the line.
pub(crate) type LineRuns = Vec<(usize, usize)>;

/// How far above a request its parse starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookback {
    /// Far enough to almost always match a parse of the whole source.
    Full,
    /// The closest unindented line. Several times cheaper, but wrong inside a
    /// construct that starts further up.
    Nearby,
}

/// A contiguous parsed range of lines and the parser state after it.
struct Window {
    start: usize,
    lookback: Lookback,
    lines: Vec<LineRuns>,
    parser: SyntaxParser,
    /// Sparse parser states plus the rows likely to change next.
    checkpoints: Vec<(usize, SyntaxParser)>,
}

impl Window {
    fn new(syntax: Syntax, start: usize, lookback: Lookback) -> Self {
        Self {
            start,
            lookback,
            lines: Vec::new(),
            parser: SyntaxParser::new(syntax),
            checkpoints: Vec::new(),
        }
    }

    fn end(&self) -> usize {
        self.start + self.lines.len()
    }

    /// Forgets lines from `line` on, resuming from the parser state before
    /// `line` when the window kept it, else from the last checkpoint.
    fn truncate(&mut self, syntax: Syntax, line: usize) {
        if line >= self.end() {
            return;
        }
        let kept = self.checkpoints.partition_point(|(at, _)| *at <= line);
        self.checkpoints.truncate(kept);
        match self.checkpoints.pop() {
            Some((at, parser)) => {
                self.lines.truncate(at - self.start);
                self.parser = parser;
            }
            None => *self = Self::new(syntax, self.start, self.lookback),
        }
    }

    /// Drops lines before `line` to bound memory.
    fn trim_front(&mut self, line: usize) {
        let drop = line.saturating_sub(self.start).min(self.lines.len());
        self.lines.drain(..drop);
        self.start += drop;
        self.checkpoints.retain(|(at, _)| *at >= self.start);
    }
}

#[derive(Default)]
struct Cache {
    /// Line count and last line length the window was parsed from.
    key: (usize, usize),
    window: Option<Window>,
    stacks: Vec<Vec<Scope>>,
    ids: HashMap<Vec<Scope>, usize>,
    colors: StackColors,
}

impl Cache {
    /// Streaming sources can only change their last row or append to it.
    fn track_tail(&mut self, syntax: Syntax, source: &(impl LineSource + ?Sized)) -> Range<usize> {
        let count = source.line_count();
        let last = count.saturating_sub(1);
        if count == 0 {
            self.window = None;
            self.key = (0, 0);
            return 0..0;
        }
        let key = (count, source.line(last).map_or(0, |line| line.len()));
        if self.key != key {
            if count < self.key.0 {
                self.window = None;
            } else if let Some(window) = &mut self.window {
                window.truncate(syntax, self.key.0.saturating_sub(1));
            }
            self.key = key;
        }
        last..count
    }

    /// Follows an edit that replaced the lines `old` with `new` lines, which
    /// `source` already holds. Lines below it keep their runs once the parser
    /// is back in the state it had there before.
    fn edit(
        &mut self,
        syntax: Syntax,
        source: &(impl LineSource + ?Sized),
        old: Range<usize>,
        new: usize,
    ) {
        let Some(window) = &mut self.window else {
            return;
        };
        let moved = |line: usize| line - old.len() + new;
        if old.start >= window.end() {
            return;
        }
        if old.end <= window.start {
            // The window started afresh, so it does not depend on lines above.
            window.start = moved(window.start);
            for (at, _) in &mut window.checkpoints {
                *at = moved(*at);
            }
            return;
        }
        let first = window
            .checkpoints
            .partition_point(|(at, _)| *at <= old.start);
        if old.start < window.start || first == 0 {
            self.window = None;
            return;
        }
        let first = first - 1;
        let from = window.checkpoints[first].0;
        let next = window.checkpoints.partition_point(|(at, _)| *at < old.end);
        let to = window
            .checkpoints
            .get(next)
            .map_or(window.end(), |(at, _)| *at);
        if to < old.end || moved(to) - from > MAX_EDIT_LINES {
            window.truncate(syntax, old.start);
            return;
        }
        let mut parser = window.checkpoints[first].1.clone();
        let mut runs = Vec::new();
        let mut checkpoints = Vec::new();
        let mut text = String::new();
        for line in from..moved(to) {
            checkpoints.push((line, parser.clone()));
            runs.push(parse_line(
                syntax,
                &mut parser,
                source.line(line),
                &mut self.stacks,
                &mut self.ids,
                &mut text,
            ));
        }
        let before = window
            .checkpoints
            .get(next)
            .map_or(&window.parser, |(_, parser)| parser);
        let rows = from - window.start..to - window.start;
        if parser == *before {
            for (at, _) in &mut window.checkpoints[next..] {
                *at = moved(*at);
            }
            window.checkpoints.splice(first..next, checkpoints);
            window.lines.splice(rows, runs);
        } else {
            window.checkpoints.truncate(first);
            window.checkpoints.append(&mut checkpoints);
            window.lines.truncate(rows.start);
            window.lines.append(&mut runs);
            window.parser = parser;
        }
    }
}

/// The foreground of each cached stack, by id, in one syntax theme. Painting
/// reads colours from here instead of resolving the stacks of every request.
#[derive(Default)]
struct StackColors {
    theme: Option<&'static syntect::highlighting::Theme>,
    by_id: Vec<Color>,
}

impl StackColors {
    /// Covers every stack in `stacks` in the syntax theme of `theme`.
    fn sync(&mut self, stacks: &[Vec<Scope>], theme: &crate::theme::Theme) {
        let syntax_theme = syntax_theme(theme);
        if !self
            .theme
            .is_some_and(|current| std::ptr::eq(current, syntax_theme))
        {
            self.theme = Some(syntax_theme);
            self.by_id.clear();
        }
        if self.by_id.len() < stacks.len() {
            let missing = stack_colors(&stacks[self.by_id.len()..], theme);
            self.by_id.extend(missing);
        }
    }
}

/// Syntax colours for random line ranges of one source. Keep one per source
/// so later requests reuse its parse; content may only grow at its end. The
/// syntect parser state is not `Send`, so a highlighter stays on its thread.
pub(crate) struct SourceHighlighter {
    syntax: Syntax,
    cache: RefCell<Cache>,
}

impl std::fmt::Debug for SourceHighlighter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourceHighlighter")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
thread_local! {
    /// Source lines parsed on this thread, so tests can observe cache reuse.
    pub(crate) static PARSED_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SourceHighlighter {
    pub(crate) fn new(syntax: Syntax) -> Self {
        Self {
            syntax,
            cache: RefCell::default(),
        }
    }

    /// Can resume a full parse here without seeking or skipping any lines.
    pub(crate) fn covers(&self, row: usize) -> bool {
        self.is_full()
            && self
                .cache
                .borrow()
                .window
                .as_ref()
                .is_some_and(|w| w.start <= row && row <= w.end())
    }

    /// Whether the last request got the scopes of a full parse.
    pub(crate) fn is_full(&self) -> bool {
        let cache = self.cache.borrow();
        cache
            .window
            .as_ref()
            .is_none_or(|window| window.lookback == Lookback::Full)
    }

    /// Theme-independent bytes retained by the parse cache.
    pub(crate) fn retained_bytes(&self) -> usize {
        let cache = self.cache.borrow();
        let stacks: usize = cache
            .stacks
            .iter()
            .map(|stack| 2 * stack.capacity() * std::mem::size_of::<Scope>())
            .sum();
        stacks
            + cache.window.as_ref().map_or(0, |window| {
                window.checkpoints.capacity() * std::mem::size_of::<(usize, SyntaxParser)>()
                    + window
                        .lines
                        .iter()
                        .map(|runs| runs.capacity() * std::mem::size_of::<(usize, usize)>())
                        .sum::<usize>()
            })
    }

    /// Coloured byte spans of each line in `range`, relative to the line.
    /// Lines that `source` does not highlight come back empty.
    pub(crate) fn spans(
        &self,
        source: &(impl LineSource + ?Sized),
        range: Range<usize>,
        theme: &crate::theme::Theme,
    ) -> Vec<Vec<InlineSyntaxSpan>> {
        let range = range.start.min(source.line_count())..range.end.min(source.line_count());
        if range.is_empty() || self.syntax.is_plain() {
            return self
                .scopes(source, range, &mut || false)
                .unwrap_or_default()
                .spans(theme);
        }
        let lines = self.prepare(source, range.clone(), theme);
        range.map(|index| lines.spans(index).collect()).collect()
    }

    /// Prepare a visible range once, then paint directly from the parsed runs.
    pub(super) fn prepare(
        &self,
        source: &(impl LineSource + ?Sized),
        range: Range<usize>,
        theme: &crate::theme::Theme,
    ) -> PreparedLines<'_> {
        let tail = self.cache.borrow_mut().track_tail(self.syntax, source);
        if !self.syntax.is_plain() && !range.is_empty() {
            let mut cache = self.cache.borrow_mut();
            self.parse(&mut cache, source, range, tail, Lookback::Full, |_| false);
            let Cache { stacks, colors, .. } = &mut *cache;
            colors.sync(stacks, theme);
        }
        PreparedLines(self.cache.borrow())
    }

    /// Scopes of each line in `range`, or `None` if `cancel` stopped the
    /// parse. Progress made before a cancel is kept for the next request.
    pub(crate) fn scopes(
        &self,
        source: &(impl LineSource + ?Sized),
        range: Range<usize>,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Option<ScopedLines> {
        let tail = self.cache.borrow_mut().track_tail(self.syntax, source);
        self.scopes_with_checkpoints(source, range, tail, Lookback::Full, cancel)
    }

    /// Follow an edit that replaced the lines `old` with `new` lines, which
    /// `source` already holds.
    pub(crate) fn edit(
        &mut self,
        source: &(impl LineSource + ?Sized),
        old: Range<usize>,
        new: usize,
    ) {
        self.cache.get_mut().edit(self.syntax, source, old, new);
    }

    pub(crate) fn scopes_with_checkpoints(
        &self,
        source: &(impl LineSource + ?Sized),
        range: Range<usize>,
        checkpoints: Range<usize>,
        lookback: Lookback,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Option<ScopedLines> {
        let range = range.start.min(source.line_count())..range.end.min(source.line_count());
        if range.is_empty() {
            return Some(ScopedLines::default());
        }
        if self.syntax.is_plain() {
            return Some(ScopedLines {
                lines: range
                    .map(|index| {
                        source
                            .line(index)
                            .filter(|line| !line.is_empty())
                            .map_or_else(Vec::new, |line| vec![(line.len(), 0)])
                    })
                    .collect(),
                stacks: vec![vec![plain_scope()]],
            });
        }
        let mut cache = self.cache.borrow_mut();
        let mut cancel = |parsed: usize| parsed.is_multiple_of(CANCEL_CHECK_LINES) && cancel();
        if !self.parse(
            &mut cache,
            source,
            range.clone(),
            checkpoints,
            lookback,
            &mut cancel,
        ) {
            return None;
        }
        // Renumber the cached stacks so the result holds only those it uses.
        let mut ids = vec![None; cache.stacks.len()];
        let mut stacks = Vec::new();
        let window = cache.window.as_ref().unwrap();
        let lines = window.lines[range.start - window.start..range.end - window.start]
            .iter()
            .map(|runs| {
                runs.iter()
                    .map(|&(end, id)| {
                        let id = *ids[id].get_or_insert_with(|| {
                            stacks.push(cache.stacks[id].clone());
                            stacks.len() - 1
                        });
                        (end, id)
                    })
                    .collect()
            })
            .collect();
        Some(ScopedLines { lines, stacks })
    }

    /// Makes the window cover `range`, continuing the current parse when the
    /// request is within reach of it. Returns `false` if `cancel` stopped it.
    fn parse(
        &self,
        cache: &mut Cache,
        source: &(impl LineSource + ?Sized),
        range: Range<usize>,
        checkpoints: Range<usize>,
        lookback: Lookback,
        mut cancel: impl FnMut(usize) -> bool,
    ) -> bool {
        // A request that starts inside the window continues its parse. Only a
        // request past its end needs the sync point, which costs a scan.
        let start = std::cell::LazyCell::new(|| full_sync_start(source, range.start));
        let reusable = cache.window.as_ref().is_some_and(|window| {
            (window.lookback == Lookback::Full || lookback == Lookback::Nearby)
                && window.start <= range.start
                && (range.start <= window.end() || *start <= window.end())
        });
        if !reusable {
            let nearby = sync_start(source, range.start, 0, NEARBY_LINES);
            // A start this close to the full one saves next to nothing.
            let window = if lookback == Lookback::Nearby
                && nearby.saturating_sub(*start) >= 2 * CHECKPOINT_LINES
            {
                Window::new(self.syntax, nearby, Lookback::Nearby)
            } else {
                Window::new(self.syntax, *start, Lookback::Full)
            };
            cache.window = Some(window);
        }
        let Cache {
            window,
            stacks,
            ids,
            ..
        } = cache;
        let window = window.as_mut().unwrap();
        let mut last = None;
        window.checkpoints.retain(|(row, _)| {
            let keep = checkpoints.contains(row)
                || last.is_none_or(|last| row - last >= CHECKPOINT_LINES / 2);
            if keep {
                last = Some(*row);
            }
            keep
        });
        let parsed_from = window.end();
        let mut text = String::new();
        while window.end() < range.end {
            let index = window.end();
            if cancel(index - parsed_from) {
                record_parsed_lines(window.end() - parsed_from);
                return false;
            }
            let due = window
                .checkpoints
                .last()
                .is_none_or(|(last, _)| index - last >= CHECKPOINT_LINES);
            if due || checkpoints.contains(&index) {
                window.checkpoints.push((index, window.parser.clone()));
            }
            window.lines.push(parse_line(
                self.syntax,
                &mut window.parser,
                source.line(index),
                stacks,
                ids,
                &mut text,
            ));
        }
        record_parsed_lines(window.end() - parsed_from);
        if window.lines.len() > MAX_WINDOW_LINES {
            window.trim_front(range.start.min(window.end() - MAX_WINDOW_LINES));
        }
        true
    }
}

fn record_parsed_lines(lines: usize) {
    if lines > 0 {
        smelt_perf::perf::record_value("highlight:parsed_lines", lines as u64);
    }
}

/// Where a parse of `line` starts so that it almost always matches a full one.
fn full_sync_start(source: &(impl LineSource + ?Sized), line: usize) -> usize {
    sync_start(source, line, LOOKBACK_LINES, SYNC_LINES)
}

/// Seek an unindented line at least `lookback` lines above `line`, and at most
/// `reach` more. Bound both rows and bytes: a short file with very wide lines
/// can still cost megabytes to reparse.
fn sync_start(
    source: &(impl LineSource + ?Sized),
    line: usize,
    lookback: usize,
    reach: usize,
) -> usize {
    let mut bytes = 0;
    let mut start = line;
    while start > 0 && line - start < lookback + reach {
        let Some(text) = source.line(start - 1) else {
            break;
        };
        bytes += text.len() + 1;
        if bytes > MAX_LOOKBACK_BYTES {
            break;
        }
        start -= 1;
        if line - start >= lookback && text.starts_with(|c: char| !c.is_whitespace()) {
            break;
        }
    }
    start
}

fn parse_line(
    syntax: Syntax,
    parser: &mut SyntaxParser,
    line: Option<Cow<'_, str>>,
    stacks: &mut Vec<Vec<Scope>>,
    ids: &mut HashMap<Vec<Scope>, usize>,
    text: &mut String,
) -> LineRuns {
    let Some(line) = line else {
        *parser = SyntaxParser::new(syntax);
        return LineRuns::new();
    };
    text.clear();
    text.push_str(&line);
    text.push('\n');
    #[cfg(test)]
    PARSED_LINES.with(|count| count.set(count.get() + 1));
    let mut runs = LineRuns::new();
    parser.line(text, |bytes, stack| {
        let end = bytes.end.min(line.len());
        if bytes.start >= end {
            return;
        }
        let id = match ids.get(stack) {
            Some(id) => *id,
            None => {
                stacks.push(stack.to_vec());
                ids.insert(stack.to_vec(), stacks.len() - 1);
                stacks.len() - 1
            }
        };
        match runs.last_mut() {
            Some(last) if last.1 == id => last.0 = end,
            _ => runs.push((end, id)),
        }
    });
    runs
}

/// Theme-independent syntax of some lines: per line, `(end byte, stack id)`
/// runs covering it, where ids index `stacks`. Lines that are not highlighted
/// have no runs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScopedLines {
    pub(crate) lines: Vec<LineRuns>,
    pub(crate) stacks: Vec<Vec<Scope>>,
}

impl ScopedLines {
    /// Coloured byte spans of each line in the active syntax theme.
    pub(crate) fn spans(&self, theme: &crate::theme::Theme) -> Vec<Vec<InlineSyntaxSpan>> {
        let colors = stack_colors(&self.stacks, theme);
        self.lines
            .iter()
            .map(|runs| colored_spans(runs, &colors).collect())
            .collect()
    }
}

pub(super) struct PreparedLines<'a>(std::cell::Ref<'a, Cache>);

impl PreparedLines<'_> {
    /// Plain sources have no window. The renderer supplies their foreground.
    pub(super) fn spans(&self, index: usize) -> impl Iterator<Item = InlineSyntaxSpan> + '_ {
        let runs = self.0.window.as_ref().map_or(&[][..], |window| {
            window.lines[index - window.start].as_slice()
        });
        colored_spans(runs, &self.0.colors.by_id)
    }
}

/// Runs cover the line contiguously. Merge adjacent stacks of the same colour.
fn colored_spans<'a>(
    runs: &'a [(usize, usize)],
    colors: &'a [Color],
) -> impl Iterator<Item = InlineSyntaxSpan> + 'a {
    let mut runs = runs.iter().copied().peekable();
    let mut start = 0;
    std::iter::from_fn(move || {
        let (mut end, id) = runs.next()?;
        let foreground = colors[id];
        while let Some((next, _)) = runs.next_if(|&(_, id)| colors[id] == foreground) {
            end = next;
        }
        let byte_start = std::mem::replace(&mut start, end);
        Some(InlineSyntaxSpan {
            byte_start,
            byte_end: end,
            foreground,
        })
    })
}

/// Foregrounds of one syntax theme, resolved once per scope stack. Building
/// a syntect highlighter and matching a stack against every theme rule costs
/// far more than tokenizing the line, and sources repeat a few hundred stacks.
struct Palette {
    theme: &'static syntect::highlighting::Theme,
    highlighter: Highlighter<'static>,
    colors: HashMap<Vec<Scope>, Color>,
}

impl Palette {
    /// Distinct stacks kept before starting over; far above what real sources
    /// produce, so it only bounds adversarial input.
    const MAX_STACKS: usize = 1 << 14;

    fn new(theme: &'static syntect::highlighting::Theme) -> Self {
        Self {
            theme,
            highlighter: Highlighter::new(theme),
            colors: HashMap::new(),
        }
    }

    fn color(&mut self, stack: &[Scope]) -> Color {
        if let Some(color) = self.colors.get(stack) {
            return *color;
        }
        if self.colors.len() >= Self::MAX_STACKS {
            self.colors.clear();
        }
        let color = syntax_color(self.highlighter.style_for_stack(stack).foreground);
        self.colors.insert(stack.to_vec(), color);
        color
    }
}

thread_local! {
    /// The palette of the syntax theme this thread last painted with.
    static PALETTE: RefCell<Option<Palette>> = const { RefCell::new(None) };
}

fn with_palette<T>(theme: &crate::theme::Theme, paint: impl FnOnce(&mut Palette) -> T) -> T {
    let syntax_theme = syntax_theme(theme);
    PALETTE.with_borrow_mut(|palette| {
        let palette = match palette {
            Some(palette) if std::ptr::eq(palette.theme, syntax_theme) => palette,
            _ => palette.insert(Palette::new(syntax_theme)),
        };
        paint(palette)
    })
}

/// The foreground of each scope stack in the active syntax theme.
pub(crate) fn stack_colors(stacks: &[Vec<Scope>], theme: &crate::theme::Theme) -> Vec<Color> {
    with_palette(theme, |palette| {
        stacks.iter().map(|stack| palette.color(stack)).collect()
    })
}

/// A syntax theme colour as a terminal colour. Themes made for terminals
/// (bat's `ansi` and `base16`) encode palette colours in the alpha channel:
/// 0 is the palette index in red, 1 the terminal's default.
pub(crate) fn syntax_color(c: syntect::highlighting::Color) -> Color {
    match c.a {
        0 => Color::AnsiValue(c.r),
        1 => Color::Reset,
        _ => Color::Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        },
    }
}

/// Colours a single line with no surrounding source.
pub(crate) fn line_spans(
    syntax: Syntax,
    line: &str,
    theme: &crate::theme::Theme,
) -> Vec<InlineSyntaxSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    if syntax.is_plain() {
        return vec![InlineSyntaxSpan {
            byte_start: 0,
            byte_end: line.len(),
            foreground: plain_foreground(theme),
        }];
    }
    // Isolated search results never resume parsing. Resolve scopes as they
    // arrive rather than retaining a source window and interning its stacks.
    with_palette(theme, |palette| {
        let mut spans = Vec::<InlineSyntaxSpan>::new();
        SyntaxParser::new(syntax).line(&format!("{line}\n"), |bytes, stack| {
            if bytes.start >= line.len() {
                return;
            }
            let end = bytes.end.min(line.len());
            let foreground = palette.color(stack);
            match spans.last_mut() {
                Some(last) if last.foreground == foreground => last.byte_end = end,
                _ => spans.push(InlineSyntaxSpan {
                    byte_start: bytes.start,
                    byte_end: end,
                    foreground,
                }),
            }
        });
        spans
    })
}

fn plain_scope() -> Scope {
    Scope::new("text.plain").unwrap()
}

/// The colour of unhighlighted text in the active syntax theme.
pub(crate) fn plain_foreground(theme: &crate::theme::Theme) -> Color {
    with_palette(theme, |palette| palette.color(&[plain_scope()]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme() -> crate::theme::Theme {
        crate::theme::Theme::default()
    }

    /// Colours of every byte, for comparing span lists that split differently.
    fn byte_colors(line: &str, spans: &[InlineSyntaxSpan]) -> Vec<Option<Color>> {
        let mut colors = vec![None; line.len()];
        for span in spans {
            colors[span.byte_start..span.byte_end].fill(Some(span.foreground));
        }
        colors
    }

    fn full(syntax: Syntax, lines: &[&str]) -> Vec<Vec<InlineSyntaxSpan>> {
        SourceHighlighter::new(syntax).spans(lines, 0..lines.len(), &theme())
    }

    #[test]
    fn terminal_themes_color_with_the_terminal_palette() {
        let mut theme = theme();
        theme.set_syntax_theme(Some("ansi".to_string()));
        let colors: Vec<Color> =
            line_spans(Syntax::for_ext("rs"), "fn main() { let x = 1; }", &theme)
                .iter()
                .map(|span| span.foreground)
                .collect();
        assert!(colors.iter().any(|c| matches!(c, Color::AnsiValue(_))));
        assert!(colors
            .iter()
            .all(|c| matches!(c, Color::AnsiValue(_) | Color::Reset)));
    }

    #[test]
    fn editable_viewport_tracks_multiline_comments_across_edits() {
        let mut syntax = SourceHighlighter::new(Syntax::for_ext("rs"));
        let mut lines = ["/*".to_owned(), "fn sample() {}".to_owned()];
        let comment = syntax.spans(&lines[..], 0..2, &theme());
        let expected = full(Syntax::for_ext("rs"), &["/*", &lines[1]]);
        assert_eq!(
            byte_colors(&lines[1], &comment[1]),
            byte_colors(&lines[1], &expected[1])
        );
        lines[0].clear();
        syntax.edit(&lines[..], 0..1, 1);
        let code = syntax.spans(&lines[..], 0..2, &theme());
        assert_ne!(
            byte_colors(&lines[1], &code[1]),
            byte_colors(&lines[1], &comment[1])
        );
    }

    #[test]
    fn editable_parse_resumes_and_reuses_only_proven_unchanged_rows() {
        let mut lines = vec!["let x = 42;".to_string(); 500];
        let mut syntax = SourceHighlighter::new(Syntax::for_ext("rs"));
        let parse = |syntax: &SourceHighlighter, lines: &[String], cancel: bool| {
            syntax
                .scopes_with_checkpoints(lines, 450..480, 450..480, Lookback::Full, &mut || cancel)
        };
        PARSED_LINES.with(|count| count.set(0));
        assert!(parse(&syntax, &lines, true).is_none());
        let initial = parse(&syntax, &lines, false).unwrap().spans(&theme());
        assert_eq!(PARSED_LINES.with(|count| count.replace(0)), 480);
        lines[455] = "let z = 3;".into();
        syntax.edit(&lines[..], 455..456, 1);
        let edited = parse(&syntax, &lines, false).unwrap().spans(&theme());
        assert_eq!(PARSED_LINES.with(|count| count.replace(0)), 1);
        assert_eq!(initial[6..], edited[6..]);
    }

    #[test]
    fn edits_match_a_fresh_parse_and_reuse_the_lines_below() {
        let syntax = Syntax::for_ext("rs");
        let mut lines: Vec<String> = (0..800)
            .flat_map(|i| [format!("fn f{i}() {{"), "    let x = 1;".into(), "}".into()])
            .collect();
        let mut highlighter = SourceHighlighter::new(syntax);
        // An editor keeps the state of every line in view.
        let visible = 1024..1152;
        let end = 2100;
        let parse = |highlighter: &SourceHighlighter, lines: &[String]| {
            PARSED_LINES.with(|count| count.set(0));
            let scoped = highlighter
                .scopes_with_checkpoints(
                    lines,
                    1024..end,
                    visible.clone(),
                    Lookback::Full,
                    &mut || false,
                )
                .unwrap();
            let parsed = PARSED_LINES.with(std::cell::Cell::get);
            (scoped.spans(&theme()), parsed)
        };
        parse(&highlighter, &lines);
        for (old, new, most) in [
            (1099..1100, vec!["    let y = \"a\";"], 1),
            (1099..1100, vec!["    let y =", "        2;"], 2),
            (1099..1101, vec!["    let y = 2;"], 1),
            (1098..1101, vec![], 0),
            // Outside the view, states are kept only every so many lines.
            (1501..1502, vec!["    // note", "    let z = 3;"], 300),
            (3..6, vec![], 300),
            // These change how every line below parses.
            (1100..1100, vec!["/*"], 1200),
            (1100..1101, vec![], 1200),
        ] {
            PARSED_LINES.with(|count| count.set(0));
            let count = new.len();
            lines.splice(old.clone(), new.into_iter().map(String::from));
            highlighter.edit(&lines[..], old.clone(), count);
            let edited = PARSED_LINES.with(std::cell::Cell::get);
            let (spans, parsed) = parse(&highlighter, &lines);
            // Lines that moved up from below the last request are new.
            let moved_in = old.len().saturating_sub(count);
            assert!(
                edited + parsed <= most + moved_in,
                "{old:?}: {edited} + {parsed}"
            );
            let borrowed: Vec<&str> = lines.iter().map(String::as_str).collect();
            let fresh = full(syntax, &borrowed);
            for (line, spans) in (1024..end).zip(&spans) {
                assert_eq!(
                    byte_colors(&lines[line], spans),
                    byte_colors(&lines[line], &fresh[line]),
                    "{old:?} line {line}"
                );
            }
        }
    }

    #[test]
    fn nearby_scopes_match_a_full_parse_of_ordinary_code() {
        let lines: Vec<String> = (0..1000)
            .flat_map(|i| [format!("fn f{i}() {{"), "    let x = 1;".into(), "}".into()])
            .collect();
        let highlighter = SourceHighlighter::new(Syntax::for_ext("rs"));
        let scopes = |range: Range<usize>, lookback| {
            PARSED_LINES.with(|count| count.set(0));
            let scoped = highlighter
                .scopes_with_checkpoints(&lines[..], range, 0..0, lookback, &mut || false)
                .unwrap();
            (scoped, PARSED_LINES.with(std::cell::Cell::get))
        };
        let (nearby, parsed) = scopes(2560..2688, Lookback::Nearby);
        assert!(parsed <= 128 + NEARBY_LINES, "{parsed}");
        assert!(!highlighter.is_full() && !highlighter.covers(2688));
        let (full, parsed) = scopes(2560..2688, Lookback::Full);
        assert!(parsed > LOOKBACK_LINES, "{parsed}");
        assert!(highlighter.covers(2688));
        assert_eq!(nearby, full);
        // A full parse answers a nearby request for free.
        assert_eq!(scopes(2560..2688, Lookback::Nearby), (full, 0));
        // Close to the start of the source, both are the same parse.
        scopes(128..256, Lookback::Nearby);
        assert!(highlighter.is_full());
    }

    #[test]
    fn cold_seeks_bound_bytes_even_for_wide_rows() {
        let line = " ".repeat(4095);
        let lines = vec![line.as_str(); 500];
        assert_eq!(
            full_sync_start(&lines[..], 400),
            400 - MAX_LOOKBACK_BYTES / 4096
        );
    }

    #[test]
    fn random_access_matches_a_full_parse() {
        let mut lines = Vec::new();
        for i in 0..3000 {
            lines.push(format!("fn f{i}() -> u32 {{"));
            if i == 1500 {
                lines.push("    /* a comment".into());
                lines.extend((0..2400).map(|_| "       spanning many lines".to_string()));
                lines.push("    */".into());
            }
            lines.push(format!("    let x = \"{i}\"; // note"));
            lines.push("    x.len() as u32".into());
            lines.push("}".into());
        }
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        {
            let syntax = Syntax::for_ext("rs");
            let expected = full(syntax, &lines);
            let highlighter = SourceHighlighter::new(syntax);
            for start in [13_000, 8_350, 8_420, 6_050, 200, 14_390, 8_100] {
                let got = highlighter.spans(&lines[..], start..start + 10, &theme());
                for (offset, spans) in got.iter().enumerate() {
                    let line = start + offset;
                    assert_eq!(
                        byte_colors(lines[line], spans),
                        byte_colors(lines[line], &expected[line]),
                        "line {line}: {}",
                        lines[line]
                    );
                }
            }
        }
    }

    #[test]
    fn gaps_restart_parsing_and_render_empty() {
        struct Gapped<'a>(&'a [&'a str]);
        impl LineSource for Gapped<'_> {
            fn line_count(&self) -> usize {
                self.0.len()
            }
            fn line(&self, index: usize) -> Option<Cow<'_, str>> {
                (self.0[index] != "...").then(|| Cow::Borrowed(self.0[index]))
            }
        }
        let lines = ["/* open", "...", "let x = 1;"];
        {
            let syntax = Syntax::for_ext("rs");
            let spans = SourceHighlighter::new(syntax).spans(&Gapped(&lines), 0..3, &theme());
            assert!(spans[1].is_empty());
            let expected = SourceHighlighter::new(syntax)
                .spans(&["let x = 1;"][..], 0..1, &theme())
                .pop()
                .unwrap();
            assert!(expected.len() > 1);
            assert_eq!(spans[2], expected);
        }
    }

    #[test]
    fn scrolling_and_growing_continue_the_parse() {
        let lines: Vec<String> = (0..10_000).map(|i| format!("let x{i} = {i};")).collect();
        let mut lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let highlighter = SourceHighlighter::new(Syntax::for_ext("rs"));
        let parsed = |range: Range<usize>, lines: &[&str]| {
            PARSED_LINES.with(|count| count.set(0));
            highlighter.spans(lines, range, &theme());
            PARSED_LINES.with(std::cell::Cell::get)
        };
        assert_eq!(parsed(8_000..8_040, &lines), 8_040 - 5_952);
        assert_eq!(parsed(8_020..8_060, &lines), 20);
        assert_eq!(parsed(7_000..7_040, &lines), 0);
        assert_eq!(parsed(3_000..3_040, &lines), 2_088);
        lines.push("let tail = 1;");
        assert_eq!(parsed(9_990..10_001, &lines), 10_001 - 7_942);
        lines.push("let more = 2;");
        assert_eq!(parsed(9_990..10_002, &lines), 2);
    }

    #[test]
    fn streaming_lines_parse_only_the_changed_tail() {
        let owned: Vec<String> = (0..300).map(|i| format!("let x{i} = \"{i}\";")).collect();
        let highlighter = SourceHighlighter::new(Syntax::for_ext("rs"));
        let mut lines: Vec<&str> = vec![];
        for (i, line) in owned.iter().enumerate() {
            lines.push(line);
            PARSED_LINES.with(|count| count.set(0));
            let spans = highlighter.spans(&lines[..], i.saturating_sub(40)..i + 1, &theme());
            assert!(PARSED_LINES.with(std::cell::Cell::get) <= 2, "line {i}");
            assert_eq!(spans.last(), full(Syntax::for_ext("rs"), &lines).last());
        }
    }

    #[test]
    fn growing_last_line_invalidates_the_window() {
        let highlighter = SourceHighlighter::new(Syntax::for_ext("rs"));
        let before = highlighter.spans(&["let x = \"open"][..], 0..1, &theme());
        let after = highlighter.spans(&["let x = \"open\"; let y = 2;"][..], 0..1, &theme());
        assert_ne!(before, after);
        assert_eq!(
            after,
            full(Syntax::for_ext("rs"), &["let x = \"open\"; let y = 2;"])
        );
    }

    #[test]
    fn isolated_lines_have_the_same_spans_as_fresh_sources() {
        let theme = theme();
        for (ext, line) in [
            ("rs", "let café = \"🦀\"; // comment"),
            ("py", "\tprint(f'{value:03}')"),
            ("rs", "/* unfinished"),
            ("txt", "   plain 界"),
            ("rs", ""),
        ] {
            let syntax = Syntax::for_ext(ext);
            let source = SourceHighlighter::new(syntax);
            assert_eq!(
                line_spans(syntax, line, &theme),
                source.spans(&[line][..], 0..1, &theme)[0]
            );
        }
    }

    #[test]
    fn plain_text_and_unknown_languages_use_one_colour() {
        for syntax in [Syntax::for_ext("txt"), Syntax::for_lang("no-such-language")] {
            let spans = line_spans(syntax, "plain é 界", &theme());
            assert_eq!(spans.len(), 1);
            assert_eq!(
                (spans[0].byte_start, spans[0].byte_end),
                (0, "plain é 界".len())
            );
        }
        assert!(line_spans(Syntax::for_ext("txt"), "", &theme()).is_empty());
    }
}
