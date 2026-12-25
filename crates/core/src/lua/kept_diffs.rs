//! The diffs that UIs elsewhere show.
//!
//! Such a UI gets a diff without most of its text. The session keeps the whole
//! one until the UI closes it, to send that text and to change what the user
//! selects in it.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use smelt_transcript::diff::{Diff, DiffView, ViewData};

/// Indexed bytes to keep for UIs that never say that they closed a diff. The
/// diffs used longest ago go first.
const KEPT_BYTES: usize = 64 * 1024 * 1024;

/// A diff on its way to a UI.
#[derive(Serialize, Deserialize)]
pub(super) struct SentDiff {
    /// What the session keeps it as.
    pub id: Arc<str>,
    pub root: Option<PathBuf>,
    pub view: ViewData,
}

/// The same diff on its way back, with the folds that the user opened.
#[derive(Serialize, Deserialize)]
pub(super) struct ShownDiff {
    pub id: Arc<str>,
    pub open: HashSet<usize>,
}

#[derive(Clone)]
struct Kept {
    id: Arc<str>,
    diff: Arc<Diff>,
    context: usize,
    root: Option<Arc<Path>>,
}

/// The kept diffs, the one used last at the end.
#[derive(Default)]
pub(crate) struct KeptDiffs(Mutex<VecDeque<Kept>>);

impl KeptDiffs {
    /// Keep the diff of `view` until its [`release`](Self::release), and return
    /// its ID.
    pub(super) fn keep(&self, view: &DiffView, root: Option<Arc<Path>>) -> Arc<str> {
        let mut all = self.0.lock().unwrap();
        let id: Arc<str> = smelt_llm::random_uuid().to_string().into();
        all.push_back(Kept {
            id: Arc::clone(&id),
            diff: Arc::clone(&view.diff),
            context: view.context(),
            root,
        });
        let mut bytes: usize = all.iter().map(|kept| kept.diff.indexed_bytes()).sum();
        while bytes > KEPT_BYTES && all.len() > 1 {
            bytes -= all.pop_front().map_or(0, |kept| kept.diff.indexed_bytes());
        }
        id
    }

    pub(super) fn release(&self, id: &str) {
        self.0.lock().unwrap().retain(|kept| *kept.id != *id);
    }

    fn get(&self, id: &str) -> Result<Kept, String> {
        let mut all = self.0.lock().unwrap();
        let at = all.iter().position(|kept| *kept.id == *id);
        let kept = at.and_then(|at| all.remove(at));
        let kept = kept.ok_or("the session no longer has this diff; refresh it")?;
        all.push_back(kept.clone());
        Ok(kept)
    }

    pub(super) fn diff(&self, id: &str) -> Result<Arc<Diff>, String> {
        self.get(id).map(|kept| kept.diff)
    }

    /// What the UI shows of a kept diff, and its repository.
    pub(super) fn view(&self, shown: &ShownDiff) -> Result<(DiffView, Option<Arc<Path>>), String> {
        let kept = self.get(&shown.id)?;
        let view = DiffView::new(kept.diff, kept.context).with_open_folds(&shown.open);
        Ok((view, kept.root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_diffs_used_last_stay_within_the_budget() {
        let kept = KeptDiffs::default();
        let lines = 400_000;
        let patch = format!(
            "diff --git a/a b/a\n@@ -0,0 +1,{lines} @@\n{}",
            "+0123456789\n".repeat(lines)
        );
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        assert!(view.diff.indexed_bytes() > KEPT_BYTES / 4);
        let used = kept.keep(&view, None);
        let unused = kept.keep(&view, None);
        for _ in 0..3 {
            kept.keep(&view, None);
            assert!(kept.diff(&used).is_ok());
        }
        assert!(kept.diff(&unused).unwrap_err().contains("refresh"));
        kept.release(&used);
        assert!(kept.diff(&used).is_err());
    }
}
