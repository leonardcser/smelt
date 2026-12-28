//! Demand-driven syntax and inline highlighting. Parser state stays on the
//! worker thread. Inline ranges publish before potentially distant syntax seeks;
//! neither loading nor rendering waits for offscreen source processing.

use smelt_buffer::document::ViewId;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use smelt_buffer::theme::{intern, intern_anonymous_style, HlGroup};
use syntect::parsing::Scope;

use super::{inline, Diff, Kind};
use crate::content::highlight::sides::{DiffSides, RowSide};
use crate::content::highlight::source::{stack_colors, Syntax};

#[cfg(test)]
use crate::syntax_cache::CACHE_BYTES;
use crate::syntax_cache::{Chunks, CACHE_CHUNKS, CHUNK_ROWS};
// Files whose parses stay warm, so switching back to one does not seek again.
const PARSED_FILES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    file: usize,
    start: usize,
    end: usize,
}

/// Consecutive equal scopes coalesce, including across patch prefixes.
#[derive(Debug)]
pub(super) struct SyntaxRange {
    pub end: usize,
    pub scope: usize,
}

#[derive(Debug)]
pub(super) struct Chunk {
    pub raw: Range<usize>,
    /// Where the source of each row ends in that of all rows together.
    ends: Vec<u32>,
    pub spans: Vec<SyntaxRange>,
    pub inline: Arc<[inline::InlineRow]>,
    syntax_ready: bool,
    /// More text of the file came. It shows until its replacement is ready.
    stale: AtomicBool,
    scopes: Vec<Vec<Scope>>,
    colors: Mutex<(u64, Arc<[[HlGroup; 3]]>)>,
}

impl Chunk {
    /// Where the source of raw row `raw` is in that of the chunk.
    pub fn source_range(&self, raw: usize) -> Option<Range<usize>> {
        let row = raw - self.raw.start;
        let end = *self.ends.get(row)? as usize;
        let start = row.checked_sub(1).map_or(0, |row| self.ends[row] as usize);
        Some(start..end)
    }

    fn is_ready(&self) -> bool {
        self.syntax_ready && !self.stale.load(Ordering::Acquire)
    }

    fn bytes(&self) -> usize {
        self.ends.capacity() * std::mem::size_of::<u32>()
            + self.spans.capacity() * std::mem::size_of::<SyntaxRange>()
            + self.inline.len() * std::mem::size_of::<inline::InlineRow>()
            + self
                .inline
                .iter()
                .map(|row| {
                    row.ranges.capacity()
                        * std::mem::size_of::<crate::content::highlight::diff::DiffByteRange>()
                })
                .sum::<usize>()
            + self.scopes.capacity() * std::mem::size_of::<Vec<Scope>>()
            + self
                .scopes
                .iter()
                .map(|s| s.capacity() * std::mem::size_of::<Scope>())
                .sum::<usize>()
    }

    pub fn colors(&self, theme: &crate::theme::Theme) -> Arc<[[HlGroup; 3]]> {
        let mut cached = self.colors.lock().unwrap();
        if cached.0 != theme.revision() {
            let backgrounds = ["Normal", "SmeltDiffAddBg", "SmeltDiffDeleteBg"]
                .map(|name| theme.resolve(intern(name)).bg);
            let colors: Vec<_> = stack_colors(&self.scopes, theme)
                .into_iter()
                .map(|fg| {
                    backgrounds.map(|bg| {
                        intern_anonymous_style(crate::style::Style {
                            fg: Some(fg),
                            bg,
                            ..Default::default()
                        })
                    })
                })
                .collect();
            *cached = (theme.revision(), colors.into());
        }
        Arc::clone(&cached.1)
    }

    pub fn highlight_inline(
        &self,
        raw: usize,
        row: &mut smelt_buffer::document::DocumentRow,
        group: &str,
        theme: &crate::theme::Theme,
    ) {
        let Ok(index) = self.inline.binary_search_by_key(&raw, |row| row.raw) else {
            return;
        };
        let bg = theme.resolve(intern(group)).bg.or(row.decoration.window_bg);
        // Unhighlighted text: overlays clamp to each inline range anyway.
        let fallback = smelt_buffer::buffer::Span {
            col_start: 2,
            col_end: u16::MAX,
            hl: intern("Normal"),
            meta: Default::default(),
            hl_eol: false,
            on_cursor_row: false,
        };
        let tokens = if row.spans.len() > 2 {
            &row.spans[2..]
        } else {
            std::slice::from_ref(&fallback)
        };
        let mut token = 0;
        let mut overlays = Vec::new();
        let mut cells = smelt_buffer::text::CellCursor::new(&row.text);
        for range in &self.inline[index].ranges {
            let start = cells.cell(2 + range.start).min(u16::MAX as usize) as u16;
            if start == u16::MAX {
                break;
            }
            let end = cells.cell(2 + range.end).min(u16::MAX as usize) as u16;
            while token < tokens.len() && tokens[token].col_end <= start {
                token += 1;
            }
            for span in tokens[token..]
                .iter()
                .take_while(|span| span.col_start < end)
            {
                let mut overlay = span.clone();
                overlay.col_start = start.max(span.col_start);
                overlay.col_end = end.min(span.col_end);
                overlay.hl = intern_anonymous_style(crate::style::Style {
                    bg,
                    ..theme.resolve(span.hl)
                });
                overlays.push(overlay);
            }
        }
        row.spans.extend(overlays);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Demand {
    visible: Vec<Request>,
    prefetch: Vec<Request>,
}

#[derive(Debug, Default)]
struct State {
    views: BTreeMap<ViewId, Demand>,
    wanted: Vec<Request>,
    prefetch: Vec<Request>,
    attempted: HashSet<usize>,
    chunks: Chunks<Chunk>,
    /// How many times late text of a file came.
    texts: HashMap<usize, u64>,
    wake: Option<crate::Wake>,
    /// Wakes what gets late text once other rows are requested.
    loader: Option<crate::Wake>,
    /// The worker is waiting with no visible or speculative work left.
    idle: bool,
}

impl State {
    fn reconcile(&mut self) {
        self.wanted.clear();
        self.prefetch.clear();
        // Round-robin admission keeps the pinned cache bounded without letting
        // one large viewport consume every other live window's budget.
        for rank in 0..CACHE_CHUNKS {
            for demand in self.views.values() {
                if let Some(request) = demand.visible.get(rank) {
                    if self.wanted.len() < CACHE_CHUNKS && !self.wanted.contains(request) {
                        self.wanted.push(*request);
                    }
                }
            }
        }
        for demand in self.views.values() {
            for request in &demand.prefetch {
                if self.prefetch.len() + self.wanted.len() < CACHE_CHUNKS
                    && !self.wanted.contains(request)
                    && !self.prefetch.contains(request)
                {
                    self.prefetch.push(*request);
                }
            }
        }
        self.chunks.touch(self.prefetch.iter().map(|r| r.start));
        self.attempted
            .retain(|start| self.prefetch.iter().any(|r| r.start == *start));
        self.evict();
    }

    fn priority(&self, diff: &Diff, request: Request) -> (bool, bool, usize) {
        (
            !self.wanted.contains(&request),
            self.chunks.contains_key(&request.start),
            request.start - diff.files[request.file].start,
        )
    }

    fn next(&self, diff: &Diff) -> Option<Request> {
        self.pending()
            .chain(
                self.prefetch
                    .iter()
                    .filter(|r| {
                        !self.attempted.contains(&r.start)
                            && self
                                .chunks
                                .get(&r.start)
                                .is_none_or(|chunk| !chunk.is_ready())
                    })
                    .copied(),
            )
            .min_by_key(|r| self.priority(diff, *r))
    }

    /// Every row `view` shows has its syntax.
    fn view_ready(&self, view: ViewId) -> bool {
        self.views.get(&view).is_none_or(|demand| {
            demand
                .visible
                .iter()
                .all(|request| self.chunks.get(&request.start).is_some_and(Chunk::is_ready))
        })
    }

    fn pending(&self) -> impl Iterator<Item = Request> + '_ {
        self.wanted
            .iter()
            .filter(|r| {
                self.chunks
                    .get(&r.start)
                    .is_none_or(|chunk| !chunk.is_ready())
            })
            .copied()
    }

    fn text_version(&self, file: usize) -> u64 {
        self.texts.get(&file).copied().unwrap_or_default()
    }

    fn publish(&mut self, chunk: Chunk) {
        let bytes = chunk.bytes();
        self.chunks.insert(chunk.raw.start, chunk, bytes);
        self.evict();
    }

    fn evict(&mut self) {
        self.chunks.evict(
            |start| self.wanted.iter().any(|r| r.start == start),
            |victim| {
                if self.prefetch.iter().any(|r| r.start == victim) {
                    self.attempted.insert(victim);
                }
            },
        );
    }
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Wakes a waiting frame when syntax lands.
    published: Condvar,
    stopped: AtomicBool,
    request: AtomicU64,
    generation: AtomicU64,
    #[cfg(test)]
    parsed_rows: AtomicU64,
}

#[derive(Debug)]
pub(super) struct SyntaxCache {
    shared: Arc<Shared>,
}

impl SyntaxCache {
    pub fn new(diff: Arc<Diff>) -> Self {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        if diff.files.is_empty()
            || std::thread::Builder::new()
                .name("smelt-diff-syntax".into())
                .spawn(move || run(diff, worker))
                .is_err()
        {
            // Text and navigation remain available if no worker can be started.
            shared.stopped.store(true, Ordering::Release);
        }
        Self { shared }
    }

    pub fn set_wake(&self, wake: crate::Wake) {
        self.shared.state.lock().unwrap().wake = Some(wake);
    }

    pub fn set_loader(&self, wake: crate::Wake) {
        self.shared.state.lock().unwrap().loader = Some(wake);
    }

    /// Have the loader look again at which text is wanted.
    pub fn wake_loader(&self) {
        if let Some(loader) = &self.shared.state.lock().unwrap().loader {
            loader.wake();
        }
    }

    /// Have what shows the diff look at it again.
    pub fn wake_views(&self) {
        if let Some(wake) = &self.shared.state.lock().unwrap().wake {
            wake.wake();
        }
    }

    /// The raw rows of the chunks that views show, and of those they may show
    /// next.
    pub fn requested(&self) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
        let state = self.shared.state.lock().unwrap();
        let rows = |requests: &[Request]| requests.iter().map(|r| r.start..r.end).collect();
        (rows(&state.wanted), rows(&state.prefetch))
    }

    /// Show the text of `rows`, which just came, and highlight their files
    /// again: it can change the syntax of any row after it.
    pub fn text_came(&self, diff: &Diff, rows: &[usize]) {
        let mut files: Vec<_> = rows.iter().filter_map(|raw| diff.file_of(*raw)).collect();
        files.dedup();
        let mut state = self.shared.state.lock().unwrap();
        for file in files {
            *state.texts.entry(file).or_default() += 1;
            for chunk in state.chunks.range(diff.file_lines(file)) {
                chunk.stale.store(true, Ordering::Release);
            }
        }
        self.shared.generation.fetch_add(1, Ordering::Release);
        self.shared.changed.notify_one();
        if let Some(wake) = &state.wake {
            wake.wake();
        }
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    pub fn pending(&self) -> bool {
        !self.shared.stopped.load(Ordering::Acquire)
            && self.shared.state.lock().unwrap().pending().next().is_some()
    }

    /// Register the source rows `view` shows, and the source rows of
    /// `adjacent` files it may step to next, which are warmed after visible
    /// work.
    pub fn prepare(
        &self,
        view: ViewId,
        diff: &Diff,
        rows: impl Iterator<Item = usize>,
        adjacent: impl Iterator<Item = usize>,
    ) {
        let visible = requests(diff, rows);
        // Warm the chunks just above and below the viewport, so scrolling
        // reveals rows that are already highlighted.
        let neighbors = visible
            .first()
            .map(|first| first.start.saturating_sub(CHUNK_ROWS)..first.start)
            .into_iter()
            .chain(
                visible
                    .last()
                    .map(|last| last.end..(last.end + CHUNK_ROWS).min(diff.lines.len())),
            )
            .flatten();
        let demand = Demand {
            visible,
            prefetch: requests(diff, neighbors.chain(adjacent)),
        };
        let mut state = self.shared.state.lock().unwrap();
        if state.views.get(&view) != Some(&demand) {
            state.views.insert(view, demand);
            state.reconcile();
            self.shared.request.fetch_add(1, Ordering::Release);
            self.shared.changed.notify_one();
            if let Some(loader) = &state.loader {
                loader.wake();
            }
        }
    }

    pub fn wait_ready(&self, view: ViewId, deadline: Instant) {
        let state = self.shared.state.lock().unwrap();
        let _ = self.shared.published.wait_timeout_while(
            state,
            deadline.saturating_duration_since(Instant::now()),
            |state| !self.shared.stopped.load(Ordering::Acquire) && !state.view_ready(view),
        );
    }

    pub fn release(&self, view: ViewId) {
        let mut state = self.shared.state.lock().unwrap();
        if state.views.remove(&view).is_some() {
            state.reconcile();
            self.shared.request.fetch_add(1, Ordering::Release);
            self.shared.changed.notify_one();
        }
    }

    /// Cache-only access for rendering, copying and searching. Never changes
    /// subscriptions, cancels another view's work, or initiates a syntax seek.
    pub fn cached(
        &self,
        diff: &Diff,
        rows: impl Iterator<Item = usize>,
    ) -> BTreeMap<usize, Arc<Chunk>> {
        let requests = requests(diff, rows);
        let mut state = self.shared.state.lock().unwrap();
        state
            .chunks
            .cached(requests.into_iter().map(|request| request.start))
    }

    #[cfg(test)]
    pub fn demands(&self) -> (usize, Vec<Range<usize>>) {
        let state = self.shared.state.lock().unwrap();
        (
            state.views.len(),
            state.wanted.iter().map(|r| r.start..r.end).collect(),
        )
    }

    /// No visible or prefetch work is queued or running.
    #[cfg(test)]
    pub fn settled(&self, diff: &Diff) -> bool {
        let state = self.shared.state.lock().unwrap();
        self.shared.stopped.load(Ordering::Acquire) || (state.idle && state.next(diff).is_none())
    }

    #[cfg(test)]
    pub fn stats(&self) -> (usize, usize, u64) {
        let state = self.shared.state.lock().unwrap();
        (
            state.chunks.len(),
            state.chunks.bytes,
            self.shared.parsed_rows.load(Ordering::Relaxed),
        )
    }
}

impl Drop for SyntaxCache {
    fn drop(&mut self) {
        // Pair the condition-variable notification with its mutex so a worker
        // cannot miss shutdown between testing the flag and going to sleep.
        let mut state = self.shared.state.lock().unwrap();
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.changed.notify_one();
        if let Some(loader) = state.loader.take() {
            loader.wake();
        }
    }
}

fn requests(diff: &Diff, rows: impl Iterator<Item = usize>) -> Vec<Request> {
    let mut requests = Vec::new();
    for raw in rows {
        if !matches!(
            diff.lines[raw].kind,
            Kind::Add | Kind::Delete | Kind::Context
        ) {
            continue;
        }
        let Some(file) = diff.file_of(raw) else {
            continue;
        };
        let Range { start, end } = diff.file_lines(file);
        let start = start + (raw - start) / CHUNK_ROWS * CHUNK_ROWS;
        let request = Request {
            file,
            start,
            end: (start + CHUNK_ROWS).min(end),
        };
        if requests.last() != Some(&request) {
            requests.push(request);
            if requests.len() == CACHE_CHUNKS {
                break;
            }
        }
    }
    requests
}

fn interrupted(
    shared: &Shared,
    diff: &Diff,
    request: Request,
    version: &std::cell::Cell<u64>,
) -> bool {
    if shared.stopped.load(Ordering::Acquire) {
        return true;
    }
    let current = shared.request.load(Ordering::Acquire);
    if current == version.get() {
        return false;
    }
    version.set(current);
    let state = shared.state.lock().unwrap();
    // A second viewport does not cancel a still-requested seek. Preempt only
    // for obsolete demand or higher-priority visible/inline work.
    (!state.wanted.contains(&request) && !state.prefetch.contains(&request))
        || state
            .next(diff)
            .is_some_and(|next| state.priority(diff, next) < state.priority(diff, request))
}

/// Both sides of `file`, highlighted over the rows of the patch.
fn file_sides(diff: &Diff, file: usize) -> DiffSides {
    let meta = &diff.files[file];
    let rows = diff.file_lines(file).filter_map(|raw| {
        let side = match diff.lines[raw].kind {
            Kind::Hunk => RowSide::Gap,
            Kind::Context => RowSide::Both,
            Kind::Add => RowSide::New,
            Kind::Delete => RowSide::Old,
            _ => return None,
        };
        Some((raw, side))
    });
    DiffSides::new(
        [
            Syntax::for_path(&meta.old_path),
            Syntax::for_path(&meta.path),
        ],
        rows,
    )
}

/// Source text of a patch row; hunk headers, other rows and rows whose text is
/// not here yet are gaps.
fn row_text(diff: &Diff, raw: usize) -> Option<Cow<'_, str>> {
    let kind = diff.lines[raw].kind;
    matches!(kind, Kind::Add | Kind::Delete | Kind::Context)
        .then(|| diff.source(raw).map(Cow::Borrowed))
        .flatten()
}

fn run(diff: Arc<Diff>, shared: Arc<Shared>) {
    // Most recently used last.
    let mut files: Vec<(usize, u64, DiffSides)> = Vec::new();
    loop {
        let (request, version, text, inline, shown) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if shared.stopped.load(Ordering::Acquire) {
                    return;
                }
                if let Some(request) = state.next(&diff) {
                    state.idle = false;
                    let version = shared.request.load(Ordering::Acquire);
                    let text = state.text_version(request.file);
                    let chunk = state.chunks.get(&request.start);
                    let inline = chunk
                        .filter(|chunk| !chunk.stale.load(Ordering::Acquire))
                        .map(|chunk| Arc::clone(&chunk.inline));
                    break (request, version, text, inline, chunk.is_some());
                }
                state.idle = true;
                state = shared.changed.wait(state).unwrap();
            }
        };
        let version = std::cell::Cell::new(version);
        let inline = match inline {
            Some(inline) => inline,
            None => {
                let Some(rows) = inline::rows(&diff, request.start..request.end, || {
                    interrupted(&shared, &diff, request, &version)
                }) else {
                    continue;
                };
                if !shown {
                    let changed = !rows.is_empty();
                    let chunk = Chunk {
                        raw: request.start..request.end,
                        ends: Vec::new(),
                        spans: Vec::new(),
                        inline: rows.into(),
                        syntax_ready: false,
                        stale: AtomicBool::new(false),
                        scopes: Vec::new(),
                        colors: Mutex::default(),
                    };
                    publish(&shared, request, text, chunk, changed);
                    continue;
                }
                rows.into()
            }
        };
        // More text of a file changes how it parses.
        files.retain(|(file, parsed, _)| *file != request.file || *parsed == text);
        let at = match files.iter().position(|(file, ..)| *file == request.file) {
            Some(at) => at,
            None => {
                if files.len() == PARSED_FILES {
                    files.remove(0);
                }
                files.push((request.file, text, file_sides(&diff, request.file)));
                files.len() - 1
            }
        };
        let entry = files.remove(at);
        files.push(entry);
        let sides = &files.last().unwrap().2;
        #[cfg(test)]
        let parsed = crate::content::highlight::source::PARSED_LINES.with(std::cell::Cell::get);
        let scoped = sides.scopes(
            |raw| row_text(&diff, raw),
            request.start..request.end,
            &mut || interrupted(&shared, &diff, request, &version),
        );
        #[cfg(test)]
        shared.parsed_rows.fetch_add(
            (crate::content::highlight::source::PARSED_LINES.with(std::cell::Cell::get) - parsed)
                as u64,
            Ordering::Relaxed,
        );
        let Some(scoped) = scoped else {
            continue;
        };
        let mut spans: Vec<SyntaxRange> = Vec::new();
        let mut ends = Vec::with_capacity(scoped.lines.len());
        let mut start = 0;
        for (raw, runs) in (request.start..).zip(&scoped.lines) {
            for &(end, scope) in runs {
                match spans.last_mut() {
                    Some(last) if last.scope == scope => last.end = start + end,
                    _ => spans.push(SyntaxRange {
                        end: start + end,
                        scope,
                    }),
                }
            }
            start += row_text(&diff, raw).map_or(0, |text| text.len());
            ends.push(start as u32);
        }
        let chunk = Chunk {
            raw: request.start..request.end,
            ends,
            spans,
            inline,
            syntax_ready: true,
            stale: AtomicBool::new(false),
            scopes: scoped.stacks,
            colors: Mutex::new((0, Arc::default())),
        };
        publish(&shared, request, text, chunk, true);
    }
}

/// Publish `chunk`, made with version `text` of its file, unless more text came
/// meanwhile. Shows it if it has `changed` what a view shows.
fn publish(shared: &Shared, request: Request, text: u64, chunk: Chunk, changed: bool) {
    let mut state = shared.state.lock().unwrap();
    if state.text_version(request.file) != text {
        return;
    }
    let ready = chunk.syntax_ready;
    state.publish(chunk);
    if changed && state.wanted.contains(&request) {
        shared.generation.fetch_add(1, Ordering::Release);
        if ready {
            shared.published.notify_all();
        }
        if let Some(wake) = &state.wake {
            wake.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_viewport_chunk_is_pinned_only_while_requested() {
        let mut state = State::default();
        state.wanted.push(Request {
            file: 0,
            start: 0,
            end: 128,
        });
        state.publish(Chunk {
            raw: 0..128,
            ends: Vec::new(),
            spans: Vec::with_capacity(CACHE_BYTES / std::mem::size_of::<SyntaxRange>() + 1),
            scopes: Vec::new(),
            inline: Arc::default(),
            syntax_ready: true,
            stale: AtomicBool::new(false),
            colors: Mutex::default(),
        });
        assert!(state.chunks.bytes > CACHE_BYTES);
        assert_eq!(state.chunks.len(), 1);
        state.wanted = vec![Request {
            file: 0,
            start: 128,
            end: 256,
        }];
        state.publish(Chunk {
            raw: 128..256,
            ends: Vec::new(),
            spans: Vec::new(),
            scopes: Vec::new(),
            inline: Arc::default(),
            syntax_ready: true,
            stale: AtomicBool::new(false),
            colors: Mutex::default(),
        });
        assert_eq!(state.chunks.bytes, 0);
        assert_eq!(state.chunks.len(), 1);
        assert!(state.chunks.contains_key(&128));
    }
}
