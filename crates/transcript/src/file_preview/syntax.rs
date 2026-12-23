//! One worker per live source, with the same chunk cache for indexed files
//! and mutable buffers. Only the worker owns the parser and its edit mirror.
use super::{plain_span, Source};
use crate::content::highlight::source::{
    stack_colors, LineSource, Lookback, ScopedLines, SourceHighlighter, Syntax,
    MAX_HIGHLIGHT_LINE_BYTES,
};
use crate::syntax_cache::{Chunks, CACHE_CHUNKS, CHUNK_ROWS};
use smelt_buffer::buffer::{BufId, Buffer, Span};
use smelt_buffer::document::{BufferSyntax, ViewId};
use smelt_buffer::theme::{intern_anonymous_style, HlGroup, Theme};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub(super) struct Chunk {
    scoped: ScopedLines,
    /// Parsed from nearby only. The full parse still has to confirm it.
    rough: bool,
    colors: Mutex<(u64, Arc<[HlGroup]>)>,
}

impl Chunk {
    fn bytes(&self) -> usize {
        fn size<T>(v: &Vec<Vec<T>>) -> usize {
            v.capacity() * size_of::<Vec<T>>()
                + v.iter()
                    .map(|row| row.capacity() * size_of::<T>())
                    .sum::<usize>()
        }
        size(&self.scoped.lines) + size(&self.scoped.stacks)
    }

    pub(super) fn paint(
        &self,
        row: usize,
        len: usize,
        theme: &Theme,
        mut column: impl FnMut(usize) -> u16,
        out: &mut Vec<Span>,
    ) {
        let mut cached = self.colors.lock().unwrap();
        if cached.1.is_empty() || cached.0 != theme.revision() {
            let colors: Vec<_> = stack_colors(&self.scoped.stacks, theme)
                .into_iter()
                .map(|fg| {
                    intern_anonymous_style(crate::style::Style {
                        fg: Some(fg),
                        ..Default::default()
                    })
                })
                .collect();
            *cached = (theme.revision(), colors.into());
        }
        let mut start = 0;
        for &(end, id) in &self.scoped.lines[row % CHUNK_ROWS] {
            let end = column(end.min(len));
            if start < end {
                out.push(plain_span(start, end, cached.1[id]));
            }
            start = end;
        }
    }
}

fn starts(rows: Range<usize>) -> impl Iterator<Item = usize> {
    (rows.start / CHUNK_ROWS * CHUNK_ROWS..rows.end).step_by(CHUNK_ROWS)
}

/// Incremental updates avoid holding an Arc to the buffer's lines (which
/// would turn the next keystroke into a copy of the whole file).
enum Update {
    Reset(String),
    Replace(Range<usize>, Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Interest {
    Open,
    Preview,
    Warm,
}

#[derive(Default)]
struct State {
    views: BTreeMap<ViewId, (Range<usize>, Interest)>,
    visible: Vec<usize>,
    ahead: Vec<usize>,
    attempted: BTreeSet<usize>,
    chunks: Chunks<Chunk>,
    revision: Option<(BufId, u64)>,
    edits: Vec<Update>,
    count: usize,
    small: bool,
    idle_after: Option<Instant>,
    worker: bool,
    stopped: bool,
    wake: Option<crate::Wake>,
    generation: u64,
}

impl State {
    fn sync(&mut self, buf: &Buffer) -> bool {
        let revision = (buf.id(), buf.lines_tick());
        let previous = self.revision.replace(revision);
        if previous == Some(revision) {
            return false;
        }
        let first = if let Some(edit) = buf.last_line_edit().filter(|_| {
            previous == Some((buf.id(), buf.lines_tick().wrapping_sub(1))) && self.edits.len() < 16
        }) {
            self.edits.push(Update::Replace(
                edit.start..edit.old_end,
                buf.get_lines(edit.start, edit.new_end).to_vec(),
            ));
            edit.start
        } else {
            self.edits.clear();
            self.edits.push(Update::Reset(if buf.source().is_empty() {
                buf.text()
            } else {
                buf.source().to_owned()
            }));
            0
        };
        self.chunks.invalidate(first / CHUNK_ROWS * CHUNK_ROWS);
        self.count = buf.line_count();
        self.small = self.count <= 2048 && buf.text_len() <= 256 * 1024;
        if previous.is_some() {
            // Avoid starting distant speculative seeks between keystrokes.
            self.idle_after = Some(Instant::now() + std::time::Duration::from_millis(80));
        }
        true
    }

    fn reconcile(&mut self) {
        self.visible.clear();
        self.ahead.clear();
        let mut add = |start| {
            if self.visible.len() < CACHE_CHUNKS && !self.visible.contains(&start) {
                self.visible.push(start);
            }
        };
        let mut height = 0;
        for (rows, interest) in self.views.values() {
            if *interest == Interest::Warm {
                continue;
            }
            if *interest == Interest::Open {
                height = height.max(rows.len());
            }
            starts(rows.clone()).take(CACHE_CHUNKS).for_each(&mut add);
        }
        let mut prefetch = |start| {
            if start < self.count
                && self.visible.len() + self.ahead.len() < CACHE_CHUNKS
                && !self.visible.contains(&start)
                && !self.ahead.contains(&start)
            {
                self.ahead.push(start);
            }
        };
        for (rows, interest) in self.views.values() {
            if *interest == Interest::Warm {
                starts(rows.clone())
                    .take(CACHE_CHUNKS)
                    .for_each(&mut prefetch);
            } else {
                prefetch(rows.end.next_multiple_of(CHUNK_ROWS));
                prefetch((rows.start / CHUNK_ROWS * CHUNK_ROWS).saturating_sub(CHUNK_ROWS));
            }
        }
        if height > 0 {
            let height = height.clamp(64, 512);
            starts(0..height).for_each(&mut prefetch);
            starts(self.count.saturating_sub(height)..self.count).for_each(&mut prefetch);
            if self.small && self.count <= 2048 {
                starts(0..self.count).for_each(&mut prefetch);
            }
        }
        self.chunks.touch(self.ahead.iter().copied());
        self.attempted.clear();
        self.evict();
    }

    fn evict(&mut self) {
        self.chunks.evict(
            |row| self.visible.contains(&row),
            |row| {
                self.attempted.insert(row);
            },
        );
    }

    /// What to parse next: rows in view, then their full parse, then rows
    /// likely to come into view.
    fn next(&self) -> Option<usize> {
        let missing = |row: &&usize| !self.chunks.contains_key(row);
        let rough = |row: &&usize| self.chunks.get(row).is_some_and(|chunk| chunk.rough);
        let ahead = || {
            self.ahead
                .iter()
                .filter(|row| !self.attempted.contains(row))
        };
        self.visible
            .iter()
            .find(missing)
            .or_else(|| self.visible.iter().find(rough))
            .or_else(|| ahead().find(missing))
            .copied()
    }

    fn insert(&mut self, start: usize, scoped: ScopedLines, rough: bool) {
        let same = self
            .chunks
            .get(&start)
            .is_some_and(|chunk| chunk.scoped == scoped);
        let chunk = Chunk {
            scoped,
            rough,
            colors: Mutex::default(),
        };
        let bytes = chunk.bytes();
        self.chunks.insert(start, chunk, bytes);
        self.evict();
        if self.visible.contains(&start) && !same {
            self.generation += 1;
            if let Some(wake) = &self.wake {
                wake.wake();
            }
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    published: Condvar,
}

pub(super) struct FileSyntax {
    syntax: Syntax,
    source: Option<Arc<Source>>,
    shared: Arc<Shared>,
}

impl Drop for FileSyntax {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stopped = true;
        self.shared.changed.notify_one();
    }
}

impl FileSyntax {
    pub(super) fn new(syntax: Syntax, source: Option<Arc<Source>>) -> Self {
        let shared = Arc::<Shared>::default();
        if let Some(source) = &source {
            let mut state = shared.state.lock().unwrap();
            state.count = source.line_count();
            state.small = source.text.len() <= 256 * 1024;
        }
        Self {
            syntax,
            source,
            shared,
        }
    }

    pub(super) fn set_wake(&self, wake: crate::Wake) {
        self.shared.state.lock().unwrap().wake = Some(wake);
    }

    pub(super) fn generation(&self) -> u64 {
        self.shared.state.lock().unwrap().generation
    }

    pub(super) fn prepare(
        &self,
        view: ViewId,
        rows: Range<usize>,
        interest: Interest,
        buf: Option<&Buffer>,
    ) -> bool {
        if self.syntax.is_plain() {
            return false;
        }
        let mut state = self.shared.state.lock().unwrap();
        let edited = buf.is_some_and(|buf| state.sync(buf));
        let demand = (rows, interest);
        if !edited && state.views.get(&view) == Some(&demand) {
            return false;
        }
        state.views.insert(view, demand);
        state.reconcile();
        if !state.worker {
            let (source, syntax, shared) = (self.source.clone(), self.syntax, self.shared.clone());
            state.worker = std::thread::Builder::new()
                .name("smelt-file-syntax".into())
                .spawn(move || run(source, syntax, &shared))
                .is_ok();
        }
        self.shared.changed.notify_one();
        true
    }

    pub(super) fn release(&self, view: ViewId) {
        let mut state = self.shared.state.lock().unwrap();
        if state.views.remove(&view).is_some() {
            state.reconcile();
            self.shared.changed.notify_one();
        }
    }

    pub(super) fn wait(&self, view: ViewId, deadline: Instant) {
        let state = self.shared.state.lock().unwrap();
        let _ = self.shared.published.wait_timeout_while(
            state,
            deadline.saturating_duration_since(Instant::now()),
            |state| {
                state.worker
                    && state.views.get(&view).is_some_and(|(rows, _)| {
                        starts(rows.clone()).take(CACHE_CHUNKS).any(|start| {
                            state.visible.contains(&start) && !state.chunks.contains_key(&start)
                        })
                    })
            },
        );
    }

    pub(super) fn pending(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.worker
            && state
                .visible
                .iter()
                .any(|row| !state.chunks.contains_key(row))
    }

    pub(super) fn cached(&self, rows: Range<usize>) -> BTreeMap<usize, Arc<Chunk>> {
        self.shared
            .state
            .lock()
            .unwrap()
            .chunks
            .cached(starts(rows))
    }
}

/// The worker's copy of an edited text: one block, plus the lines edited since.
#[derive(Default)]
struct Mirror {
    text: String,
    lines: Vec<MirrorLine>,
}

enum MirrorLine {
    Original(Range<usize>),
    Edited(String),
}

impl Mirror {
    fn new(text: String) -> Self {
        let mut start = 0;
        let mut lines: Vec<_> = memchr::memchr_iter(b'\n', text.as_bytes())
            .map(|end| MirrorLine::Original(std::mem::replace(&mut start, end + 1)..end))
            .collect();
        lines.push(MirrorLine::Original(start..text.len()));
        Self { text, lines }
    }

    fn replace(&mut self, old: Range<usize>, new: Vec<String>) {
        self.lines
            .splice(old, new.into_iter().map(MirrorLine::Edited));
    }
}

impl LineSource for Mirror {
    fn line_count(&self) -> usize {
        self.lines.len()
    }

    fn line(&self, index: usize) -> Option<std::borrow::Cow<'_, str>> {
        let line = match self.lines.get(index)? {
            MirrorLine::Original(range) => smelt_buffer::text::slice(&self.text, range.clone()),
            MirrorLine::Edited(line) => line,
        };
        (line.len() <= MAX_HIGHLIGHT_LINE_BYTES).then(|| line.into())
    }
}

fn run(source: Option<Arc<Source>>, syntax: Syntax, shared: &Shared) {
    let mut mirror = Mirror::default();
    // The full parse around the rows in view, which edits resume.
    let mut parser = SourceHighlighter::new(syntax);
    // Every other seek, so that none displaces the parse of the rows in view.
    let mut spare = SourceHighlighter::new(syntax);
    loop {
        let (start, end, edits, visible, in_view, missing) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if state.stopped {
                    return;
                }
                if let Some(start) = state.next() {
                    if !state.visible.contains(&start) {
                        if let Some(wait) = state
                            .idle_after
                            .and_then(|t| t.checked_duration_since(Instant::now()))
                        {
                            state = shared.changed.wait_timeout(state, wait).unwrap().0;
                            continue;
                        }
                    }
                    let end = (start + CHUNK_ROWS).min(state.count);
                    break (
                        start,
                        end,
                        std::mem::take(&mut state.edits),
                        state
                            .visible
                            .first()
                            .zip(state.visible.last())
                            .map_or(start..start, |(first, last)| *first..last + CHUNK_ROWS),
                        state.visible.contains(&start),
                        !state.chunks.contains_key(&start),
                    );
                }
                state = shared.changed.wait(state).unwrap();
            }
        };
        for edit in edits {
            match edit {
                Update::Reset(text) => {
                    mirror = Mirror::new(text);
                    parser = SourceHighlighter::new(syntax);
                    spare = SourceHighlighter::new(syntax);
                }
                Update::Replace(old, new) => {
                    let count = new.len();
                    mirror.replace(old.clone(), new);
                    parser.edit(&mirror, old.clone(), count);
                    spare.edit(&mirror, old, count);
                }
            }
        }
        let mut cancel = || {
            let state = shared.state.lock().unwrap();
            state.stopped || !state.edits.is_empty() || state.next() != Some(start)
        };
        let text: &dyn LineSource = match &source {
            Some(source) => source.as_ref(),
            None => &mirror,
        };
        if in_view && !parser.covers(start) && spare.covers(start) {
            std::mem::swap(&mut parser, &mut spare);
        }
        // Moving the cursor into a colored row parses nothing, so keep the
        // state of every row in view for the edit that may follow.
        let checkpoints = if source.is_none() {
            visible
        } else {
            start..start
        };
        // Rows in view get likely colors at once and the full parse after.
        // Rows out of view keep likely ones until they come into view.
        let (highlighter, lookback) = if parser.covers(start) || (in_view && !missing) {
            (&parser, Lookback::Full)
        } else {
            (&spare, Lookback::Nearby)
        };
        let scoped = highlighter.scopes_with_checkpoints(
            text,
            start..end,
            checkpoints,
            lookback,
            &mut cancel,
        );
        let rough = !highlighter.is_full();
        if let Some(scoped) = scoped {
            publish(shared, start, scoped, rough);
        }
    }
}

/// Show `scoped`, unless the text changed while it was parsed.
fn publish(shared: &Shared, start: usize, scoped: ScopedLines, rough: bool) {
    let mut state = shared.state.lock().unwrap();
    if state.edits.is_empty() && !state.stopped {
        state.insert(start, scoped, rough);
        shared.published.notify_all();
    }
}

struct Editor {
    syntax: FileSyntax,
    view: ViewId,
}

pub fn editable_syntax(path: &str, wake: crate::Wake) -> Option<Arc<dyn BufferSyntax>> {
    let language = Syntax::for_path(path);
    if language.is_plain() {
        return None;
    }
    let syntax = FileSyntax::new(language, None);
    syntax.set_wake(wake);
    Some(Arc::new(Editor {
        syntax,
        view: ViewId::allocate(),
    }))
}

impl BufferSyntax for Editor {
    fn spans(
        &self,
        buf: &Buffer,
        rows: Range<usize>,
        theme: &Theme,
        deadline: Instant,
    ) -> Vec<Vec<Span>> {
        if self
            .syntax
            .prepare(self.view, rows.clone(), Interest::Open, Some(buf))
        {
            self.syntax.wait(self.view, deadline);
        }
        let chunks = self.syntax.cached(rows.clone());
        rows.map(|row| {
            let mut spans = Vec::new();
            if let Some(chunk) = chunks.get(&(row / CHUNK_ROWS * CHUNK_ROWS)) {
                let line = &buf.lines()[row];
                let mut cells = smelt_buffer::text::CellCursor::new(line);
                chunk.paint(
                    row,
                    line.len(),
                    theme,
                    |byte| cells.cell(byte).min(u16::MAX as usize) as u16,
                    &mut spans,
                );
            }
            spans
        })
        .collect()
    }
    fn is_pending(&self) -> bool {
        self.syntax.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn editor_warms_ends_and_invalidates_multiline_state_across_chunks() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_text("fn example() {}\n".repeat(1000));
        let editor = Editor {
            syntax: FileSyntax::new(Syntax::for_ext("rs"), None),
            view: ViewId::allocate(),
        };
        let theme = Theme::default();
        let paint = |buf: &Buffer, rows: Range<usize>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let spans = editor.spans(buf, rows.clone(), &theme, deadline);
                let rough = editor.syntax.cached(rows.clone()).values().any(|c| c.rough);
                if !rough {
                    return spans;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let code = paint(&buf, 0..1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.syntax.cached(999..1000).is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(editor.spans(&buf, 999..1000, &theme, Instant::now()), code);
        buf.set_lines(20, 21, vec!["/*".into()]);
        assert_ne!(paint(&buf, 999..1000), code);
        // Multiple changes between frames require a fresh snapshot.
        buf.set_lines(30, 31, vec!["*/".into()]);
        buf.set_lines(100, 100, vec!["// inserted".into()]);
        assert_eq!(paint(&buf, 1000..1001), code);
    }
}
