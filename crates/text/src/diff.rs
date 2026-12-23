//! An inline diff: the runs that show one text turned into another.

use similar::{DiffOp, TextDiff};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    Keep,
    Delete,
    Insert,
}

/// A stretch of text that both texts share, or that the new one deletes or
/// inserts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRun {
    pub kind: RunKind,
    pub text: String,
}

/// Texts this short together compare in well under a millisecond of work. A
/// time limit would only make their diff depend on how busy the machine is.
const ALWAYS_EXACT_BYTES: usize = 1024;

/// The runs that turn `old` into `new`, in reading order, a deletion before
/// the insertion that replaces it. Keeping the kept and deleted runs gives
/// `old`; keeping the kept and inserted runs gives `new`. Compares words,
/// then narrows each replaced stretch to the graphemes that differ, so a
/// fixed typo shows as its changed letters.
pub fn inline_diff(old: &str, new: &str) -> Vec<DiffRun> {
    let mut config = TextDiff::configure();
    if old.len() + new.len() > ALWAYS_EXACT_BYTES {
        // This runs on the UI thread. A coarser edit is preferable to blocking input.
        config.timeout(Duration::from_millis(10));
    }
    let diff = config.diff_words(old, new);
    let old_words: Vec<&str> = diff.iter_old_slices().collect();
    let new_words: Vec<&str> = diff.iter_new_slices().collect();
    let mut runs = Vec::new();
    for op in diff.ops() {
        let old_text = old_words[op.old_range()].concat();
        let new_text = new_words[op.new_range()].concat();
        match op {
            DiffOp::Equal { .. } => push(&mut runs, RunKind::Keep, &old_text),
            DiffOp::Delete { .. } => push(&mut runs, RunKind::Delete, &old_text),
            DiffOp::Insert { .. } => push(&mut runs, RunKind::Insert, &new_text),
            DiffOp::Replace { .. } => {
                let (prefix, suffix) = common_ends(&old_text, &new_text);
                push(&mut runs, RunKind::Keep, &old_text[..prefix]);
                push(
                    &mut runs,
                    RunKind::Delete,
                    &old_text[prefix..old_text.len() - suffix],
                );
                push(
                    &mut runs,
                    RunKind::Insert,
                    &new_text[prefix..new_text.len() - suffix],
                );
                push(
                    &mut runs,
                    RunKind::Keep,
                    &old_text[old_text.len() - suffix..],
                );
            }
        }
    }
    runs
}

/// Append `text` to `runs`, joined to the last run when it is of `kind`.
fn push(runs: &mut Vec<DiffRun>, kind: RunKind, text: &str) {
    if text.is_empty() {
        return;
    }
    match runs.last_mut() {
        Some(last) if last.kind == kind => last.text.push_str(text),
        _ => runs.push(DiffRun {
            kind,
            text: text.to_string(),
        }),
    }
}

/// The byte lengths of the graphemes `a` and `b` share at their start and
/// at their end, without overlapping.
fn common_ends(a: &str, b: &str) -> (usize, usize) {
    let prefix: usize = a
        .graphemes(true)
        .zip(b.graphemes(true))
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len())
        .sum();
    let suffix = a[prefix..]
        .graphemes(true)
        .rev()
        .zip(b[prefix..].graphemes(true).rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len())
        .sum();
    (prefix, suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(runs: &[DiffRun]) -> String {
        runs.iter()
            .map(|run| match run.kind {
                RunKind::Keep => run.text.clone(),
                RunKind::Delete => format!("[-{}-]", run.text),
                RunKind::Insert => format!("{{+{}+}}", run.text),
            })
            .collect()
    }

    #[test]
    fn replaced_words_narrow_to_the_graphemes_that_differ() {
        let runs = inline_diff("pleas updaet the tets", "please update the tests");
        assert_eq!(show(&runs), "pleas{+e+} upda[-et-]{+te+} the te{+s+}ts");
    }

    #[test]
    fn an_addition_is_one_inserted_run() {
        let runs = inline_diff(
            "rename getOrder to",
            "rename getOrder to fetchOrder in order.go",
        );
        assert_eq!(show(&runs), "rename getOrder to{+ fetchOrder in order.go+}");
    }

    #[test]
    fn runs_rebuild_both_texts() {
        let (old, new) = ("e\u{301}tait la 中文 ok", "était le 中国 ok!");
        let runs = inline_diff(old, new);
        let side = |skip: RunKind| -> String {
            runs.iter()
                .filter(|run| run.kind != skip)
                .map(|run| run.text.as_str())
                .collect()
        };
        assert_eq!(side(RunKind::Insert), old);
        assert_eq!(side(RunKind::Delete), new);
    }
}
