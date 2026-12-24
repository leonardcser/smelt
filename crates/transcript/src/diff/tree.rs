//! Compact file-tree projection. Folder changes move node indices, never rendered
//! strings or syntax spans; only viewport rows are formatted and styled.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use smelt_buffer::buffer::{Span, SpanMeta};
use smelt_buffer::cell_width::text_width;
use smelt_buffer::document::{DocumentRow, DocumentSnapshot, DocumentViewport, RowSource};
use smelt_buffer::theme::{intern, HlGroup};

use super::{status_group, Diff, Section};
use crate::content::width::truncate_to_cells;

#[derive(Debug)]
struct Node {
    section: TreeSection,
    group: bool,
    separator: bool,
    /// Index of a commit row in [`TreeIndex::commits`].
    commit: Option<usize>,
    status: char,
    binary: bool,
    path: String,
    label: String,
    depth: usize,
    parent: Option<usize>,
    file: Option<usize>,
    first: usize,
    end: usize,
}

impl Node {
    fn is_directory(&self) -> bool {
        !self.group && !self.separator && self.file.is_none() && self.commit.is_none()
    }
}

#[derive(Debug)]
struct Counts {
    added: String,
    deleted: String,
    short_added: String,
    short_deleted: String,
}

impl Counts {
    fn new(added: u64, deleted: u64) -> Self {
        Self {
            added: if added == 0 {
                String::new()
            } else {
                format!("+{added}")
            },
            deleted: if deleted == 0 {
                String::new()
            } else {
                format!("-{deleted}")
            },
            short_added: if added == 0 {
                String::new()
            } else {
                format!("+{}", compact(added))
            },
            short_deleted: if deleted == 0 {
                String::new()
            } else {
                format!("-{}", compact(deleted))
            },
        }
    }
}

/// The counts and note that follow a row label, cut to fit the row.
struct Suffix<'a> {
    added: &'a str,
    deleted: &'a str,
    note: Option<&'a str>,
    width: usize,
}

impl<'a> Suffix<'a> {
    /// The suffix after a label of `label` cells in a row of `width`: full
    /// counts when they fit beside the label, else compact ones. None when
    /// there is nothing to show or the suffix alone fills the row.
    fn fit(counts: &'a Counts, note: Option<&'a str>, label: usize, width: usize) -> Option<Self> {
        let measure = |added: &'a str, deleted: &'a str| Self {
            added,
            deleted,
            note,
            width: [added, deleted, note.unwrap_or_default()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .map(|part| part.len() + 1)
                .sum(),
        };
        let full = measure(&counts.added, &counts.deleted);
        let suffix = if full.width > width.saturating_sub(label) {
            measure(&counts.short_added, &counts.short_deleted)
        } else {
            full
        };
        (suffix.width > 0 && suffix.width < width).then_some(suffix)
    }

    /// Append the suffix to `row`, which ends at cell `col`.
    fn push(&self, row: &mut DocumentRow, mut col: usize) -> usize {
        for (part, group) in [
            (self.added, "SmeltDiffAddCount"),
            (self.deleted, "SmeltDiffDeleteCount"),
            (self.note.unwrap_or_default(), "Comment"),
        ] {
            if !part.is_empty() {
                row.text.push(' ');
                row.text.push_str(part);
                row.spans
                    .push(span(col + 1, col + 1 + part.len(), intern(group)));
                col += 1 + part.len();
            }
        }
        col
    }
}

/// Line totals of a listed commit.
#[derive(Debug)]
struct CommitTotals {
    counts: Counts,
    note: Option<&'static str>,
}

#[derive(Debug)]
struct State {
    visible: Arc<Vec<usize>>,
    collapsed: HashSet<usize>,
    /// Line totals by [`TreeIndex::commits`] index, once known.
    commit_totals: HashMap<usize, CommitTotals>,
    width: usize,
    generation: u64,
}

impl State {
    fn reindex(&mut self, nodes: &[Node]) {
        let visible = Arc::make_mut(&mut self.visible);
        visible.clear();
        let mut index = 0;
        while index < nodes.len() {
            let node = &nodes[index];
            visible.push(index);
            index = if self.collapsed.contains(&index) {
                node.end
            } else {
                index + 1
            };
        }
        self.generation += 1;
    }

    fn row(&self, node: usize) -> Option<u64> {
        self.visible.binary_search(&node).ok().map(|row| row as u64)
    }
}

pub struct TreeNode {
    pub section: TreeSection,
    pub group: bool,
    pub children: bool,
    pub file: Option<usize>,
    /// The commit a commit row lists.
    pub commit: Option<CommitRow>,
    pub first: usize,
    pub end: usize,
    pub parent: Option<u64>,
    pub expanded: bool,
}

/// Immutable directory and count index, built with the snapshot off-thread.
#[derive(Debug)]
pub struct TreeIndex {
    nodes: Vec<Node>,
    files: Vec<usize>,
    /// Heading node of each section the tree lists, by [`TreeSection::slot`].
    groups: [Option<usize>; TreeSection::COUNT],
    directories: Vec<usize>,
    counts: Vec<Counts>,
    /// Every listed commit, in row order.
    commits: Vec<CommitRow>,
    visible: Arc<Vec<usize>>,
}

impl TreeIndex {
    /// The file sections of `diff`, followed by `commits`, each list under
    /// its own heading.
    pub fn new(diff: &Diff, commits: &[CommitSection]) -> Self {
        let mut nodes: Vec<Node> = Vec::new();
        let mut files = Vec::with_capacity(diff.files.len());
        let mut groups = [None; TreeSection::COUNT];
        let mut listed = Vec::new();
        let mut counts: Vec<_> = diff
            .files
            .iter()
            .map(|file| Counts::new(file.additions, file.deletions))
            .collect();
        counts.extend((0..TreeSection::COUNT).map(|_| Counts::new(0, 0)));
        let separator = |section, end| Node {
            section,
            group: false,
            separator: true,
            commit: None,
            status: ' ',
            binary: false,
            path: String::new(),
            label: String::new(),
            depth: 0,
            parent: None,
            file: None,
            first: 0,
            end,
        };
        for &file_section in diff.sections() {
            let section = TreeSection::Files(file_section);
            let start = diff
                .files
                .partition_point(|file| file.section < file_section);
            let end = diff
                .files
                .partition_point(|file| file.section <= file_section);
            if !nodes.is_empty() {
                nodes.push(separator(section, nodes.len() + 1));
            }
            let group = nodes.len();
            groups[section.slot()] = Some(group);
            nodes.push(Node {
                section,
                group: true,
                separator: false,
                commit: None,
                status: ' ',
                binary: false,
                path: String::new(),
                label: group_label(file_section.name(), end - start),
                depth: 0,
                parent: None,
                file: None,
                first: start,
                end: 0,
            });
            let (mut added, mut deleted) = (0, 0);
            let mut directories = HashMap::new();
            for (file, entry) in diff.files.iter().enumerate().take(end).skip(start) {
                added += entry.additions;
                deleted += entry.deletions;
                let mut parent = Some(group);
                let mut path = Vec::new();
                let mut parts = entry.raw_path.split(|byte| *byte == b'/').peekable();
                let mut depth = 1;
                while let Some(part) = parts.next() {
                    if !path.is_empty() {
                        path.push(b'/');
                    }
                    path.extend_from_slice(part);
                    if parts.peek().is_some() {
                        let node = *directories.entry(path.clone()).or_insert_with(|| {
                            let node = nodes.len();
                            nodes.push(Node {
                                section,
                                group: false,
                                separator: false,
                                commit: None,
                                status: ' ',
                                binary: false,
                                path: format!("{}\0{:x?}", section.name(), path),
                                label: label(&String::from_utf8_lossy(part)),
                                depth,
                                parent,
                                file: None,
                                first: file,
                                end: 0,
                            });
                            node
                        });
                        parent = Some(node);
                    } else {
                        files.push(nodes.len());
                        nodes.push(Node {
                            section,
                            group: false,
                            separator: false,
                            commit: None,
                            status: entry.status.chars().next().unwrap_or(' '),
                            binary: entry.binary,
                            path: String::new(),
                            label: label(&String::from_utf8_lossy(part)),
                            depth,
                            parent,
                            file: Some(file),
                            first: file,
                            end: nodes.len() + 1,
                        });
                        let mut ancestor = parent;
                        while let Some(index) = ancestor {
                            nodes[index].end = nodes.len();
                            ancestor = nodes[index].parent;
                        }
                    }
                    depth += 1;
                }
            }
            nodes[group].end = nodes.len();
            counts[diff.files.len() + section.slot()] = Counts::new(added, deleted);
        }
        for commit_section in commits {
            let section = TreeSection::Commits(commit_section.list);
            nodes.push(separator(section, nodes.len() + 1));
            let group = nodes.len();
            groups[section.slot()] = Some(group);
            nodes.push(Node {
                section,
                group: true,
                separator: false,
                commit: None,
                status: ' ',
                binary: false,
                path: String::new(),
                label: commit_section.label(),
                depth: 0,
                parent: None,
                file: None,
                first: 0,
                end: group + 1 + commit_section.commits.len(),
            });
            for commit in &commit_section.commits {
                let short = commit.id.get(..7).unwrap_or(&commit.id);
                nodes.push(Node {
                    section,
                    group: false,
                    separator: false,
                    commit: Some(listed.len()),
                    status: ' ',
                    binary: false,
                    path: String::new(),
                    label: format!("{short} {}", label(&commit.subject)),
                    depth: 1,
                    parent: Some(group),
                    file: None,
                    first: 0,
                    end: nodes.len() + 1,
                });
                listed.push(commit.clone());
            }
        }
        let mut directories: Vec<_> = (0..nodes.len())
            .filter(|index| nodes[*index].is_directory())
            .collect();
        directories.sort_unstable_by(|a, b| nodes[*a].path.cmp(&nodes[*b].path));
        Self {
            visible: Arc::new((0..nodes.len()).collect()),
            nodes,
            files,
            groups,
            directories,
            counts,
            commits: listed,
        }
    }

    fn group(&self, section: TreeSection) -> Option<usize> {
        self.groups[section.slot()]
    }

    fn directory(&self, key: &str) -> Option<usize> {
        self.directories
            .binary_search_by(|index| self.nodes[*index].path.as_str().cmp(key))
            .ok()
            .map(|index| self.directories[index])
    }
}

/// Which side of the upstream comparison a commit list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitList {
    /// Commits on `HEAD` that its upstream lacks.
    Unpushed,
    /// Commits on the upstream that `HEAD` lacks.
    Unpulled,
}

impl CommitList {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unpushed => "unpushed",
            Self::Unpulled => "unpulled",
        }
    }
}

/// The section a tree row belongs to: a file section of the diff, or a
/// commit list after them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeSection {
    Files(Section),
    Commits(CommitList),
}

impl TreeSection {
    const COUNT: usize = 5;

    /// Dense index over every section, file sections first.
    fn slot(self) -> usize {
        match self {
            Self::Files(section) => section as usize,
            Self::Commits(CommitList::Unpushed) => 3,
            Self::Commits(CommitList::Unpulled) => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Files(section) => section.name(),
            Self::Commits(list) => list.name(),
        }
    }
}

/// One commit listed below the file sections.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitRow {
    pub id: String,
    pub subject: String,
}

/// Unpushed or unpulled commits relative to `upstream`. `total` counts every
/// such commit; `commits` may hold only the newest of them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitSection {
    pub list: CommitList,
    pub upstream: String,
    pub total: usize,
    pub commits: Vec<CommitRow>,
}

impl CommitSection {
    fn label(&self) -> String {
        let relation = match self.list {
            CommitList::Unpushed => "unpushed to",
            CommitList::Unpulled => "unpulled from",
        };
        let shown = self.commits.len();
        let count = if self.total > shown {
            format!("{shown}+")
        } else {
            shown.to_string()
        };
        format!("{relation} {} {count}", label(&self.upstream))
    }
}

/// Independent folds and fallback width over a shared immutable tree index.
#[derive(Debug)]
pub struct DiffTree {
    index: Arc<TreeIndex>,
    state: Mutex<State>,
}

impl DiffTree {
    pub fn new(diff: &Diff) -> Self {
        Self::from_index(Arc::new(TreeIndex::new(diff, &[])))
    }

    pub fn from_index(index: Arc<TreeIndex>) -> Self {
        let state = State {
            visible: Arc::clone(&index.visible),
            collapsed: HashSet::new(),
            commit_totals: HashMap::new(),
            width: 30,
            generation: 0,
        };
        Self {
            index,
            state: Mutex::new(state),
        }
    }

    pub fn restore_collapsed(&self, paths: &[String]) {
        let mut state = self.state.lock().unwrap();
        if paths.is_empty() && state.collapsed.is_empty() {
            return;
        }
        let collapsed = paths
            .iter()
            .filter_map(|path| self.index.directory(path))
            .collect();
        if state.collapsed != collapsed {
            state.collapsed = collapsed;
            state.reindex(&self.index.nodes);
        }
    }

    /// Restore a directory or section by identity, never by its former row.
    /// File selection is restored separately through the diff's raw file key.
    pub fn restore_group(&self, previous: &Self, row: u64) -> Option<u64> {
        // Release `previous` before locking `self`: they may be the same tree.
        let old_index = {
            let state = previous.state.lock().unwrap();
            *state.visible.get(usize::try_from(row).ok()?)?
        };
        let old = &previous.index.nodes[old_index];
        let index = if old.group {
            self.index.group(old.section)?
        } else if old.is_directory() {
            self.index
                .directory(&old.path)
                .or_else(|| self.index.group(old.section))?
        } else {
            return None;
        };
        self.visible_row_or_ancestor(index)
    }

    fn visible_row_or_ancestor(&self, mut index: usize) -> Option<u64> {
        let state = self.state.lock().unwrap();
        loop {
            if let Some(row) = state.row(index) {
                return Some(row);
            }
            index = self.index.nodes[index].parent?;
        }
    }

    /// Row of a section heading, or `None` for a section the tree does not
    /// list. The diff's file sections are always listed, even when empty.
    pub fn section_row(&self, section: TreeSection) -> Option<u64> {
        let group = self.index.group(section)?;
        self.state.lock().unwrap().row(group)
    }

    /// Visible row of the commit `id`, or `None` for one the tree does not list.
    pub fn commit_row(&self, id: &str) -> Option<u64> {
        let commit = self
            .index
            .commits
            .iter()
            .position(|commit| commit.id == id)?;
        let node = self
            .index
            .nodes
            .iter()
            .position(|node| node.commit == Some(commit))?;
        self.state.lock().unwrap().row(node)
    }

    /// The IDs of the listed commits, in row order.
    pub fn commit_ids(&self) -> Vec<String> {
        self.index
            .commits
            .iter()
            .map(|commit| commit.id.clone())
            .collect()
    }

    /// Show line totals after the row of commit `id`, as the commit list
    /// does: an empty commit reads `empty`, one with binary files `binary`.
    /// Ignores a commit the tree does not list.
    pub fn set_commit_totals(&self, id: &str, added: u64, deleted: u64, binary: bool) {
        let Some(commit) = self.index.commits.iter().position(|commit| commit.id == id) else {
            return;
        };
        let note = if binary {
            Some("binary")
        } else if added == 0 && deleted == 0 {
            Some("empty")
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        let totals = CommitTotals {
            counts: Counts::new(added, deleted),
            note,
        };
        state.commit_totals.insert(commit, totals);
        state.generation += 1;
    }

    pub fn node(&self, row: u64) -> Option<TreeNode> {
        let state = self.state.lock().unwrap();
        let index = *state.visible.get(usize::try_from(row).ok()?)?;
        let node = &self.index.nodes[index];
        if node.separator {
            return None;
        }
        Some(TreeNode {
            section: node.section,
            group: node.group,
            children: node.is_directory(),
            file: node.file,
            commit: node.commit.map(|commit| self.index.commits[commit].clone()),
            first: node.first,
            end: self.index.nodes[node.end - 1]
                .file
                .map_or(node.first, |file| file + 1),
            parent: node.parent.and_then(|index| state.row(index)),
            expanded: !state.collapsed.contains(&index),
        })
    }

    pub fn file_row(&self, file: usize, reveal: bool) -> Option<u64> {
        let index = *self.index.files.get(file)?;
        let mut state = self.state.lock().unwrap();
        if reveal {
            let mut parent = self.index.nodes[index].parent;
            let mut changed = false;
            while let Some(index) = parent {
                changed |= state.collapsed.remove(&index);
                parent = self.index.nodes[index].parent;
            }
            if changed {
                state.reindex(&self.index.nodes);
            }
        }
        state.row(index)
    }

    /// Row of the file or its nearest visible ancestor, without unfolding.
    pub fn visible_file_row(&self, file: usize) -> Option<u64> {
        self.visible_row_or_ancestor(*self.index.files.get(file)?)
    }

    pub fn toggle(&self, row: u64) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        let index = *state.visible.get(usize::try_from(row).ok()?)?;
        if !self.index.nodes[index].is_directory() {
            return None;
        }
        if !state.collapsed.remove(&index) {
            state.collapsed.insert(index);
        }
        state.reindex(&self.index.nodes);
        state.row(index)
    }

    pub fn collapsed(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .collapsed
            .iter()
            .map(|index| self.index.nodes[*index].path.clone())
            .collect()
    }

    pub fn set_width(&self, width: usize) {
        let mut state = self.state.lock().unwrap();
        let width = width.min(u16::MAX as usize);
        if state.width != width {
            state.width = width;
            state.generation += 1;
        }
    }

    fn render(&self, index: usize, state: &State, width: usize) -> DocumentRow {
        let node = &self.index.nodes[index];
        let arrow = if state.collapsed.contains(&index) {
            "▶"
        } else {
            "▼"
        };
        if node.separator {
            return DocumentRow {
                text: " ".repeat(width),
                ..Default::default()
            };
        }
        if let Some(commit) = node.commit {
            let id = node
                .label
                .split_once(' ')
                .map_or(0, |(id, _)| text_width(id) + 1);
            let suffix = state.commit_totals.get(&commit).and_then(|totals| {
                Suffix::fit(&totals.counts, totals.note, text_width(&node.label), width)
            });
            let label_width = width - suffix.as_ref().map_or(0, |suffix| suffix.width);
            let mut row = DocumentRow {
                text: truncate_to_cells(&node.label, label_width, "…"),
                spans: vec![span(0, id.min(label_width), intern("Comment"))],
                ..Default::default()
            };
            let mut col = text_width(&row.text);
            if let Some(suffix) = suffix {
                col = suffix.push(&mut row, col);
            }
            row.text
                .extend(std::iter::repeat_n(' ', width.saturating_sub(col)));
            return row;
        }
        let depth = node.depth.saturating_sub(1);
        if node.is_directory() {
            let indent = " ".repeat((depth * 2).min(width));
            return DocumentRow {
                text: fit(&format!("{indent}{arrow} {}/", node.label), width),
                spans: vec![span(0, width, intern("Comment"))],
                ..Default::default()
            };
        }
        let counts = &self.index.counts[node
            .file
            .unwrap_or(self.index.files.len() + node.section.slot())];
        let name = &node.label;
        let prefix_width = if node.group { 0 } else { depth * 2 + 2 };
        let note = node.binary.then_some("binary");
        let suffix = Suffix::fit(counts, note, prefix_width + text_width(name), width);
        let label_width = width - suffix.as_ref().map_or(0, |suffix| suffix.width);
        let indent = " ".repeat((depth * 2).min(label_width.saturating_sub(5)));
        let prefix = if node.group {
            String::new()
        } else {
            format!("{indent}{} ", node.status)
        };
        let mut row = DocumentRow {
            text: truncate_to_cells(&format!("{prefix}{name}"), label_width, "…"),
            ..Default::default()
        };
        let mut col = text_width(&row.text);
        if let Some(suffix) = suffix {
            col = suffix.push(&mut row, col);
        }
        row.text
            .extend(std::iter::repeat_n(' ', width.saturating_sub(col)));
        if node.group {
            // The count after a heading's name is dim.
            let start = name
                .rfind(' ')
                .map_or(0, |space| text_width(&name[..=space]));
            let end = text_width(name).min(label_width);
            if start < end {
                row.spans.push(span(start, end, intern("Comment")));
            }
        } else if indent.len() < label_width.saturating_sub(1) {
            row.spans.push(span(
                indent.len(),
                indent.len() + 1,
                intern(status_group(node.status)),
            ));
        }
        row
    }
}

impl RowSource for DiffTree {
    fn snapshot(&self) -> DocumentSnapshot {
        let state = self.state.lock().unwrap();
        DocumentSnapshot {
            generation: state.generation,
            total_rows: state.visible.len() as u64,
        }
    }

    fn rows(&self, range: Range<u64>, _theme: &crate::theme::Theme) -> Vec<DocumentRow> {
        self.rows_at(range, None)
    }

    fn viewport_rows(
        &self,
        viewport: &DocumentViewport,
        _theme: &crate::theme::Theme,
    ) -> Vec<DocumentRow> {
        self.rows_at(viewport.rows.clone(), Some(usize::from(viewport.width)))
    }
}

impl DiffTree {
    fn rows_at(&self, range: Range<u64>, width: Option<usize>) -> Vec<DocumentRow> {
        let state = self.state.lock().unwrap();
        let width = width.unwrap_or(state.width);
        let start = range.start.min(state.visible.len() as u64) as usize;
        let end = range.end.min(state.visible.len() as u64) as usize;
        state
            .visible
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|index| self.render(*index, &state, width))
            .collect()
    }
}

fn span(start: usize, end: usize, hl: HlGroup) -> Span {
    Span {
        col_start: start as u16,
        col_end: end as u16,
        hl,
        meta: SpanMeta::default(),
        hl_eol: false,
        on_cursor_row: false,
    }
}

/// A section heading: its name and how many files it holds.
fn group_label(name: &str, count: usize) -> String {
    if count == 0 {
        format!("{name} none")
    } else {
        format!("{name} {count}")
    }
}

fn fit(text: &str, width: usize) -> String {
    let mut text = truncate_to_cells(text, width, "…");
    text.extend(std::iter::repeat_n(
        ' ',
        width.saturating_sub(text_width(&text)),
    ));
    text
}

fn label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

fn compact(n: u64) -> String {
    if n < 1000 {
        return n.to_string();
    }
    let (scale, suffix) = if n >= 1_000_000 {
        (1_000_000., "m")
    } else {
        (1000., "k")
    };
    let number = format!("{:.1}", n as f64 / scale);
    format!("{}{suffix}", number.strip_suffix(".0").unwrap_or(&number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Diff {
        let mut diff = Diff::parse(
            ["README", "src/z.rs", "src/nested/界.rs", "tests/z.rs"]
                .iter()
                .map(|path| format!("diff --git a/{path} b/{path}\n@@ -1 +1 @@\n-old\n+new\n"))
                .collect(),
        );
        diff.files[0].additions = 1_000_000;
        diff.files[0].deletions = 12_340;
        diff
    }

    #[test]
    fn tree_folds_reveal_ancestors_and_preserve_unrelated_collapsed_directories() {
        let diff = fixture();
        let tree = DiffTree::new(&diff);
        assert_eq!(tree.snapshot().total_rows, 10);
        assert_eq!(tree.file_row(0, false), Some(3));
        assert_eq!(tree.node(3).unwrap().parent, Some(2));
        for (row, range) in [(0, 0..4), (1, 0..2), (2, 0..1), (3, 0..1), (5, 2..3)] {
            let node = tree.node(row).unwrap();
            assert_eq!(node.first..node.end, range);
        }
        assert_eq!(tree.toggle(5), Some(5));
        let tests_fold = tree.collapsed();
        assert_eq!(tree.toggle(2), Some(2));
        assert_eq!(tree.toggle(1), Some(1));
        assert_eq!(tree.snapshot().total_rows, 6);
        let collapsed = tree.node(1).unwrap();
        assert_eq!(collapsed.first..collapsed.end, 0..2);
        assert!(tree.file_row(0, false).is_none());
        assert_eq!(tree.file_row(0, true), Some(3));
        assert_eq!(tree.collapsed(), tests_fold);
        assert_eq!(tree.node(5).unwrap().first, 2);
        assert_eq!(tree.node(4).unwrap().file, Some(1));
        let restored = DiffTree::new(&diff);
        restored.restore_collapsed(&tree.collapsed());
        assert_eq!(restored.snapshot().total_rows, tree.snapshot().total_rows);
        assert!(tree.node(u64::MAX).is_none());
        assert!(tree.toggle(3).is_none());
        assert!(tree.toggle(u64::MAX).is_none());
        assert!(tree.file_row(usize::MAX, true).is_none());
        assert!(tree
            .rows(Range { start: 5, end: 2 }, &crate::theme::Theme::default())
            .is_empty());
    }

    #[test]
    fn group_selection_restores_identity_instead_of_display_row() {
        let diff = fixture();
        let previous = DiffTree::new(&diff);
        let old_src = 1;
        let old_nested = 2;
        let refreshed = DiffTree::new(&Diff::parse(format!(
            "diff --git a/a/new.rs b/a/new.rs\n@@ -0,0 +1 @@\n+new\n{}",
            diff.patch
        )));
        previous.toggle(old_src);
        refreshed.restore_collapsed(&previous.collapsed());
        let new_src = refreshed.restore_group(&previous, old_src).unwrap();
        assert_eq!(new_src, 3);
        assert!(!refreshed.node(new_src).unwrap().expanded);
        assert_eq!(refreshed.restore_group(&refreshed, new_src), Some(new_src));
        assert!(refreshed
            .restore_group(&previous, previous.file_row(2, false).unwrap())
            .is_none());
        assert!(refreshed.restore_group(&previous, u64::MAX).is_none());
        let previous_unfolded = DiffTree::new(&diff);
        assert_eq!(
            refreshed.restore_group(&previous_unfolded, old_nested),
            Some(new_src)
        );
        let empty = DiffTree::new(&Diff::parse(String::new()));
        assert_eq!(empty.restore_group(&previous, old_src), Some(0));
        let staged = previous
            .section_row(TreeSection::Files(Section::Staged))
            .unwrap();
        assert_eq!(
            empty.restore_group(&previous, staged),
            empty.section_row(TreeSection::Files(Section::Staged))
        );
        assert!(empty.restore_group(&previous, staged - 1).is_none());
        let mut staged_diff = fixture();
        for file in &mut staged_diff.files {
            file.section = Section::Staged;
        }
        let staged_tree = DiffTree::new(&staged_diff);
        assert_eq!(staged_tree.restore_group(&previous, old_src), Some(0));
    }

    #[test]
    fn sections_are_fixed_and_separated() {
        let mut staged = fixture();
        for file in &mut staged.files {
            file.section = Section::Staged;
        }
        for diff in [fixture(), staged, Diff::parse(String::new())] {
            let tree = DiffTree::new(&diff);
            let total = tree.snapshot().total_rows;
            tree.restore_collapsed(&["unstaged".into(), "staged".into()]);
            assert!(tree.collapsed().is_empty());
            for section in [Section::Unstaged, Section::Staged] {
                let row = tree.section_row(TreeSection::Files(section)).unwrap();
                let node = tree.node(row).unwrap();
                assert!(node.group && node.expanded && !node.children);
                assert_eq!(
                    node.first..node.end,
                    diff.files.partition_point(|file| file.section < section)
                        ..diff.files.partition_point(|file| file.section <= section)
                );
                assert_eq!(tree.toggle(row), None);
                assert!(tree.rows(row..row + 1, &crate::theme::Theme::default())[0]
                    .text
                    .starts_with(section.name()));
            }
            let gap = tree
                .section_row(TreeSection::Files(Section::Staged))
                .unwrap()
                - 1;
            assert!(tree.rows(gap..gap + 1, &crate::theme::Theme::default())[0]
                .text
                .trim()
                .is_empty());
            assert!(tree.node(gap).is_none());
            assert!(tree.toggle(gap).is_none());
            assert_eq!(tree.snapshot().total_rows, total);
            assert!(!tree
                .rows(0..total, &crate::theme::Theme::default())
                .iter()
                .any(|row| matches!(row.text.trim(), "empty" | "all staged")));
            if diff.files.is_empty() {
                assert_eq!(total, 3);
            }
        }
    }

    #[test]
    fn tree_filenames_and_spans_fit_unicode_cell_widths() {
        for path in [
            "crates/core/src/diff/tree.rs",
            "界界/e\u{301}.rs",
            "src/👩\u{200d}💻.rs",
            "README",
        ] {
            let diff = Diff::parse(format!(
                "diff --git a/{path} b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
            ));
            let tree = DiffTree::new(&diff);
            let file_row = tree.file_row(0, false).unwrap();
            let name = path.rsplit('/').next().unwrap();
            for width in 0..70 {
                tree.set_width(width);
                for row in tree.rows(0..100, &crate::theme::Theme::default()) {
                    assert_eq!(text_width(&row.text), width, "{width}: {}", row.text);
                    assert!(row.spans.iter().all(
                        |span| span.col_start <= span.col_end && span.col_end as usize <= width
                    ));
                }
                if width < text_width(name) + (file_row as usize - 1) * 2 + 8 {
                    continue;
                }
                let row = &tree.rows(file_row..file_row + 1, &crate::theme::Theme::default())[0];
                assert!(row.text.contains(name), "{width}: {}", row.text);
                assert!(row.text.trim_end().ends_with(" +1 -1"));
            }
        }
    }

    #[test]
    fn tree_counts_follow_each_label_without_shared_columns() {
        let tree = DiffTree::new(&fixture());
        for width in [30, 40, 60] {
            tree.set_width(width);
            for (index, label, added, deleted) in [
                (0, "unstaged 4", "+1000003", "-12343"),
                (3, "    M 界.rs", "+1000000", "-12340"),
                (4, "  M z.rs", "+1", "-1"),
                (7, "M README", "+1", "-1"),
            ] {
                let row = &tree.rows(index..index + 1, &crate::theme::Theme::default())[0];
                assert_eq!(row.text.trim_end(), format!("{label} {added} {deleted}"));
                let col = text_width(label) + 1;
                assert_eq!(
                    (row.spans[0].col_start, row.spans[0].col_end),
                    (col as u16, (col + added.len()) as u16)
                );
                let col = col + added.len() + 1;
                assert_eq!(
                    (row.spans[1].col_start, row.spans[1].col_end),
                    (col as u16, (col + deleted.len()) as u16)
                );
            }
        }
    }

    #[test]
    fn tree_single_counts_and_binary_labels_follow_filenames() {
        for (path, added, deleted, binary, suffix) in [
            ("add.rs", 123, 0, false, " +123"),
            ("delete.rs", 0, 12, false, " -12"),
            ("empty.rs", 0, 0, false, ""),
            ("界.png", 0, 0, true, " binary"),
        ] {
            let mut diff = Diff::parse(format!(
                "diff --git a/{path} b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
            ));
            diff.files[0].additions = added;
            diff.files[0].deletions = deleted;
            diff.files[0].binary = binary;
            let tree = DiffTree::new(&diff);
            for width in 0..=50 {
                tree.set_width(width);
                for row in tree.rows(0..100, &crate::theme::Theme::default()) {
                    assert_eq!(text_width(&row.text), width, "{width}: {}", row.text);
                    assert!(row.spans.iter().all(|span| span.col_end as usize <= width));
                }
            }
            assert_eq!(
                tree.rows(1..2, &crate::theme::Theme::default())[0]
                    .text
                    .trim_end(),
                format!("M {path}{suffix}")
            );
        }
    }

    #[test]
    fn tree_rows_fit_narrow_unicode_names_large_counts_and_group_totals() {
        let tree = DiffTree::new(&fixture());
        for width in 0..50 {
            tree.set_width(width);
            for row in tree.rows(0..100, &crate::theme::Theme::default()) {
                assert_eq!(text_width(&row.text), width, "{width}: {}", row.text);
                assert!(row.spans.iter().all(|span| span.col_end as usize <= width));
            }
        }
        tree.set_width(20);
        let row = &tree.rows(3..4, &crate::theme::Theme::default())[0];
        assert!(row.text.ends_with("+1m -12.3k"), "{}", row.text);
        assert_eq!(row.spans[0].hl, intern("SmeltDiffAddCount"));
        assert_eq!(row.spans[1].hl, intern("SmeltDiffDeleteCount"));
        let generation = tree.snapshot().generation;
        tree.set_width(20);
        assert_eq!(tree.snapshot().generation, generation);
        tree.set_width(40);
        assert!(tree.snapshot().generation > generation);
        assert!(tree.rows(3..4, &crate::theme::Theme::default())[0]
            .text
            .contains("M 界.rs"));
        let group = &tree.rows(0..1, &crate::theme::Theme::default())[0].text;
        assert!(
            group.contains("unstaged 4") && group.contains("+1000003 -12343"),
            "{group}"
        );
        assert_eq!(label("line\t\n\u{1b}"), "line\\t\\n\\u{1b}");
    }

    #[test]
    fn commit_sections_follow_file_sections() {
        let commit = |id: &str, subject: &str| CommitRow {
            id: id.repeat(40),
            subject: subject.into(),
        };
        let sections = || {
            vec![
                CommitSection {
                    list: CommitList::Unpushed,
                    upstream: "origin/main".into(),
                    total: 2,
                    commits: vec![
                        commit("a", "fix: tab"),
                        commit("b", "feat: 界 wide subject"),
                    ],
                },
                CommitSection {
                    list: CommitList::Unpulled,
                    upstream: "origin/main".into(),
                    total: 80,
                    commits: vec![commit("c", "docs: readme")],
                },
            ]
        };
        let tree = DiffTree::from_index(Arc::new(TreeIndex::new(&fixture(), &sections())));
        let files = DiffTree::new(&fixture()).snapshot().total_rows;
        assert_eq!(tree.snapshot().total_rows, files + 2 + 2 + 2 + 1);

        let unpushed = tree
            .section_row(TreeSection::Commits(CommitList::Unpushed))
            .unwrap();
        assert_eq!(unpushed, files + 1);
        assert!(tree.node(unpushed - 1).is_none(), "separator");
        let group = tree.node(unpushed).unwrap();
        assert!(
            group.group
                && group.commit.is_none()
                && group.section == TreeSection::Commits(CommitList::Unpushed)
        );
        let second = tree.node(unpushed + 2).unwrap();
        let id = second.commit.as_ref().map(|commit| commit.id.clone());
        assert_eq!(second.parent, Some(unpushed));
        assert_eq!(tree.commit_row(&id.unwrap()), Some(unpushed + 2));
        assert_eq!(tree.commit_row("missing"), None);
        assert_eq!(second.first..second.end, 0..0, "commits select no files");
        assert_eq!(tree.toggle(unpushed + 1), None);

        let rows = tree.rows_at(unpushed..unpushed + 3, Some(60));
        assert_eq!(rows[0].text.trim_end(), "unpushed to origin/main 2");
        assert_eq!(rows[1].text.trim_end(), "aaaaaaa fix: tab");
        assert_eq!(rows[1].spans[0].col_end, 8);
        let narrow = tree.rows_at(unpushed + 2..unpushed + 3, Some(20));
        assert_eq!(text_width(&narrow[0].text), 20);
        assert!(narrow[0].text.ends_with('…'));
        let unpulled = tree
            .section_row(TreeSection::Commits(CommitList::Unpulled))
            .unwrap();
        assert_eq!(
            tree.rows_at(unpulled..unpulled + 1, Some(60))[0]
                .text
                .trim_end(),
            "unpulled from origin/main 1+",
            "a truncated list says so"
        );
        assert!(tree.rows_at(unpulled + 1..unpulled + 2, Some(60))[0]
            .text
            .starts_with("ccccccc docs: readme "));

        let without = DiffTree::new(&fixture());
        assert_eq!(
            without.section_row(TreeSection::Commits(CommitList::Unpushed)),
            None
        );
        let refreshed = DiffTree::from_index(Arc::new(TreeIndex::new(
            &Diff::parse(String::new()),
            &sections(),
        )));
        assert_eq!(
            refreshed.restore_group(&tree, unpulled),
            refreshed.section_row(TreeSection::Commits(CommitList::Unpulled))
        );
        assert_eq!(refreshed.restore_group(&tree, unpushed + 1), None);
        assert_eq!(without.restore_group(&tree, unpushed), None);
        assert_eq!(tree.restore_group(&tree, unpushed), Some(unpushed));
    }

    #[test]
    fn commit_rows_show_line_totals_once_known() {
        let commit = |id: &str| CommitRow {
            id: id.repeat(40),
            subject: "fix: a long commit subject".into(),
        };
        let section = CommitSection {
            list: CommitList::Unpushed,
            upstream: "origin/main".into(),
            total: 3,
            commits: vec![commit("a"), commit("b"), commit("c")],
        };
        let tree = DiffTree::from_index(Arc::new(TreeIndex::new(
            &Diff::parse(String::new()),
            &[section],
        )));
        let first = tree.commit_row(&"a".repeat(40)).unwrap();
        let generation = tree.snapshot().generation;
        tree.set_commit_totals(&"a".repeat(40), 12, 3, false);
        tree.set_commit_totals(&"b".repeat(40), 0, 0, false);
        tree.set_commit_totals(&"c".repeat(40), 2_500, 0, true);
        tree.set_commit_totals("missing", 1, 1, false);
        assert!(tree.snapshot().generation > generation, "rows redraw");

        let rows = tree.rows_at(first..first + 3, Some(60));
        let texts: Vec<_> = rows.iter().map(|row| row.text.trim_end()).collect();
        assert_eq!(
            texts,
            [
                "aaaaaaa fix: a long commit subject +12 -3",
                "bbbbbbb fix: a long commit subject empty",
                "ccccccc fix: a long commit subject +2500 binary",
            ]
        );
        let groups: Vec<_> = rows[0].spans.iter().map(|span| span.hl).collect();
        let expected = ["Comment", "SmeltDiffAddCount", "SmeltDiffDeleteCount"].map(intern);
        assert_eq!(groups, expected);

        let narrow = tree.rows_at(first + 2..first + 3, Some(24));
        assert_eq!(narrow[0].text, "ccccccc fi… +2.5k binary");
    }
}
