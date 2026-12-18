//! What a search sees of an index: the entries outside nested projects that
//! the functions of `smelt.files.filter` keep. Each path is judged once, so
//! typing in a picker runs no function again.

use super::{FileEntry, ItemKind, ProjectSnapshot, SearchSource};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) type IndexKey = (PathBuf, SearchSource);

/// How many paths to judge between looks at the clock.
const BATCH: usize = 256;

/// An indexed path for the filters to judge.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub path: String,
    pub kind: ItemKind,
    visible: bool,
}

/// Paths of one project for the filters to judge, parents first.
#[derive(Debug)]
pub struct Batch {
    pub root: PathBuf,
    ids: Vec<u64>,
    files: Vec<Candidate>,
    error: Option<String>,
}

impl Batch {
    /// Ask `keeps` about each path, except inside a directory it hides. A
    /// path it fails on stays visible.
    pub fn judge<E: ToString>(
        &mut self,
        mut keeps: impl FnMut(&Path, &Candidate) -> Result<bool, E>,
    ) {
        let mut hidden_dirs: Vec<String> = Vec::new();
        for file in &mut self.files {
            file.visible = !hidden_dirs.iter().any(|dir| file.path.starts_with(dir))
                && keeps(&self.root, file).unwrap_or_else(|error| {
                    self.error.get_or_insert_with(|| error.to_string());
                    true
                });
            if !file.visible && file.kind == ItemKind::Dir {
                hidden_dirs.push(format!("{}/", file.path));
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Filters {
    /// Ids of the functions in force. Other ids make every verdict stale.
    ids: Vec<u64>,
    /// Whether each judged path is visible, by project.
    verdicts: HashMap<PathBuf, HashMap<String, bool>>,
    views: HashMap<IndexKey, View>,
    /// A batch is out, so a filter that searches files starts no other.
    judging: bool,
    failed: bool,
}

/// How far the entries of one scan are judged, and what is left of them.
#[derive(Debug)]
struct View {
    entries: Arc<Vec<FileEntry>>,
    judged: usize,
    /// Of an earlier scan until `current`.
    shown: Shown,
    current: bool,
}

#[derive(Clone, Debug, Default)]
struct Shown {
    entries: Arc<Vec<FileEntry>>,
    files: usize,
}

impl Filters {
    pub(super) fn new(ids: Vec<u64>) -> Self {
        Self {
            ids,
            ..Self::default()
        }
    }

    pub(super) fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// Git searches list every tracked file.
    fn apply_to(&self, source: SearchSource) -> bool {
        !self.ids.is_empty() && source != SearchSource::Git
    }

    /// The view of `key` after its scan found `entries`, moved past the
    /// entries with a verdict. What is inside a hidden directory is hidden
    /// with it.
    fn advance(&mut self, key: &IndexKey, entries: &Arc<Vec<FileEntry>>) -> &mut View {
        let filtering = self.apply_to(key.1);
        let view = self.views.entry(key.clone()).or_insert_with(|| View {
            entries: Arc::clone(entries),
            judged: 0,
            shown: Shown::default(),
            current: false,
        });
        if !Arc::ptr_eq(&view.entries, entries) {
            view.entries = Arc::clone(entries);
            view.judged = 0;
            view.current = false;
        }
        if !filtering {
            view.judged = entries.len();
        }
        let verdicts = self.verdicts.entry(key.0.clone()).or_default();
        while let Some(entry) = entries.get(view.judged) {
            if !verdicts.contains_key(&entry.path) {
                let hides = |dir| verdicts.get(dir) == Some(&false);
                let mut parents = entry
                    .path
                    .match_indices('/')
                    .map(|(at, _)| &entry.path[..at]);
                if !parents.any(hides) {
                    break;
                }
                verdicts.insert(entry.path.clone(), false);
            }
            view.judged += 1;
        }
        view
    }

    /// The next of `entries` without a verdict. Hand it back to `record`.
    pub(super) fn next_batch(
        &mut self,
        key: &IndexKey,
        entries: &Arc<Vec<FileEntry>>,
    ) -> Option<Batch> {
        if self.judging || !self.apply_to(key.1) {
            return None;
        }
        let judged = self.advance(key, entries).judged;
        let verdicts = &self.verdicts[&key.0];
        let files: Vec<_> = entries[judged..]
            .iter()
            .filter(|entry| !verdicts.contains_key(&entry.path))
            .take(BATCH)
            .map(|entry| Candidate {
                path: entry.path.clone(),
                kind: entry.kind,
                visible: true,
            })
            .collect();
        self.judging = !files.is_empty();
        self.judging.then(|| Batch {
            root: key.0.clone(),
            ids: self.ids.clone(),
            files,
            error: None,
        })
    }

    /// Remember the verdicts of `batch`. Returns the error to report: the
    /// first one since the filters changed.
    pub(super) fn record(&mut self, batch: Batch) -> Option<String> {
        if batch.ids != self.ids {
            return None;
        }
        self.judging = false;
        let verdicts = self.verdicts.entry(batch.root).or_default();
        verdicts.extend(
            batch
                .files
                .into_iter()
                .map(|file| (file.path, file.visible)),
        );
        let error = batch.error.filter(|_| !self.failed);
        self.failed |= error.is_some();
        error
    }

    /// What a search of `key` sees of `snapshot`, without the projects
    /// `nested` in it. Until every entry is judged, that is the earlier view,
    /// and the snapshot counts as scanning.
    pub(super) fn view(
        &mut self,
        key: &IndexKey,
        mut snapshot: ProjectSnapshot,
        nested: &[PathBuf],
    ) -> ProjectSnapshot {
        let filtering = self.apply_to(key.1);
        if !filtering && nested.is_empty() {
            return snapshot;
        }
        let view = self.advance(key, &snapshot.entries);
        let judging = view.judged < view.entries.len();
        if !judging && !view.current {
            let verdicts = &self.verdicts[&key.0];
            let shown: Vec<_> = snapshot
                .entries
                .iter()
                .filter(|entry| !filtering || verdicts[&entry.path])
                .filter(|entry| {
                    nested.is_empty() || {
                        let path = key.0.join(&entry.path);
                        !nested.iter().any(|child| path.starts_with(child))
                    }
                })
                .cloned()
                .collect();
            let view = self.views.get_mut(key).expect("advance made the view");
            view.shown = Shown {
                files: shown.iter().filter(|e| e.kind == ItemKind::File).count(),
                entries: Arc::new(shown),
            };
            view.current = true;
        }
        let shown = self.views[key].shown.clone();
        snapshot.files = shown.files;
        snapshot.dirs = shown.entries.len() - shown.files;
        snapshot.entries = shown.entries;
        snapshot.nested = Arc::from(nested);
        snapshot.scanning |= judging;
        snapshot.judging = judging;
        snapshot
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        self.verdicts.retain(|root, _| keep(root));
        self.views.retain(|(root, _), _| keep(root));
    }
}
