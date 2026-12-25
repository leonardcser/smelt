//! Text of a diff that comes after the diff itself.
//!
//! Another process sends a diff without the text of most of its lines (see
//! [`data`](super::data)). Everything else about them is known at once, so rows,
//! folds and hunks never move. Views ask for the lines near what they show, and
//! a [`TextLoader`] gets those first.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::syntax::SyntaxCache;
use super::{Diff, DiffView};

/// The most lines to get at once, so that those a view asks for meanwhile do not
/// wait long.
const REQUEST_LINES: usize = 1024;

/// Where the text of a line is in its patch, unless it comes later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    start: usize,
    end: usize,
}

impl Place {
    /// The text comes later.
    pub const LATE: Self = Self {
        start: usize::MAX,
        end: usize::MAX,
    };

    pub fn new(range: Range<usize>) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }

    pub fn range(self) -> Option<Range<usize>> {
        (self != Self::LATE).then_some(self.start..self.end)
    }

    /// The same text after `bytes` were put before the patch.
    pub fn moved(self, bytes: usize) -> Self {
        self.range().map_or(Self::LATE, |range| {
            Self::new(range.start + bytes..range.end + bytes)
        })
    }
}

#[derive(Debug)]
pub(super) struct LateText {
    /// The text by raw line. That of a line that came with the diff stays empty.
    lines: Vec<OnceLock<Box<str>>>,
    /// The raw lines to get even if no view asks for them, first to last.
    rest: Mutex<VecDeque<Range<usize>>>,
}

impl LateText {
    /// For a diff of `lines` raw lines. `rest` gives those outside closed folds.
    pub fn new(lines: usize, rest: impl Iterator<Item = Range<usize>>) -> Self {
        Self {
            lines: std::iter::repeat_with(OnceLock::new).take(lines).collect(),
            rest: Mutex::new(rest.collect()),
        }
    }

    pub fn get(&self, raw: usize) -> Option<&str> {
        self.lines.get(raw)?.get().map(AsRef::as_ref)
    }
}

impl Diff {
    /// The runs of `lines` without their text, at most `limit` lines.
    fn missing(&self, lines: Range<usize>, limit: usize) -> Vec<Range<usize>> {
        let mut runs: Vec<Range<usize>> = Vec::new();
        for raw in lines.filter(|&raw| self.source(raw).is_none()).take(limit) {
            match runs.last_mut().filter(|run| run.end == raw) {
                Some(run) => run.end += 1,
                None => runs.push(raw..raw + 1),
            }
        }
        runs
    }

    /// The same for several ranges.
    fn missing_in(&self, ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
        let mut left = REQUEST_LINES;
        let mut runs = Vec::new();
        for range in ranges {
            let found = self.missing(range, left);
            left -= found.iter().map(ExactSizeIterator::len).sum::<usize>();
            runs.extend(found);
        }
        runs
    }

    /// The next lines that no view asks for.
    fn missing_rest(&self) -> Vec<Range<usize>> {
        let Some(late) = &self.late else {
            return Vec::new();
        };
        let mut rest = late.rest.lock().unwrap();
        while let Some(next) = rest.front_mut() {
            let missing = self.missing(next.clone(), REQUEST_LINES);
            if let Some(first) = missing.first() {
                next.start = first.start;
                return missing;
            }
            rest.pop_front();
        }
        Vec::new()
    }
}

/// Gets the text that a diff came without. It does not keep the diff alive.
#[derive(Clone, Debug)]
pub struct TextLoader {
    diff: Weak<Diff>,
    syntax: Weak<SyntaxCache>,
}

impl TextLoader {
    pub(super) fn new(view: &DiffView) -> Self {
        Self {
            diff: Arc::downgrade(&view.diff),
            syntax: Arc::downgrade(&view.syntax),
        }
    }

    /// Wakes once [`wanted`](Self::wanted) may have changed.
    pub fn set_wake(&self, wake: crate::Wake) {
        if let Some(syntax) = self.syntax.upgrade() {
            syntax.set_loader(wake);
        }
    }

    /// The raw lines to get next: what a window shows, then what it may show
    /// soon, then the rest of a shown diff. `None` once no view is left.
    pub fn wanted(&self) -> Option<Vec<Range<usize>>> {
        let (diff, syntax) = (self.diff.upgrade()?, self.syntax.upgrade()?);
        if diff.late.is_none() {
            return Some(Vec::new());
        }
        let (visible, prefetch) = syntax.requested();
        let shown = !visible.is_empty();
        for ranges in [visible, prefetch] {
            let missing = diff.missing_in(ranges);
            if !missing.is_empty() {
                return Some(missing);
            }
        }
        Some(if shown {
            diff.missing_rest()
        } else {
            Vec::new()
        })
    }

    /// Take `text`, the first of the `wanted` lines, from [`Diff::text`].
    pub fn fill(&self, wanted: &[Range<usize>], text: &str) -> Result<(), String> {
        let (Some(diff), Some(syntax)) = (self.diff.upgrade(), self.syntax.upgrade()) else {
            return Ok(());
        };
        let late = diff.late.as_ref().ok_or("the diff has its text")?;
        let raws = wanted.iter().cloned().flatten();
        let mut filled = Vec::new();
        for (raw, line) in raws.zip(text.split('\n')) {
            let slot = late.lines.get(raw).filter(|_| diff.source(raw).is_none());
            if slot.is_some_and(|slot| slot.set(line.into()).is_ok()) {
                filled.push(raw);
            }
        }
        if filled.is_empty() {
            return Err("the session sent none of the lines".into());
        }
        syntax.text_came(&diff, &filled);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_buffer::document::{DocumentViewport, RowSource, RowView};
    use smelt_buffer::theme::Theme;

    /// Show `rows` of `view` until their syntax is ready.
    fn show(window: &RowView, rows: Range<u64>) {
        window.prepare(&DocumentViewport {
            cursor: Some(rows.start),
            width: 80,
            rows,
        });
        window.wait_ready(std::time::Instant::now() + std::time::Duration::from_secs(10));
    }

    fn get(loader: &TextLoader, whole: &DiffView) -> Vec<Range<usize>> {
        let wanted = loader.wanted().unwrap();
        if !wanted.is_empty() {
            let text = whole.diff.text(&wanted).unwrap();
            loader.fill(&wanted, &text).unwrap();
        }
        wanted
    }

    #[test]
    fn text_comes_for_shown_rows_first_and_for_closed_folds_once_they_open() {
        let added = 20_000;
        let patch = format!(
            "diff --git a/a.rs b/a.rs\n@@ -1,3001 +1,{} @@\n-/* old\n{}{} */\n",
            3000 + added,
            " let same = 1; // context\n".repeat(2999),
            "+let added = \"new\"; /* text */\n".repeat(added),
        );
        let whole = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let data = serde_json::to_string(&whole.to_data().unwrap()).unwrap();
        assert!(data.len() < 400_000, "{}", data.len());
        let view = Arc::new(DiffView::from_data(serde_json::from_str(&data).unwrap()));
        let total = view.snapshot().total_rows;
        assert_eq!(total, whole.snapshot().total_rows);
        let theme = Theme::default();
        let rows = |view: &DiffView, rows: Range<u64>| -> Vec<_> {
            let rows = view.rows(rows, &theme).into_iter();
            rows.map(|row| (row.text, row.spans)).collect()
        };
        let texts = |view: &DiffView| -> Vec<_> {
            let rows = rows(view, 0..u64::MAX).into_iter();
            rows.map(|(text, _)| text).collect()
        };

        let loader = view.loader();
        assert!(loader.wanted().unwrap().is_empty(), "no window shows it");
        let window = RowView::new(view.clone());
        let last = total - 40..total;
        show(&window, last.clone());
        let first = get(&loader, &whole);
        let end = whole.diff.lines.len();
        assert!(
            first.iter().all(|lines| lines.start > end - 200),
            "{first:?}"
        );
        show(&window, last.clone());
        let expected = RowView::new(Arc::new(whole.fork()));
        show(&expected, last.clone());
        assert_eq!(rows(&view, last.clone()), rows(&whole, last));
        while !get(&loader, &whole).is_empty() {}
        assert_eq!(texts(&view), texts(&whole));

        let fold = 6;
        assert_eq!(view.toggle_fold(fold), whole.toggle_fold(fold));
        assert_ne!(texts(&view), texts(&whole));
        let open = fold + 1000..fold + 1040;
        show(&window, open.clone());
        while !get(&loader, &whole).is_empty() {}
        assert_eq!(
            texts(&view)[open.start as usize..open.end as usize],
            texts(&whole)[open.start as usize..open.end as usize]
        );

        assert!(loader.fill(&first, "again").is_err());
        drop((window, view));
        assert!(loader.wanted().is_none());
    }
}
