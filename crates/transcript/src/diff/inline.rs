//! Viewport-only inline comparisons. Replacement runs are indexed once, so a
//! seek into a million-line replacement never walks or aligns the whole run.

use std::ops::Range;
use std::time::{Duration, Instant};

use super::{Diff, Kind};
use crate::content::highlight::diff::diff_inline::{
    align_changed_lines_deadline, inline_highlights_for_pair_deadline, LineAlignment,
    MAX_LINE_ALIGNMENT_LINES,
};
use crate::content::highlight::diff::DiffByteRange;
use smelt_buffer::text::display_text;

const ALIGN_BYTES: usize = 8192;
const PAIR_BYTES: usize = 8192;
// Tests and harness snapshots compare highlights, so scheduler load must not
// decide whether a row gets word-level or whole-line ranges.
const WORK_BUDGET: Duration = if cfg!(any(test, feature = "harness")) {
    Duration::from_secs(5)
} else {
    Duration::from_millis(5)
};

#[derive(Debug)]
pub(super) struct ChangeBlock {
    old: Range<usize>,
    new: Range<usize>,
}

impl ChangeBlock {
    /// Its first raw line.
    pub(super) fn start(&self) -> usize {
        self.old.start
    }

    /// The same block after raw line `from` became line `to`.
    pub(super) fn moved(&self, from: usize, to: usize) -> Self {
        let moved = |range: &Range<usize>| range.start - from + to..range.end - from + to;
        Self {
            old: moved(&self.old),
            new: moved(&self.new),
        }
    }
}

#[derive(Debug)]
pub(super) struct InlineRow {
    pub raw: usize,
    pub ranges: Vec<DiffByteRange>,
}

impl Diff {
    pub(super) fn index_changes(&mut self) {
        self.changes.clear();
        let mut old: Option<Range<usize>> = None;
        let mut new: Option<Range<usize>> = None;
        for raw in 0..=self.lines.len() {
            let kind = self.lines.get(raw).map(|line| line.kind);
            if kind == Some(Kind::Meta)
                && self
                    .source(raw)
                    .is_some_and(|text| text.starts_with("\\ No newline"))
            {
                continue;
            }
            if !matches!(kind, Some(Kind::Add | Kind::Delete))
                || (kind == Some(Kind::Delete) && new.is_some())
            {
                if let (Some(old), Some(new)) = (old.take(), new.take()) {
                    self.changes.push(ChangeBlock { old, new });
                }
            }
            match kind {
                Some(Kind::Delete) => old.get_or_insert(raw..raw).end = raw + 1,
                Some(Kind::Add) if old.is_some() => new.get_or_insert(raw..raw).end = raw + 1,
                _ => {}
            }
        }
    }
}

pub(super) fn rows(
    diff: &Diff,
    wanted: Range<usize>,
    cancelled: impl Fn() -> bool,
) -> Option<Vec<InlineRow>> {
    rows_with_budget(diff, wanted, cancelled, WORK_BUDGET)
}

fn rows_with_budget(
    diff: &Diff,
    wanted: Range<usize>,
    cancelled: impl Fn() -> bool,
    work_budget: Duration,
) -> Option<Vec<InlineRow>> {
    let first = diff
        .changes
        .partition_point(|block| block.new.end <= wanted.start);
    let mut rows = Vec::new();
    for block in diff.changes[first..]
        .iter()
        .take_while(|block| block.old.start < wanted.end)
    {
        if cancelled() {
            return None;
        }
        let mut left = ALIGN_BYTES;
        let mut texts = |lines: &Range<usize>| -> Option<Vec<_>> {
            let texts = lines.clone().map(|raw| {
                let text = diff.source(raw)?;
                left = left.checked_sub(text.len())?;
                Some(display_text(text))
            });
            texts.collect()
        };
        let small = block.old.len() + block.new.len() <= MAX_LINE_ALIGNMENT_LINES;
        let small = small.then(|| Some((texts(&block.old)?, texts(&block.new)?)));
        let pairs: Vec<_> = if let Some((old, new)) = small.flatten() {
            align_changed_lines_deadline(
                &old.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
                &new.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
                Some(Instant::now() + work_budget),
            )
            .into_iter()
            .map(|pair| match pair {
                LineAlignment::Pair { old, new } => {
                    (Some(block.old.start + old), Some(block.new.start + new))
                }
                LineAlignment::OldOnly(old) => (Some(block.old.start + old), None),
                LineAlignment::NewOnly(new) => (None, Some(block.new.start + new)),
            })
            .collect()
        } else {
            // Large runs use positional pairing, but allocate only viewport pairs.
            (block.old.start.max(wanted.start)..block.new.end.min(wanted.end))
                .filter_map(|raw| {
                    if block.old.contains(&raw) {
                        let new = block.new.start + raw - block.old.start;
                        Some((Some(raw), block.new.contains(&new).then_some(new)))
                    } else if block.new.contains(&raw) {
                        let old = block.old.start + raw - block.new.start;
                        let old = block.old.contains(&old).then_some(old);
                        if old.is_some_and(|old| wanted.contains(&old)) {
                            None
                        } else {
                            Some((old, Some(raw)))
                        }
                    } else {
                        None
                    }
                })
                .collect()
        };
        for (old, new) in pairs {
            if cancelled() {
                return None;
            }
            if !old.is_some_and(|raw| wanted.contains(&raw))
                && !new.is_some_and(|raw| wanted.contains(&raw))
            {
                continue;
            }
            let text = |raw: Option<usize>| raw.map_or(Some(""), |raw| diff.source(raw));
            let (Some(old_text), Some(new_text)) = (text(old), text(new)) else {
                continue;
            };
            // Extremely long lines retain their row emphasis. Bound both the
            // comparison input and its deadline, not just the number of rows.
            if old_text.len() + new_text.len() > PAIR_BYTES {
                continue;
            }
            let (old_ranges, new_ranges) = inline_highlights_for_pair_deadline(
                &display_text(old_text),
                &display_text(new_text),
                Instant::now() + work_budget,
            );
            for (raw, ranges) in [(old, old_ranges), (new, new_ranges)] {
                if let Some(raw) = raw.filter(|raw| wanted.contains(raw)) {
                    if !ranges.is_empty() {
                        rows.push(InlineRow { raw, ranges });
                    }
                }
            }
        }
    }
    rows.sort_unstable_by_key(|row| row.raw);
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_alignment_skips_inserted_lines_and_pairs_across_no_newline_markers() {
        let diff = Diff::parse("diff --git a/main.rs b/main.rs\n@@ -1,2 +1,3 @@\n-let count = 41;\n-return count;\n+log!(\"start\");\n+let count = 42;\n+return count;\n".into());
        // Check alignment independently of the UI deadline and scheduler load.
        let work_budget = Duration::from_secs(5);
        let actual = rows_with_budget(&diff, 0..7, || false, work_budget).unwrap();
        assert_eq!(
            actual.iter().map(|row| row.raw).collect::<Vec<_>>(),
            [2, 4, 5]
        );
        let (old, new) = inline_highlights_for_pair_deadline(
            "let count = 41;",
            "let count = 42;",
            Instant::now() + work_budget,
        );
        assert_eq!(actual[0].ranges, old);
        assert_eq!(actual[2].ranges, new);
        let fallback = rows_with_budget(&diff, 0..7, || false, Duration::ZERO).unwrap();
        assert_eq!(
            fallback.iter().map(|row| row.raw).collect::<Vec<_>>(),
            [2, 3, 4, 5, 6]
        );
        let diff = Diff::parse("diff --git a/main.rs b/main.rs\n@@ -1 +1 @@\n-let count = 41;\n\\ No newline at end of file\n+let count = 42;\n\\ No newline at end of file\n".into());
        let actual = rows_with_budget(&diff, 0..6, || false, work_budget).unwrap();
        assert_eq!(actual.iter().map(|row| row.raw).collect::<Vec<_>>(), [2, 4]);
        assert_eq!(actual[0].ranges, old);
        assert_eq!(actual[1].ranges, new);
    }

    #[test]
    fn million_line_replacements_only_compare_requested_pairs_and_can_cancel() {
        let count = 500_000;
        let patch = format!("diff --git a/main.rs b/main.rs\n@@ -1,{count} +1,{count} @@\n")
            + &"-let answer = old_value;\n".repeat(count)
            + &"+let answer = new_value;\n".repeat(count);
        let diff = Diff::parse(patch);
        assert_eq!(diff.changes.len(), 1);
        for wanted in [2..42, count - 10..count + 30, 2 * count - 38..2 * count + 2] {
            let calls = std::cell::Cell::new(0);
            let actual = rows(&diff, wanted.clone(), || {
                calls.set(calls.get() + 1);
                false
            })
            .unwrap();
            assert_eq!(actual.len(), wanted.len());
            assert!(actual.iter().all(|row| wanted.contains(&row.raw)));
            assert!(
                calls.get() <= wanted.len() + 1,
                "offscreen pair comparisons: {}",
                calls.get()
            );
        }
        assert!(rows(&diff, 2..42, || true).is_none());
        assert!(rows(&diff, 0..2, || false).unwrap().is_empty());
    }

    #[test]
    fn very_long_lines_keep_row_emphasis_without_expensive_inline_comparisons() {
        let text = "界".repeat(PAIR_BYTES);
        let diff = Diff::parse(format!(
            "diff --git a/main.rs b/main.rs\n@@ -1 +1 @@\n-{text} old\n+{text} new\n"
        ));
        assert!(rows(&diff, 0..4, || false).unwrap().is_empty());
    }
}
