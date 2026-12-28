//! Text of a diff that comes after the diff itself.
//!
//! Another process sends a diff without the text of most of its lines (see
//! [`data`](super::data)). Everything else about them is known at once, so rows,
//! folds and hunks never move. Views ask for the lines near what they show, and
//! a [`TextLoader`] gets those first.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use smelt_buffer::document::{TextStatus, ViewId};

use super::syntax::SyntaxCache;
use super::{Diff, DiffView};

/// The most lines to ask for at once. They about fill an answer, so a slow
/// connection needs few round trips, and those a view asks for meanwhile do not
/// wait long.
const REQUEST_LINES: usize = 4096;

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
    sought: Mutex<Sought>,
}

/// The text that something waits for, such as a search or a copy.
#[derive(Debug, Default)]
struct Sought {
    views: BTreeMap<ViewId, SoughtLines>,
    /// No more text comes.
    ended: bool,
}

#[derive(Debug)]
struct SoughtLines {
    /// The raw lines left, first to last.
    lines: VecDeque<Range<usize>>,
    /// Getting them failed.
    failed: bool,
}

impl LateText {
    /// For a diff of `lines` raw lines. `rest` gives those outside closed folds.
    pub fn new(lines: usize, rest: impl Iterator<Item = Range<usize>>) -> Self {
        Self {
            lines: std::iter::repeat_with(OnceLock::new).take(lines).collect(),
            rest: Mutex::new(rest.collect()),
            sought: Mutex::default(),
        }
    }

    pub fn seek(&self, view: ViewId, lines: VecDeque<Range<usize>>) {
        let mut sought = self.sought.lock().unwrap();
        let failed = sought.ended;
        sought.views.insert(view, SoughtLines { lines, failed });
    }

    pub fn release(&self, view: ViewId) {
        self.sought.lock().unwrap().views.remove(&view);
    }

    pub fn get(&self, raw: usize) -> Option<&str> {
        self.lines.get(raw)?.get().map(AsRef::as_ref)
    }
}

impl Diff {
    /// The first lines of `ranges` without their text, as many as one request
    /// may name.
    fn missing(&self, ranges: impl IntoIterator<Item = Range<usize>>) -> Vec<Range<usize>> {
        let raws = ranges.into_iter().flatten();
        let missing = raws.filter(|&raw| self.source(raw).is_none());
        let mut runs: Vec<Range<usize>> = Vec::new();
        for raw in missing.take(REQUEST_LINES) {
            match runs.last_mut().filter(|run| run.end == raw) {
                Some(run) => run.end += 1,
                None => runs.push(raw..raw + 1),
            }
        }
        runs
    }

    /// The first lines of `rest` without their text. Drops what comes before
    /// them from it.
    fn missing_rest(&self, rest: &mut VecDeque<Range<usize>>) -> Vec<Range<usize>> {
        let missing = self.missing(rest.iter().cloned());
        let first = missing.first().map_or(usize::MAX, |run| run.start);
        while rest.pop_front_if(|lines| lines.end <= first).is_some() {}
        if let Some(lines) = rest.front_mut() {
            lines.start = first;
        }
        missing
    }

    pub(super) fn sought_text(&self, view: ViewId) -> TextStatus {
        let Some(late) = &self.late else {
            return TextStatus::Here;
        };
        let mut sought = late.sought.lock().unwrap();
        let Some(sought) = sought.views.get_mut(&view) else {
            return TextStatus::Here;
        };
        if self.missing_rest(&mut sought.lines).is_empty() {
            TextStatus::Here
        } else if sought.failed {
            TextStatus::Unavailable
        } else {
            TextStatus::Coming
        }
    }

    /// The next lines that something waits for.
    fn missing_sought(&self, late: &LateText) -> Vec<Range<usize>> {
        let mut sought = late.sought.lock().unwrap();
        let mut waiting = sought.views.values_mut().filter(|sought| !sought.failed);
        waiting
            .find_map(|sought| {
                let missing = self.missing_rest(&mut sought.lines);
                (!missing.is_empty()).then_some(missing)
            })
            .unwrap_or_default()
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

    /// The raw lines to get next: what a window shows, then what something waits
    /// for, then what a window may show soon, then the rest of a shown diff.
    /// `None` once no view is left.
    pub fn wanted(&self) -> Option<Vec<Range<usize>>> {
        let (diff, syntax) = (self.diff.upgrade()?, self.syntax.upgrade()?);
        let Some(late) = &diff.late else {
            return Some(Vec::new());
        };
        let (visible, prefetch) = syntax.requested();
        let shown = !visible.is_empty();
        let mut wanted = diff.missing(visible);
        if wanted.is_empty() {
            wanted = diff.missing_sought(late);
        }
        if wanted.is_empty() {
            wanted = diff.missing(prefetch);
        }
        if wanted.is_empty() && shown {
            wanted = diff.missing_rest(&mut late.rest.lock().unwrap());
        }
        Some(wanted)
    }

    /// The `wanted` lines did not come, so nothing waits for them any longer.
    /// Once this `ended`, no others come either.
    pub fn fail(&self, ended: bool) {
        let (Some(diff), Some(syntax)) = (self.diff.upgrade(), self.syntax.upgrade()) else {
            return;
        };
        let Some(late) = &diff.late else {
            return;
        };
        let mut sought = late.sought.lock().unwrap();
        sought.ended |= ended;
        for sought in sought.views.values_mut() {
            sought.failed = true;
        }
        drop(sought);
        syntax.wake_views();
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
        window.wait_ready(smelt_test_support::wait::deadline());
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
    fn many_small_hunks_share_a_request() {
        let hunks: String = (0..5000)
            .map(|n| {
                let line = n * 100 + 1;
                let text = "text ".repeat(20);
                format!("@@ -{line},2 +{line},2 @@\n same\n-{text}\n+{text}{n}\n")
            })
            .collect();
        let patch = format!("diff --git a/a.txt b/a.txt\n{hunks}");
        let whole = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let view = Arc::new(DiffView::from_data(whole.to_data().unwrap()));
        let loader = view.loader();
        let window = RowView::new(view.clone());
        show(&window, 0..40);
        let answers = std::iter::from_fn(|| Some(get(&loader, &whole)));
        let answers = answers.take_while(|wanted| !wanted.is_empty()).count();
        assert!((1..=10).contains(&answers), "{answers}");
        let last = whole.diff.lines.len() - 1;
        assert_eq!(view.diff.source(last), whole.diff.source(last));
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
