//! Compact unified-patch index with random-access, foldable row projections.
//! Patch text is stored once; only requested display rows are allocated/styled.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::style::{Color, Style};
use smelt_buffer::buffer::{LineDecoration, SourceLine, Span, SpanMeta};
use smelt_buffer::document::{
    DocumentRow, DocumentSnapshot, DocumentViewport, RowSource, TextStatus, ViewId,
};
use smelt_buffer::text::display_text;
use smelt_buffer::theme::{intern, intern_anonymous_style, HlGroup, Theme};

mod data;
mod inline;
mod late;
mod syntax;
pub mod tree;
pub use data::ViewData;
pub use late::TextLoader;
use late::{LateText, Place};
use syntax::{Chunk, SyntaxCache};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Hunk,
    Context,
    Add,
    Delete,
    Meta,
}

#[derive(Clone, Copy, Debug)]
struct Line {
    text: Place,
    old: u32,
    new: u32,
    kind: Kind,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    #[default]
    Unstaged,
    Staged,
    Changes,
}

impl Section {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unstaged => "unstaged",
            Self::Staged => "staged",
            Self::Changes => "changes",
        }
    }
}

#[derive(Clone, Debug)]
pub struct File {
    pub path: String,
    pub old_path: String,
    pub status: &'static str,
    pub additions: u64,
    pub deletions: u64,
    pub raw_path: Vec<u8>,
    pub raw_old_path: Vec<u8>,
    pub section: Section,
    pub binary: bool,
    start: usize,
    source_ordered: bool,
}

impl File {
    pub fn highlight_group(&self) -> &'static str {
        status_group(self.status.chars().next().unwrap_or(' '))
    }
}

fn status_group(status: char) -> &'static str {
    match status {
        'A' | '?' => "SmeltSuccess",
        'D' | 'U' => "ErrorMsg",
        'R' | 'C' => "SmeltProcess",
        'M' | 'T' => "WarningMsg",
        _ => "Normal",
    }
}

fn foreground(color: Color) -> HlGroup {
    intern_anonymous_style(Style {
        fg: Some(color),
        ..Default::default()
    })
}

#[derive(Debug)]
pub struct Diff {
    comparison: bool,
    patch: String,
    lines: Vec<Line>,
    pub files: Vec<File>,
    hunks: Vec<usize>,
    changes: Vec<inline::ChangeBlock>,
    max_old: u32,
    max_new: u32,
    /// The text that comes after the diff, if some does.
    late: Option<LateText>,
}

impl Diff {
    /// Index a unified patch, such as `git diff` prints.
    pub fn parse(patch: String) -> Self {
        Self::working(vec![Self::part(Section::Unstaged, patch)])
    }

    /// The working tree's unstaged and staged changes, from their
    /// [`part`](Self::part)s.
    pub fn working(parts: Vec<Diff>) -> Self {
        Self::join(parts, false)
    }

    /// The changes between two revisions, from [`part`](Self::part)s.
    pub fn comparison(parts: Vec<Diff>) -> Self {
        Self::join(parts, true)
    }

    /// Order the files of all `parts` for the preview and the Lua tree. Only
    /// compact row indexes move; each patch and the lines of each file keep
    /// their order.
    fn join(parts: Vec<Diff>, comparison: bool) -> Self {
        let total = |len: fn(&Diff) -> usize| parts.iter().map(len).sum();
        let mut diff = Self {
            comparison,
            patch: String::with_capacity(total(|part| part.patch.len())),
            lines: Vec::with_capacity(total(|part| part.lines.len())),
            files: Vec::with_capacity(total(|part| part.files.len())),
            hunks: Vec::with_capacity(total(|part| part.hunks.len())),
            changes: Vec::with_capacity(total(|part| part.changes.len())),
            max_old: 0,
            max_new: 0,
            late: None,
        };
        let mut files = Vec::with_capacity(diff.files.capacity());
        for part in &parts {
            let bytes = diff.patch.len();
            diff.patch.push_str(&part.patch);
            diff.max_old = diff.max_old.max(part.max_old);
            diff.max_new = diff.max_new.max(part.max_new);
            files.extend((0..part.files.len()).map(|index| (part, index, bytes)));
        }
        files.sort_by(|(a, i, _), (b, j, _)| file_order(&a.files[*i], &b.files[*j]));
        for (part, index, bytes) in files {
            let from = part.file_lines(index);
            let start = diff.lines.len();
            diff.lines
                .extend(part.lines[from.clone()].iter().map(|line| Line {
                    text: line.text.moved(bytes),
                    ..*line
                }));
            let hunk = |row| part.hunks.partition_point(|hunk| *hunk < row);
            diff.hunks.extend(
                part.hunks[hunk(from.start)..hunk(from.end)]
                    .iter()
                    .map(|row| row - from.start + start),
            );
            let change = |row| part.changes.partition_point(|block| block.start() < row);
            diff.changes.extend(
                part.changes[change(from.start)..change(from.end)]
                    .iter()
                    .map(|block| block.moved(from.start, start)),
            );
            diff.files.push(File {
                start,
                ..part.files[index].clone()
            });
        }
        diff
    }

    /// A read-only comparison between two revisions, with no index to stage.
    pub fn is_comparison(&self) -> bool {
        self.comparison
    }

    pub fn sections(&self) -> &[Section] {
        if self.comparison {
            &[Section::Changes]
        } else {
            &[Section::Unstaged, Section::Staged]
        }
    }

    /// Index some files of `section` of a larger diff, in the order of `patch`.
    pub fn part(section: Section, patch: String) -> Self {
        Self::index(section, patch, false)
    }

    /// Index `patch`, which may have `runs` in place of lines (see [`data`]).
    fn index(section: Section, patch: String, runs: bool) -> Self {
        let mut lines = Vec::new();
        let mut files: Vec<File> = Vec::new();
        let mut hunks = Vec::new();
        let (mut max_old, mut max_new) = (0, 0);
        let mut at = Position::default();
        let mut offset = 0;
        let mut included = false;
        for raw in patch.split_inclusive('\n') {
            let text = raw.strip_suffix('\n').unwrap_or(raw);
            let start = offset;
            offset += raw.len();
            let whole = Place::new(start..start + text.len());
            if text.starts_with("* Unmerged path ") {
                included = false;
                continue;
            }
            if let Some(header) = text.strip_prefix("diff --git ") {
                let (old_path, path) = header_paths(header);
                included = true;
                files.push(File {
                    path: String::from_utf8_lossy(&path).into_owned(),
                    old_path: String::from_utf8_lossy(&old_path).into_owned(),
                    raw_path: path,
                    raw_old_path: old_path,
                    section,
                    binary: false,
                    status: "M",
                    additions: 0,
                    deletions: 0,
                    start: lines.len(),
                    source_ordered: true,
                });
                at = Position::default();
                lines.push(at.line(Kind::File, whole));
                continue;
            }
            if !included {
                continue;
            }
            let Some(file) = files.last_mut() else {
                continue;
            };
            if at.old_left > 0 || at.new_left > 0 {
                let run = data::parse_run(text).filter(|_| runs);
                let (kind, count, place) = match run {
                    Some((kind, count)) => (kind, count, Place::LATE),
                    None => {
                        let source = Place::new(start + 1..start + text.len());
                        (data::body_kind(text), 1, source)
                    }
                };
                let count = count.min(at.left(kind));
                if count > 0 {
                    if matches!(kind, Kind::Add | Kind::Delete)
                        && lines.last().is_some_and(|line: &Line| {
                            matches!(line.kind, Kind::Context | Kind::Hunk)
                        })
                    {
                        hunks.push(lines.len());
                    }
                    lines.extend((0..count).map(|_| at.next(kind, place)));
                    match kind {
                        Kind::Add => file.additions += u64::from(count),
                        Kind::Delete => file.deletions += u64::from(count),
                        _ => {}
                    }
                    continue;
                }
                if !text.starts_with('\\') {
                    (at.old_left, at.new_left) = (0, 0);
                }
            }
            if let Some((a, b, c, d)) = hunk_range(text) {
                file.source_ordered &= a >= at.old && c >= at.new;
                at = Position {
                    old: a,
                    old_left: b,
                    new: c,
                    new_left: d,
                };
                max_old = max_old.max(a.saturating_add(b).saturating_sub(1));
                max_new = max_new.max(c.saturating_add(d).saturating_sub(1));
                lines.push(at.line(Kind::Hunk, whole));
            } else if let Some(path) = text.strip_prefix("--- ") {
                let path = patch_path(path);
                if path != b"/dev/null" {
                    file.old_path = String::from_utf8_lossy(&path).into_owned();
                    file.raw_old_path = path;
                }
            } else if let Some(path) = text.strip_prefix("+++ ") {
                let path = patch_path(path);
                if path != b"/dev/null" {
                    file.path = String::from_utf8_lossy(&path).into_owned();
                    file.raw_path = path;
                }
            } else if text.starts_with("index ") || text.is_empty() {
                continue;
            } else {
                if text.starts_with("Binary files ") || text == "GIT binary patch" {
                    file.binary = true;
                }
                if text.starts_with("new file mode ") {
                    file.status = "A";
                }
                if text.starts_with("deleted file mode ") {
                    file.status = "D";
                }
                if let Some(path) = text.strip_prefix("rename from ") {
                    file.raw_old_path = unquote(path);
                    file.old_path = String::from_utf8_lossy(&file.raw_old_path).into_owned();
                    file.status = "R";
                }
                if let Some(path) = text.strip_prefix("rename to ") {
                    file.raw_path = unquote(path);
                    file.path = String::from_utf8_lossy(&file.raw_path).into_owned();
                    file.status = "R";
                }
                if text.starts_with("old mode ") && file.status == "M" {
                    file.status = "T";
                }
                lines.push(at.line(Kind::Meta, whole));
            }
        }
        let mut diff = Self {
            comparison: false,
            patch,
            lines,
            files,
            hunks,
            changes: Vec::new(),
            max_old,
            max_new,
            late: None,
        };
        diff.index_changes();
        diff
    }

    /// A part for a file without a patch, with `notes` on why.
    pub fn listed(path: Vec<u8>, section: Section, status: &'static str, notes: &[&str]) -> Self {
        let mut diff = Self::part(section, String::new());
        diff.files.push(File {
            path: String::from_utf8_lossy(&path).into_owned(),
            old_path: String::from_utf8_lossy(&path).into_owned(),
            raw_old_path: path.clone(),
            raw_path: path,
            section,
            status,
            binary: false,
            additions: 0,
            deletions: 0,
            start: 0,
            source_ordered: true,
        });
        let notes = notes.iter().map(|note| (Kind::Meta, *note));
        for (kind, text) in std::iter::once((Kind::File, "")).chain(notes) {
            let start = diff.patch.len();
            diff.patch.push_str(text);
            let text = Place::new(start..diff.patch.len());
            diff.lines.push(Position::default().line(kind, text));
            diff.patch.push('\n');
        }
        diff
    }

    /// The text of raw line `raw` without its sign, or `None` if it is not here
    /// yet.
    fn source(&self, raw: usize) -> Option<&str> {
        match self.lines[raw].text.range() {
            Some(range) => Some(smelt_buffer::text::slice(&self.patch, range)),
            None => self.late.as_ref()?.get(raw),
        }
    }

    /// The file that raw line `raw` is in.
    fn file_of(&self, raw: usize) -> Option<usize> {
        self.files
            .partition_point(|file| file.start <= raw)
            .checked_sub(1)
    }

    /// Raw lines of file `index`: its header, then its hunks.
    pub fn file_lines(&self, index: usize) -> Range<usize> {
        let start = self.files[index].start;
        let end = self
            .files
            .get(index + 1)
            .map_or(self.lines.len(), |file| file.start);
        start..end
    }

    /// The first raw line of file `index` after its header and hunk lines.
    fn body_start(&self, index: usize) -> usize {
        let lines = self.file_lines(index);
        lines
            .clone()
            .find(|&raw| !matches!(self.lines[raw].kind, Kind::File | Kind::Meta | Kind::Hunk))
            .unwrap_or(lines.end)
    }

    /// Raw context runs in `lines` too long to show whole with `context`
    /// lines kept around each change: the folds a new view starts with.
    fn context_folds(&self, lines: Range<usize>, context: usize) -> Vec<Range<usize>> {
        let mut folds = Vec::new();
        let mut raw = lines.start;
        while raw < lines.end {
            if self.lines[raw].kind != Kind::Context {
                raw += 1;
                continue;
            }
            let start = raw;
            while raw < lines.end && self.lines[raw].kind == Kind::Context {
                raw += 1;
            }
            let keep = context.min((raw - start) / 2);
            if raw - start > keep.saturating_mul(2).saturating_add(1) {
                folds.push(start + keep..raw - keep);
            }
        }
        folds
    }

    /// Raw line ranges of file `index`'s hunks: its changes with up to
    /// `context` lines around them, split where a fold or hunk header
    /// separates them. Expanding a fold does not merge hunks.
    fn hunks(&self, index: usize, context: usize) -> Vec<Range<usize>> {
        let body = self.body_start(index)..self.file_lines(index).end;
        let mut cuts = self.context_folds(body.clone(), context);
        cuts.extend(
            body.clone()
                .filter(|&raw| self.lines[raw].kind == Kind::Hunk)
                .map(|raw| raw..raw + 1),
        );
        cuts.sort_unstable_by_key(|cut| cut.start);
        let mut hunks = Vec::new();
        let mut start = body.start;
        for cut in cuts.into_iter().chain(std::iter::once(body.end..body.end)) {
            let piece = start..cut.start;
            if piece
                .clone()
                .any(|raw| matches!(self.lines[raw].kind, Kind::Add | Kind::Delete))
            {
                hunks.push(piece);
            }
            start = cut.end;
        }
        hunks
    }

    /// A patch for `git apply` of `files`, each with the raw line ranges
    /// whose changes it keeps. Other changes turn into what the target
    /// already has: forward, a deletion stays as context and an addition
    /// goes; with `reverse`, which applies the patch backwards, an addition
    /// stays and a deletion goes. `None` if some text is not here yet.
    pub fn patch(&self, files: &[(usize, Vec<Range<usize>>)], reverse: bool) -> Option<String> {
        let mut out = String::new();
        for (file, kept) in files {
            self.file_patch(*file, kept, reverse, &mut out)?;
        }
        Some(out)
    }

    fn file_patch(
        &self,
        file: usize,
        kept: &[Range<usize>],
        reverse: bool,
        out: &mut String,
    ) -> Option<()> {
        let lines = self.file_lines(file);
        let Some(first_hunk) = lines
            .clone()
            .find(|&raw| self.lines[raw].kind == Kind::Hunk)
        else {
            return Some(());
        };
        let start = |raw: usize| Some(self.lines[raw].text.range()?.start);
        out.push_str(smelt_buffer::text::slice(
            &self.patch,
            start(lines.start)?..start(first_hunk)?,
        ));
        let is_kept = |raw: usize| kept.iter().any(|range| range.contains(&raw));
        // Git matches the preimage, old forward and new in reverse, against
        // the target. Unkept changes become what the target has, so the
        // preimage stays the original side and keeps its header. Only the
        // postimage moves: by the line count change of the hunks before it.
        let mut shift: i64 = 0;
        let mut raw = first_hunk;
        while raw < lines.end {
            let Some((old_start, old_len, new_start, new_len)) = hunk_range(self.source(raw)?)
            else {
                return Some(());
            };
            let (pre_start, pre_len) = if reverse {
                (new_start, new_len)
            } else {
                (old_start, old_len)
            };
            raw += 1;
            let mut body = String::new();
            let (mut post_len, mut changed, mut shown) = (0i64, false, false);
            while raw < lines.end && self.lines[raw].kind != Kind::Hunk {
                let kind = self.lines[raw].kind;
                // A "\ No newline" marker belongs to the line before it.
                if kind == Kind::Meta {
                    if shown {
                        body.push_str(self.source(raw)?);
                        body.push('\n');
                    }
                    raw += 1;
                    continue;
                }
                let prefix = match kind {
                    Kind::Add if is_kept(raw) => Some('+'),
                    Kind::Delete if is_kept(raw) => Some('-'),
                    Kind::Add => reverse.then_some(' '),
                    Kind::Delete => (!reverse).then_some(' '),
                    _ => Some(' '),
                };
                shown = prefix.is_some();
                if let Some(prefix) = prefix {
                    changed |= prefix != ' ';
                    // Reverse application reads `-` lines as the postimage.
                    post_len += i64::from(prefix != if reverse { '+' } else { '-' });
                    body.push(prefix);
                    body.push_str(self.source(raw)?);
                    body.push('\n');
                }
                raw += 1;
            }
            if !changed {
                continue;
            }
            // A side's start names its first line, or the line before it
            // when the side is empty.
            let begins = i64::from(pre_start) + i64::from(pre_len == 0) + shift;
            let post_start = begins - i64::from(post_len == 0);
            shift += post_len - i64::from(pre_len);
            let (old, new) = if reverse {
                (
                    (post_start, post_len),
                    (i64::from(pre_start), i64::from(pre_len)),
                )
            } else {
                (
                    (i64::from(pre_start), i64::from(pre_len)),
                    (post_start, post_len),
                )
            };
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                old.0, old.1, new.0, new.1
            ));
            out.push_str(&body);
        }
        Some(())
    }

    /// Retained patch and row indexes, excluding the bounded viewport syntax cache.
    pub fn indexed_bytes(&self) -> usize {
        self.patch.capacity()
            + self.lines.capacity() * std::mem::size_of::<Line>()
            + self.hunks.capacity() * std::mem::size_of::<usize>()
            + self.changes.capacity() * std::mem::size_of::<inline::ChangeBlock>()
    }
}

/// Where a patch is in the sources of a file, and how many lines of each the
/// current hunk still has.
#[derive(Clone, Copy, Default)]
struct Position {
    old: u32,
    new: u32,
    old_left: u32,
    new_left: u32,
}

impl Position {
    /// A line here that is in neither source.
    fn line(&self, kind: Kind, text: Place) -> Line {
        Line {
            text,
            old: self.old,
            new: self.new,
            kind,
        }
    }

    /// How many lines of `kind` the hunk may still have.
    fn left(&self, kind: Kind) -> u32 {
        match kind {
            Kind::Context => self.old_left.min(self.new_left),
            Kind::Add => self.new_left,
            Kind::Delete => self.old_left,
            _ => 0,
        }
    }

    /// The next line of the hunk, which has one of `kind` left.
    fn next(&mut self, kind: Kind, text: Place) -> Line {
        let line = self.line(kind, text);
        if kind != Kind::Add {
            self.old = self.old.saturating_add(1);
            self.old_left -= 1;
        }
        if kind != Kind::Delete {
            self.new = self.new.saturating_add(1);
            self.new_left -= 1;
        }
        line
    }
}

/// Files by section, then directories before the files beside them.
fn file_order(a: &File, b: &File) -> std::cmp::Ordering {
    fn paths(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        let (mut a, mut b) = (
            a.split(|b| *b == b'/').peekable(),
            b.split(|b| *b == b'/').peekable(),
        );
        while let (Some(left), Some(right)) = (a.next(), b.next()) {
            let order = b
                .peek()
                .is_some()
                .cmp(&a.peek().is_some())
                .then_with(|| left.cmp(right));
            if !order.is_eq() {
                return order;
            }
        }
        std::cmp::Ordering::Equal
    }
    a.section
        .cmp(&b.section)
        .then_with(|| paths(&a.raw_path, &b.raw_path))
}

fn hunk_range(text: &str) -> Option<(u32, u32, u32, u32)> {
    let text = text.strip_prefix("@@ -")?;
    let (old, rest) = text.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    fn range(s: &str) -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    }
    let (a, b) = range(old)?;
    let (c, d) = range(new)?;
    Some((a, b, c, d))
}

fn header_paths(header: &str) -> (Vec<u8>, Vec<u8>) {
    if header.starts_with('"') {
        let mut escaped = false;
        for (i, c) in header.char_indices().skip(1) {
            if c == '"' && !escaped {
                let (a, b) = header.split_at(i + 1);
                return (strip_side(unquote(a)), strip_side(unquote(b.trim_start())));
            }
            escaped = c == '\\' && !escaped;
        }
    }
    // Git leaves spaces unquoted. For same-path headers, match both sides
    // before treating a literal " b/" inside the filename as the separator.
    if let Some(paths) = header.strip_prefix("a/") {
        for (index, _) in paths.match_indices(" b/") {
            let (a, b) = paths.split_at(index);
            if b.strip_prefix(" b/") == Some(a) {
                return (a.as_bytes().to_vec(), a.as_bytes().to_vec());
            }
        }
    }
    if let Some((a, b)) = header.rsplit_once(" b/") {
        return (strip_side(unquote(a)), b.as_bytes().to_vec());
    }
    (header.as_bytes().to_vec(), header.as_bytes().to_vec())
}

fn strip_side(path: Vec<u8>) -> Vec<u8> {
    path.strip_prefix(b"a/")
        .or_else(|| path.strip_prefix(b"b/"))
        .unwrap_or(&path)
        .to_vec()
}

fn patch_path(path: &str) -> Vec<u8> {
    strip_side(unquote(path.split('\t').next().unwrap_or(path)))
}

/// Decode Git's C-quoted paths, including octal-encoded UTF-8 bytes.
fn unquote(path: &str) -> Vec<u8> {
    let Some(path) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return path.as_bytes().to_vec();
    };
    let mut bytes = path.bytes().peekable();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let Some(b) = bytes.next() else { break };
        if (b'0'..=b'7').contains(&b) {
            let mut value = u16::from(b - b'0');
            for _ in 0..2 {
                if bytes.peek().is_some_and(|b| (b'0'..=b'7').contains(b)) {
                    value = value * 8 + u16::from(bytes.next().unwrap() - b'0');
                } else {
                    break;
                }
            }
            out.push(value as u8);
        } else {
            out.push(match b {
                b'n' => b'\n',
                b't' => b'\t',
                b'r' => b'\r',
                b'b' => 8,
                b'f' => 12,
                b'v' => 11,
                b'a' => 7,
                _ => b,
            });
        }
    }
    out
}

/// The changes rows of a [`DiffView`] select, for staging: files selected
/// whole, and the hunks selected of the others.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Indexes of the files selected whole.
    pub whole: Vec<usize>,
    /// Files with only some hunks selected, and those hunks' raw lines.
    pub partial: Vec<(usize, Vec<Range<usize>>)>,
}

impl Selection {
    /// Indexes of every file with selected changes.
    pub fn files(&self) -> impl Iterator<Item = usize> + '_ {
        self.whole
            .iter()
            .copied()
            .chain(self.partial.iter().map(|(file, _)| *file))
    }
}

#[derive(Clone, Debug)]
struct Segment {
    raw: Range<usize>,
    start: u64,
    fold: bool,
    expanded: bool,
}

impl Segment {
    /// Push the rows of `raw` shown in full, with a divider before every
    /// file after the first.
    fn push_shown(segments: &mut Vec<Segment>, diff: &Diff, raw: Range<usize>) {
        let shown = |raw| Segment {
            raw,
            start: 0,
            fold: false,
            expanded: false,
        };
        let mut begin = raw.start;
        for line in raw.clone() {
            if line > 0 && diff.lines[line].kind == Kind::File {
                if begin < line {
                    segments.push(shown(begin..line));
                }
                segments.push(shown(line..line));
                begin = line;
            }
        }
        if begin < raw.end {
            segments.push(shown(begin..raw.end));
        }
    }

    fn len(&self) -> u64 {
        if self.raw.is_empty() {
            2
        } else if self.fold {
            1 + if self.expanded {
                self.raw.len() as u64
            } else {
                0
            }
        } else {
            self.raw.len() as u64
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Projection {
    segments: Vec<Segment>,
    generation: u64,
    total: u64,
}

impl Projection {
    /// The first raw line of each open fold.
    fn open_folds(&self) -> HashSet<usize> {
        let open = self.segments.iter().filter(|segment| segment.expanded);
        open.map(|segment| segment.raw.start).collect()
    }

    fn reindex(&mut self) {
        let mut start = 0;
        for segment in &mut self.segments {
            segment.start = start;
            start += segment.len();
        }
        self.total = start;
        self.generation += 1;
    }
    fn segment(&self, row: u64) -> Option<&Segment> {
        self.segments.get(
            self.segments
                .partition_point(|segment| segment.start + segment.len() <= row),
        )
    }
    fn source_rows(&self, rows: Range<u64>) -> impl Iterator<Item = usize> + '_ {
        (rows.start..rows.end.min(self.total)).filter_map(|row| {
            let segment = self.segment(row)?;
            if segment.raw.is_empty() || (segment.fold && row == segment.start) {
                None
            } else {
                Some(segment.raw.start + (row - segment.start - u64::from(segment.fold)) as usize)
            }
        })
    }

    /// The raw lines that `rows` show.
    fn raw_lines(&self, rows: Range<u64>) -> impl DoubleEndedIterator<Item = Range<usize>> + '_ {
        let first = self
            .segments
            .partition_point(|segment| segment.start + segment.len() <= rows.start);
        let end = self
            .segments
            .partition_point(|segment| segment.start < rows.end);
        let segments = self.segments.get(first..end).unwrap_or_default();
        segments.iter().filter_map(move |segment| {
            if segment.fold && !segment.expanded {
                return None;
            }
            let top = segment.start + u64::from(segment.fold);
            let line = |row: u64| {
                let offset = row.saturating_sub(top) as usize;
                segment.raw.start + offset.min(segment.raw.len())
            };
            let lines = line(rows.start)..line(rows.end);
            (!lines.is_empty()).then_some(lines)
        })
    }

    fn raw_row(&self, row: u64) -> Option<usize> {
        let segment = self.segment(row)?;
        let offset = if segment.raw.is_empty() {
            0
        } else if segment.fold {
            row.saturating_sub(segment.start + 1)
        } else {
            row - segment.start
        };
        Some(segment.raw.start + offset as usize)
    }
    fn display_row(&self, raw: usize) -> u64 {
        let index = self
            .segments
            .partition_point(|segment| segment.raw.end <= raw);
        self.segments.get(index).map_or(self.total, |segment| {
            segment.start
                + if segment.fold && !segment.expanded {
                    0
                } else {
                    (raw - segment.raw.start) as u64 + u64::from(segment.fold)
                }
        })
    }
}

#[derive(Debug)]
pub struct DiffView {
    pub diff: Arc<Diff>,
    tree: Arc<tree::TreeIndex>,
    commits: Arc<[tree::CommitSection]>,
    context: usize,
    projection: Mutex<Projection>,
    syntax: Arc<SyntaxCache>,
}

impl DiffView {
    pub fn new(diff: Arc<Diff>, context: usize) -> Self {
        Self::with_commits(diff, context, Vec::new())
    }

    /// A view whose file trees list `commits` after the file sections.
    pub fn with_commits(
        diff: Arc<Diff>,
        context: usize,
        commits: Vec<tree::CommitSection>,
    ) -> Self {
        let mut projection = Projection::default();
        let segments = &mut projection.segments;
        let mut begin = 0;
        for fold in diff.context_folds(0..diff.lines.len(), context) {
            Segment::push_shown(segments, &diff, begin..fold.start);
            begin = fold.end;
            segments.push(Segment {
                raw: fold,
                start: 0,
                fold: true,
                expanded: false,
            });
        }
        Segment::push_shown(segments, &diff, begin..diff.lines.len());
        projection.reindex();
        Self {
            syntax: Arc::new(SyntaxCache::new(Arc::clone(&diff))),
            tree: Arc::new(tree::TreeIndex::new(&diff, &commits)),
            commits: commits.into(),
            context,
            diff,
            projection: Mutex::new(projection),
        }
    }

    /// Independent folds over the same immutable patch, tree index and syntax cache.
    pub fn fork(&self) -> Self {
        Self {
            diff: Arc::clone(&self.diff),
            tree: Arc::clone(&self.tree),
            commits: Arc::clone(&self.commits),
            context: self.context,
            projection: Mutex::new(self.projection.lock().unwrap().clone()),
            syntax: Arc::clone(&self.syntax),
        }
    }

    /// Unchanged lines that closed folds leave around each change.
    pub fn context(&self) -> usize {
        self.context
    }

    /// The first raw line of each open fold.
    pub fn open_folds(&self) -> HashSet<usize> {
        self.projection.lock().unwrap().open_folds()
    }

    /// The same view with only the folds open that start at `open`.
    pub fn with_open_folds(self, open: &HashSet<usize>) -> Self {
        let mut projection = self.projection.lock().unwrap();
        for segment in &mut projection.segments {
            segment.expanded = segment.fold && open.contains(&segment.raw.start);
        }
        projection.reindex();
        drop(projection);
        self
    }

    /// Gets the text that this view and its forks came without.
    pub fn loader(&self) -> TextLoader {
        TextLoader::new(self)
    }

    pub fn tree(&self) -> tree::DiffTree {
        tree::DiffTree::from_index(Arc::clone(&self.tree))
    }

    pub fn set_wake(&self, wake: crate::Wake) {
        self.syntax.set_wake(wake);
    }

    pub fn file_row(&self, index: usize) -> Option<u64> {
        Some(
            self.projection
                .lock()
                .unwrap()
                .display_row(self.diff.files.get(index)?.start),
        )
    }

    /// One-based source line on the new side, if the displayed row has one.
    pub fn source_line(&self, row: u64) -> Option<u32> {
        let raw = self.projection.lock().unwrap().raw_row(row)?;
        let line = self.diff.lines.get(raw)?;
        matches!(line.kind, Kind::Add | Kind::Context).then_some(line.new)
    }

    pub fn file_at(&self, row: u64) -> Option<usize> {
        let raw = self.projection.lock().unwrap().raw_row(row)?;
        self.diff.file_of(raw)
    }

    pub fn hunk(&self, row: u64, forward: bool) -> Option<u64> {
        self.projected_hunk(&self.projection.lock().unwrap(), row, forward)
    }

    fn projected_hunk(&self, projection: &Projection, row: u64, forward: bool) -> Option<u64> {
        if forward {
            let index = self
                .diff
                .hunks
                .partition_point(|raw| projection.display_row(*raw) <= row);
            self.diff
                .hunks
                .get(index)
                .map(|raw| projection.display_row(*raw))
        } else {
            let index = self
                .diff
                .hunks
                .partition_point(|raw| projection.display_row(*raw) < row);
            index
                .checked_sub(1)
                .map(|index| projection.display_row(self.diff.hunks[index]))
        }
    }

    /// The changes display rows `rows` select. A row of a file header or
    /// the divider above it selects the whole file; any other row selects the
    /// hunk it is in, as `Diff::hunks` defines them with this view's
    /// context. Folded and other unchanged rows outside hunks select nothing.
    /// A file with every hunk selected counts as whole. `None` when nothing
    /// is selected.
    pub fn selection(&self, rows: std::ops::RangeInclusive<u64>) -> Option<Selection> {
        let diff = &self.diff;
        let (lo, hi) = {
            let projection = self.projection.lock().unwrap();
            (
                projection.raw_row(*rows.start())?,
                projection.raw_row(*rows.end())?,
            )
        };
        let file_of = |raw: usize| {
            diff.files
                .partition_point(|file| file.start <= raw)
                .checked_sub(1)
        };
        let mut selection = Selection::default();
        for file in file_of(lo).unwrap_or(0)..=file_of(hi)? {
            if diff.file_lines(file).start <= hi && lo < diff.body_start(file) {
                selection.whole.push(file);
                continue;
            }
            let hunks = diff.hunks(file, self.context);
            let picked: Vec<_> = hunks
                .iter()
                .filter(|hunk| hunk.start <= hi && lo < hunk.end)
                .cloned()
                .collect();
            if !hunks.is_empty() && picked.len() == hunks.len() {
                selection.whole.push(file);
            } else if !picked.is_empty() {
                selection.partial.push((file, picked));
            }
        }
        let any = selection.files().next().is_some();
        any.then_some(selection)
    }

    /// Toggle the fold containing `row`, returning its marker row for anchoring.
    pub fn toggle_fold(&self, row: u64) -> Option<u64> {
        let mut projection = self.projection.lock().unwrap();
        let index = projection
            .segments
            .partition_point(|segment| segment.start + segment.len() <= row);
        let segment = projection.segments.get_mut(index)?;
        if !segment.fold {
            return None;
        }
        segment.expanded = !segment.expanded;
        let row = segment.start;
        projection.reindex();
        Some(row)
    }

    /// Restore expanded source ranges and semantic cursor/viewport anchors from
    /// a previous snapshot. File identity and source line numbers survive changes
    /// in file ordering and fold sizes; raw display offsets do not.
    pub fn restore(&self, previous: &Self, cursor: u64, top: u64) -> (Option<u64>, Option<u64>) {
        if std::ptr::eq(self, previous) {
            return (Some(cursor), Some(top));
        }
        let (anchors, expanded) = {
            let projection = previous.projection.lock().unwrap();
            let anchors = [cursor, top].map(|row| {
                let segment = projection.segment(row)?;
                Some((
                    projection.raw_row(row)?,
                    segment.fold && row == segment.start,
                    if segment.raw.is_empty() {
                        segment.start + 2 - row
                    } else {
                        0
                    },
                ))
            });
            let expanded: Vec<_> = projection
                .segments
                .iter()
                .filter(|s| s.fold && s.expanded)
                .map(|s| s.raw.clone())
                .collect();
            (anchors, expanded)
        };
        let files = self
            .diff
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| ((file.section, file.raw_path.as_slice()), index))
            .collect();
        let restore_raw = |raw| self.restore_raw(&previous.diff, &files, raw);
        let mut ranges: Vec<_> = expanded
            .into_iter()
            .filter_map(|range| {
                let restored = restore_raw(range.start)?..restore_raw(range.end - 1)? + 1;
                (!restored.is_empty()).then_some(restored)
            })
            .collect();
        ranges.sort_by_key(|range| range.start);
        let mut expanded: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            if let Some(last) = expanded.last_mut().filter(|last| last.end >= range.start) {
                last.end = last.end.max(range.end);
            } else {
                expanded.push(range);
            }
        }
        let mut projection = self.projection.lock().unwrap();
        let mut changed = false;
        for segment in &mut projection.segments {
            if !segment.fold {
                continue;
            }
            let index = expanded.partition_point(|range| range.end <= segment.raw.start);
            let open = expanded
                .get(index)
                .is_some_and(|range| range.start < segment.raw.end);
            changed |= segment.expanded != open;
            segment.expanded = open;
        }
        if changed {
            projection.reindex();
        }
        let [cursor, top] = anchors.map(|anchor| {
            let (raw, marker, separator) = anchor?;
            let raw = restore_raw(raw)?;
            let row = projection.display_row(raw);
            Some(if marker {
                projection
                    .segment(row)
                    .filter(|s| s.fold)
                    .map_or(row, |s| s.start)
            } else {
                row.saturating_sub(separator)
            })
        });
        (cursor, top)
    }

    fn restore_raw(
        &self,
        previous: &Diff,
        files: &HashMap<(Section, &[u8]), usize>,
        raw: usize,
    ) -> Option<usize> {
        let file = previous
            .files
            .partition_point(|file| file.start <= raw)
            .checked_sub(1)?;
        let old_file = &previous.files[file];
        let file = *files.get(&(old_file.section, old_file.raw_path.as_slice()))?;
        let start = self.diff.files[file].start;
        let end = self
            .diff
            .files
            .get(file + 1)
            .map_or(self.diff.lines.len(), |file| file.start);
        let source = previous.lines.get(raw)?;
        if !matches!(
            source.kind,
            Kind::Context | Kind::Add | Kind::Delete | Kind::Hunk
        ) {
            return Some((start + raw - old_file.start).min(end.saturating_sub(1)));
        }
        let old_side = source.kind != Kind::Add && source.old > 0;
        let line_number = |line: &Line| if old_side { line.old } else { line.new };
        let target = line_number(source);
        let accepts = |line: &Line| {
            if source.kind == Kind::Hunk {
                line.kind == Kind::Hunk
            } else {
                line.kind == Kind::Context
                    || line.kind == if old_side { Kind::Delete } else { Kind::Add }
            }
        };
        let lines = &self.diff.lines[start..end];
        let index = if self.diff.files[file].source_ordered {
            let lower = lines.partition_point(|line| line_number(line) < target);
            if source.kind == Kind::Hunk && lines.get(lower).is_some_and(accepts) {
                Some(lower)
            } else {
                let upper = lines.partition_point(|line| line_number(line) <= target);
                lines[..upper].iter().rposition(accepts).or_else(|| {
                    lines[upper..]
                        .iter()
                        .position(accepts)
                        .map(|index| upper + index)
                })
            }
        } else {
            // Arbitrary patches can contain overlapping or out-of-order hunks.
            // Only those files need a linear nearest-source fallback.
            lines
                .iter()
                .enumerate()
                .filter(|(_, line)| accepts(line))
                .min_by_key(|(index, line)| {
                    (
                        line_number(line).abs_diff(target),
                        line.kind != source.kind,
                        index.abs_diff(raw - old_file.start),
                    )
                })
                .map(|(index, _)| index)
        };
        Some(start + index.unwrap_or(0))
    }

    fn line(&self, raw: usize, syntax: Option<&Chunk>, theme: &Theme) -> DocumentRow {
        let line = self.diff.lines[raw];
        // A line shows blank until its text is here.
        let source = self.diff.source(raw).unwrap_or_default();
        let file_section = |file: &File| {
            // Name the section only when the files span more than one.
            let files = &self.diff.files;
            (files.first().map(|first| first.section) != files.last().map(|last| last.section))
                .then(|| file.section.name())
        };
        let (text, group, prefix) = match line.kind {
            Kind::File => {
                let file =
                    &self.diff.files[self.diff.files.partition_point(|file| file.start <= raw) - 1];
                let mut text = format!("{}  {}", file.status, display_text(&file.path));
                if let Some(section) = file_section(file) {
                    text.push_str("  ");
                    text.push_str(section);
                }
                (text, "Normal", 0)
            }
            Kind::Add => (format!("+ {}", display_text(source)), "SmeltDiffAddBg", 2),
            Kind::Delete => (
                format!("- {}", display_text(source)),
                "SmeltDiffDeleteBg",
                2,
            ),
            Kind::Context => (format!("  {}", display_text(source)), "Normal", 2),
            Kind::Hunk | Kind::Meta => (display_text(source).into_owned(), "Comment", 0),
        };
        let mut row = styled_row(text, group, prefix);
        if matches!(line.kind, Kind::Add | Kind::Delete) {
            row.decoration.window_bg = theme.resolve(intern(group)).bg;
            row.spans[1].hl = foreground(if line.kind == Kind::Add {
                Color::Green
            } else {
                Color::Red
            });
        } else if line.kind == Kind::File {
            let file =
                &self.diff.files[self.diff.files.partition_point(|file| file.start <= raw) - 1];
            let mut spans = vec![(0, file.status.len(), intern(file.highlight_group()))];
            if let Some(section) = file_section(file) {
                spans.push((
                    row.text.len() - section.len(),
                    row.text.len(),
                    intern("Comment"),
                ));
            }
            for (count, sign, group) in [
                (file.additions, '+', "SmeltDiffAddCount"),
                (file.deletions, '-', "SmeltDiffDeleteCount"),
            ] {
                if count > 0 {
                    row.text.push(' ');
                    let start = row.text.len();
                    row.text.push_str(&format!("{sign}{count}"));
                    spans.push((start, row.text.len(), intern(group)));
                }
            }
            if file.binary {
                row.text.push_str("  binary");
                spans.push((row.text.len() - 6, row.text.len(), intern("Comment")));
            }
            for (start, end, hl) in spans {
                row.spans.push(Span {
                    col_start: smelt_buffer::text::byte_to_cell(&row.text, start)
                        .min(u16::MAX as usize) as u16,
                    col_end: smelt_buffer::text::byte_to_cell(&row.text, end).min(u16::MAX as usize)
                        as u16,
                    hl,
                    meta: SpanMeta::default(),
                    hl_eol: false,
                    on_cursor_row: false,
                });
            }
        }
        if let Some(syntax) = syntax.filter(|_| prefix > 0) {
            let colors = syntax.colors(theme);
            let background = match line.kind {
                Kind::Add => 1,
                Kind::Delete => 2,
                _ => 0,
            };
            // Spans end at bytes of the source of the whole chunk.
            let shown = syntax.source_range(raw);
            // The text may have come after them.
            let spans = shown.filter(|shown| shown.len() == source.len());
            let (base, spans) = spans.map_or((0, &[][..]), |shown| {
                let first = syntax.spans.partition_point(|span| span.end <= shown.start);
                (shown.start, &syntax.spans[first..])
            });
            let (mut byte, mut source_byte) = (usize::from(prefix), 0);
            let mut cells = smelt_buffer::text::CellCursor::new(&row.text);
            for span in spans {
                let end = (span.end - base).min(source.len());
                let start_col = cells.cell(byte);
                // Span columns saturate at `u16::MAX`; nothing past it can show.
                if start_col >= usize::from(u16::MAX) {
                    break;
                }
                byte += display_text(smelt_buffer::text::slice(source, source_byte..end)).len();
                let end_col = cells.cell(byte);
                row.spans.push(Span {
                    col_start: start_col.min(u16::MAX as usize) as u16,
                    col_end: end_col.min(u16::MAX as usize) as u16,
                    hl: colors[span.scope][background],
                    meta: SpanMeta::default(),
                    hl_eol: false,
                    on_cursor_row: false,
                });
                source_byte = end;
                if end == source.len() {
                    break;
                }
            }
            syntax.highlight_inline(
                raw,
                &mut row,
                if line.kind == Kind::Add {
                    "SmeltDiffAddInlineBg"
                } else {
                    "SmeltDiffDeleteInlineBg"
                },
                theme,
            );
        }
        row.decoration.source_line = Some(match line.kind {
            Kind::Add => SourceLine::Diff {
                old: None,
                new: Some(line.new),
            },
            Kind::Delete => SourceLine::Diff {
                old: Some(line.old),
                new: None,
            },
            Kind::Context => SourceLine::Diff {
                old: Some(line.old),
                new: Some(line.new),
            },
            _ => SourceLine::Synthetic,
        });
        row
    }
}

impl RowSource for DiffView {
    fn warm(&self, view: ViewId, rows: Range<u64>) {
        let projection = self.projection.lock().unwrap();
        self.syntax.prepare(
            view,
            &self.diff,
            std::iter::empty(),
            projection.source_rows(rows),
        );
    }

    fn prepare(&self, view: ViewId, viewport: &DocumentViewport) {
        let projection = self.projection.lock().unwrap();
        let selected = projection
            .raw_row(viewport.cursor.unwrap_or(viewport.rows.start))
            .and_then(|raw| self.diff.file_of(raw));
        // Warm the first screen of the previous and next file, as stepping
        // to one shows it from its header. Folds make that screen reach far
        // into a long file's patch, never past its end.
        let height = viewport.rows.end.saturating_sub(viewport.rows.start);
        let adjacent = selected
            .into_iter()
            .flat_map(|file| [file.checked_sub(1), file.checked_add(1)])
            .flatten()
            .filter_map(|file| {
                let start = self.diff.files.get(file)?.start;
                let end = self
                    .diff
                    .files
                    .get(file + 1)
                    .map_or(self.diff.lines.len(), |next| next.start);
                let top = projection.display_row(start);
                Some(
                    projection
                        .source_rows(top..top.saturating_add(height))
                        .take_while(move |&raw| raw < end),
                )
            })
            .flatten();
        // A hunk on this screen is already covered by visible demand.
        let jumps = [
            Some(0),
            Some(projection.total.saturating_sub(height)),
            self.projected_hunk(&projection, viewport.rows.start, false),
            self.projected_hunk(&projection, viewport.rows.end.saturating_sub(1), true),
        ]
        .into_iter()
        .flatten()
        .flat_map(|top| projection.source_rows(top..top.saturating_add(height)));
        self.syntax.prepare(
            view,
            &self.diff,
            projection.source_rows(viewport.rows.clone()),
            adjacent.chain(jumps),
        );
    }

    fn wait_ready(&self, view: ViewId, deadline: std::time::Instant) {
        self.syntax.wait_ready(view, deadline);
    }

    fn release(&self, view: ViewId) {
        if let Some(late) = &self.diff.late {
            late.release(view);
        }
        self.syntax.release(view);
    }

    fn line_number_bounds(&self) -> Option<SourceLine> {
        Some(SourceLine::Diff {
            old: Some(self.diff.max_old),
            new: Some(self.diff.max_new),
        })
    }

    fn snapshot(&self) -> DocumentSnapshot {
        let projection = self.projection.lock().unwrap();
        DocumentSnapshot {
            generation: projection.generation.wrapping_add(self.syntax.generation()),
            total_rows: projection.total,
        }
    }

    fn rows(&self, range: Range<u64>, theme: &Theme) -> Vec<DocumentRow> {
        let projection = self.projection.lock().unwrap();
        let end = range.end.min(projection.total);
        if range.start >= end {
            return Vec::new();
        }
        enum Row {
            Source(usize),
            Fold(bool, usize),
            Blank,
            Divider,
        }
        let rows: Vec<_> = (range.start..end)
            .map(|row| {
                let segment = projection.segment(row).unwrap();
                if segment.raw.is_empty() {
                    if row == segment.start {
                        Row::Blank
                    } else {
                        Row::Divider
                    }
                } else if segment.fold && row == segment.start {
                    Row::Fold(segment.expanded, segment.raw.len())
                } else {
                    let offset = row - segment.start - u64::from(segment.fold);
                    Row::Source(segment.raw.start + offset as usize)
                }
            })
            .collect();
        let chunks = self.syntax.cached(
            &self.diff,
            rows.iter().filter_map(|row| {
                if let Row::Source(raw) = row {
                    Some(*raw)
                } else {
                    None
                }
            }),
        );
        rows.into_iter()
            .map(|row| match row {
                Row::Source(raw) => {
                    let chunk = chunks
                        .range(..=raw)
                        .next_back()
                        .map(|(_, chunk)| chunk.as_ref())
                        .filter(|chunk| chunk.raw.contains(&raw));
                    self.line(raw, chunk, theme)
                }
                Row::Blank => DocumentRow::default(),
                Row::Divider => DocumentRow {
                    decoration: LineDecoration {
                        horizontal_rule: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                Row::Fold(expanded, count) => styled_row(
                    format!(
                        "{} {count} unchanged lines",
                        if expanded { "▼" } else { "▶" }
                    ),
                    "Comment",
                    0,
                ),
            })
            .collect()
    }

    fn is_pending(&self) -> bool {
        self.syntax.pending()
    }

    fn unread_row(&self, rows: Range<u64>, forward: bool) -> Option<u64> {
        self.diff.late.as_ref()?;
        let projection = self.projection.lock().unwrap();
        let mut raws = projection.raw_lines(rows).flatten();
        let unread = |raw: &usize| self.diff.source(*raw).is_none();
        let raw = if forward {
            raws.find(unread)
        } else {
            raws.rfind(unread)
        }?;
        Some(projection.display_row(raw))
    }

    fn seek_text(&self, view: ViewId, rows: Range<u64>) {
        let Some(late) = &self.diff.late else {
            return;
        };
        let lines = self.projection.lock().unwrap().raw_lines(rows).collect();
        late.seek(view, lines);
        self.syntax.wake_loader();
    }

    fn sought_text(&self, view: ViewId) -> TextStatus {
        self.diff.sought_text(view)
    }

    fn search_text(&self, rows: Range<u64>, visit: &mut dyn FnMut(u64, Option<&str>)) -> bool {
        let projection = self.projection.lock().unwrap();
        for row in rows.start..rows.end.min(projection.total) {
            let segment = projection.segment(row).unwrap();
            if segment.raw.is_empty() {
                visit(row, Some(""));
                continue;
            }
            if segment.fold && row == segment.start {
                visit(row, None);
                continue;
            }
            let raw = segment.raw.start + (row - segment.start - u64::from(segment.fold)) as usize;
            if self.diff.lines[raw].kind == Kind::File {
                visit(row, None);
                continue;
            }
            // Rendered rows show the source as `display_text` after a prefix
            // that search never matches, so the source alone decides.
            visit(
                row,
                Some(&display_text(self.diff.source(raw).unwrap_or_default())),
            );
        }
        true
    }
}

fn styled_row(text: String, group: &str, prefix: u16) -> DocumentRow {
    let mut spans = vec![Span {
        col_start: 0,
        col_end: u16::MAX,
        hl: intern(group),
        meta: SpanMeta::default(),
        hl_eol: true,
        on_cursor_row: false,
    }];
    if prefix > 0 {
        spans.push(Span {
            col_start: 0,
            col_end: prefix,
            hl: intern("Comment"),
            meta: SpanMeta::unselectable(),
            hl_eol: false,
            on_cursor_row: false,
        });
    }
    DocumentRow {
        text,
        spans,
        decoration: LineDecoration {
            pre_formatted: true,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static THEME: std::sync::LazyLock<Theme> = std::sync::LazyLock::new(Theme::default);

    fn highlighted(view: &DiffView, range: Range<u64>) -> Vec<DocumentRow> {
        let _subscription = subscribe(view, range.clone());
        view.rows(range, &THEME)
    }

    /// Show `range` in a viewport and wait until its syntax is cached. The
    /// cache keeps oversized chunks only while the viewport stays subscribed.
    fn subscribe(view: &DiffView, range: Range<u64>) -> smelt_buffer::document::RowView {
        let subscription = smelt_buffer::document::RowView::new(Arc::new(view.fork()));
        subscription.prepare(&DocumentViewport {
            rows: range.clone(),
            width: 100,
            cursor: Some(range.start),
        });
        let deadline = smelt_test_support::wait::deadline();
        while view.is_pending() || !view.syntax.settled(&view.diff) {
            assert!(
                std::time::Instant::now() < deadline,
                "syntax worker stalled"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        subscription
    }

    #[test]
    fn jump_targets_are_warmed_in_projected_coordinates() {
        let patch = "diff --git a/a.rs b/a.rs\n@@ -0,0 +1,5000 @@\n".to_owned()
            + &"+fn start() {}\n".repeat(5000)
            + "@@ -0,0 +5100,5000 @@\n"
            + &"+fn last() {}\n".repeat(5000);
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let _subscription = subscribe(&view, 0..40);
        let end = view.snapshot().total_rows;
        for target in [view.hunk(10, true).unwrap(), end - 40] {
            let rows = view.rows(target..target + 40, &THEME);
            assert!(
                rows.iter()
                    .filter(|row| row.text.contains("fn last"))
                    .count()
                    > 35
            );
            assert!(rows
                .iter()
                .filter(|row| row.text.contains("fn last"))
                .all(|row| row.spans.len() > 3));
        }
    }

    #[test]
    fn waiting_view_returns_once_its_rows_have_syntax() {
        let patch = "diff --git a/a.rs b/a.rs\n@@ -0,0 +1,400 @@\n".to_string()
            + &"+fn f() { let x = 1; }\n".repeat(400);
        let view = Arc::new(DiffView::new(Arc::new(Diff::parse(patch)), 3));
        let subscription = smelt_buffer::document::RowView::new(view.clone());
        subscription.prepare(&DocumentViewport {
            rows: 300..340,
            width: 80,
            cursor: Some(300),
        });
        subscription.wait_ready(smelt_test_support::wait::deadline());
        assert!(view
            .rows(300..340, &THEME)
            .iter()
            .all(|row| row.spans.len() > 3));
    }

    #[test]
    fn next_file_first_screen_is_warmed_through_its_folds() {
        let patch = "diff --git a/a.rs b/a.rs\n@@ -0,0 +1,40 @@\n".to_string()
            + &"+fn a() {}\n".repeat(40)
            + "diff --git a/b.rs b/b.rs\n@@ -1,600 +1,602 @@\n+fn first() {}\n"
            + &" fn same() { let x = 1; }\n".repeat(600)
            + "+fn last() {}\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let _subscription = subscribe(&view, 0..20);
        let top = view.file_row(1).unwrap();
        let screen = view.rows(top..top + 20, &THEME);
        let last = screen
            .iter()
            .find(|row| row.text.contains("fn last()"))
            .unwrap();
        assert!(last.spans.len() > 3, "{last:?}");
    }

    #[test]
    fn distant_views_keep_independent_demand_and_text_access_never_requests_syntax() {
        use smelt_buffer::document::RowView;
        let patch = "diff --git a/file.txt b/file.txt\n@@ -0,0 +1,30000 @@\n".to_string()
            + &"+plain text\n".repeat(30000);
        let original = Arc::new(DiffView::new(Arc::new(Diff::parse(patch)), 3));
        original.rows(12000..12500, &THEME);
        assert_eq!(original.syntax.stats(), (0, 0, 0));
        assert!(!original.is_pending());
        let independent = Arc::new(original.fork());
        let far = RowView::new(original.clone());
        let near = RowView::new(independent.clone());
        far.prepare(&DocumentViewport {
            rows: 29000..29040,
            width: 80,
            cursor: Some(29000),
        });
        near.prepare(&DocumentViewport {
            rows: 0..40,
            width: 80,
            cursor: Some(0),
        });
        let demand = independent.syntax.demands();
        assert_eq!(demand.0, 2);
        original.rows(8000..8500, &THEME);
        assert_eq!(
            independent.syntax.demands(),
            demand,
            "text access changed viewport demand"
        );
        let deadline = smelt_test_support::wait::deadline();
        while independent.is_pending() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(original.rows(29000..29001, &THEME)[0].spans.len(), 3);
        assert_eq!(independent.rows(2..3, &THEME)[0].spans.len(), 3);
        drop(far);
        drop(original);
        assert_eq!(independent.syntax.demands().0, 1);
        near.prepare(&DocumentViewport {
            rows: 1000..1040,
            width: 80,
            cursor: Some(1000),
        });
        while independent.is_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "dropping a sibling stopped the worker"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(independent.rows(1000..1001, &THEME)[0].spans.len(), 3);
        drop(near);
        assert_eq!(independent.syntax.demands().0, 0);
        assert!(!independent.is_pending());
    }

    #[test]
    fn restoration_distinguishes_source_sides_and_out_of_order_hunks() {
        for body in [
            "@@ -0,0 +1,2 @@\n+first\n+last\n\\ No newline at end of file\n",
            "@@ -1,2 +0,0 @@\n-first\n-last\n\\ No newline at end of file\n",
            "@@ -1,2 +1,3 @@\n first\n-old\n+new\n+added\n\\ No newline at end of file\n",
            "@@ -10 +10 @@\n-ten\n+TEN\n@@ -1 +1 @@\n-one\n+ONE\n",
        ] {
            let patch = format!("diff --git a/z.rs b/z.rs\n{body}");
            let previous = DiffView::new(Arc::new(Diff::parse(patch.clone())), 3);
            let current = DiffView::new(
                Arc::new(Diff::parse(format!(
                    "diff --git a/a.rs b/a.rs\n@@ -0,0 +1 @@\n+first file\n{patch}"
                ))),
                3,
            );
            for row in 0..previous.snapshot().total_rows {
                let (cursor, top) = current.restore(&previous, row, row);
                let cursor = cursor.unwrap();
                assert_eq!(Some(cursor), top);
                assert_eq!(
                    current.rows(cursor..cursor + 1, &THEME)[0].text,
                    previous.rows(row..row + 1, &THEME)[0].text,
                    "anchor at row {row} in {body}"
                );
            }
        }
    }

    #[test]
    fn restored_folds_and_source_anchors_survive_insertions_and_file_reordering() {
        let patch = "diff --git a/z.rs b/z.rs\n@@ -1,101 +1,101 @@\n".to_string()
            + &(1..=100)
                .map(|i| format!(" context {i}\n"))
                .collect::<String>()
            + "-old\n+new\n";
        let previous = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        previous.toggle_fold(5).unwrap();
        let independent = previous.fork();
        independent.toggle_fold(5).unwrap();
        assert_eq!(previous.snapshot().total_rows, 105);
        assert_eq!(independent.snapshot().total_rows, 11);
        let patch = "diff --git a/a.rs b/a.rs\n@@ -0,0 +1 @@\n+added file\n\
                     diff --git a/z.rs b/z.rs\n@@ -1,101 +1,102 @@\n+inserted first\n"
            .to_string()
            + &(1..=100)
                .map(|i| format!(" context {i}\n"))
                .collect::<String>()
            + "-old\n+new\n";
        let current = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let (cursor, top) = current.restore(&previous, 39, 30);
        let cursor = cursor.unwrap();
        let top = top.unwrap();
        assert_eq!(
            current.rows(cursor..cursor + 1, &THEME)[0].text,
            previous.rows(39..40, &THEME)[0].text
        );
        assert_eq!(
            current.rows(top..top + 1, &THEME)[0].text,
            previous.rows(30..31, &THEME)[0].text
        );
        assert_eq!(current.snapshot().total_rows, 111);
        assert_eq!(previous.snapshot().total_rows, 105);
    }

    /// Every row's colours equal a full parse of its side's whole source,
    /// whichever order the rows are first requested in.
    fn assert_syntax_matches_full_sides(view: &DiffView, path: &str) {
        use crate::content::highlight::source::{syntax_color, Syntax, SyntaxParser};
        let theme = crate::content::highlight::syntax_theme(&THEME);
        let highlighter = syntect::highlighting::Highlighter::new(theme);
        let fresh = || [0, 1].map(|_| SyntaxParser::new(Syntax::for_path(path)));
        let mut parsers = fresh();
        let mut expected = Vec::new();
        for (raw, line) in view.diff.lines.iter().enumerate() {
            let side = match line.kind {
                Kind::Hunk => {
                    parsers = fresh();
                    continue;
                }
                Kind::Delete => 0,
                Kind::Context | Kind::Add => 1,
                _ => continue,
            };
            let source = view.diff.source(raw).unwrap();
            let text = &format!("{source}\n");
            if line.kind == Kind::Context {
                parsers[0].line(text, |_, _| {});
            }
            let cell = |byte: usize| {
                let prefix = display_text(smelt_buffer::text::slice(source, 0..byte));
                smelt_buffer::text::byte_to_cell(&prefix, prefix.len())
            };
            let mut cells = vec![None; cell(source.len())];
            parsers[side].line(text, |bytes, stack| {
                let end = bytes.end.min(source.len());
                if bytes.start < end {
                    let color = syntax_color(highlighter.style_for_stack(stack).foreground);
                    cells[cell(bytes.start)..cell(end)].fill(Some(color));
                }
            });
            expected.push((raw, cells));
        }
        for (raw, colors) in expected.into_iter().rev() {
            let row = view.projection.lock().unwrap().display_row(raw);
            let rendered = highlighted(view, row..row + 1).pop().unwrap();
            let mut actual = vec![None; colors.len()];
            for span in rendered.spans.iter().skip(2) {
                let a = usize::from(span.col_start)
                    .saturating_sub(2)
                    .min(actual.len());
                let b = usize::from(span.col_end)
                    .saturating_sub(2)
                    .min(actual.len());
                actual[a..b].fill(THEME.resolve(span.hl).fg);
            }
            assert_eq!(actual, colors, "row {raw}: {}", rendered.text);
        }
    }

    #[test]
    fn search_text_is_the_matchable_tail_of_every_rendered_row() {
        let patch = "diff --git a/a.rs b/a.rs\n@@ -1,12 +1,12 @@\n".to_string()
            + &" context\n".repeat(8)
            + "-\told\u{1b}\n+new \u{85}é\n context\n\\ No newline at end of file\n"
            + "diff --git a/b.rs b/b.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 1);
        let total = view.projection.lock().unwrap().total;
        let rendered = view.rows(0..total, &THEME);
        let mut visited = Vec::new();
        assert!(view.search_text(0..total, &mut |row, text| {
            visited.push(row);
            if let Some(text) = text {
                let row_text = &rendered[row as usize].text;
                assert!(
                    row_text.ends_with(text),
                    "row {row}: {row_text:?} vs {text:?}"
                );
            }
        }));
        assert_eq!(visited, (0..total).collect::<Vec<_>>());
    }

    #[test]
    fn syntax_matches_full_source_on_both_sides_after_folds_and_random_seeks() {
        let patch = "diff --git a/code.rs b/code.rs\n@@ -1,205 +1,205 @@\n /* comment\n".to_string()
            + &" still a comment\n".repeat(200)
            + " */\n-/* old-only comment\n+let value = \"new\";\n let common = 42;\n-*/\n+\tlet end = \"界 e\u{301}\u{1b}\";\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        assert!(view.toggle_fold(5).is_some());
        assert_syntax_matches_full_sides(&view, "code.rs");
    }

    #[test]
    fn syntax_windows_match_full_source_beyond_the_lookback() {
        let mut body = String::new();
        for i in 0..1500 {
            body += &format!(" fn f{i}(x: u32) -> u32 {{\n     let y = x + {i}; // note\n");
            if i % 100 == 50 {
                body += &format!("-    y * {i}\n+    y.pow({i}) as u32\n");
            } else {
                body += "     y * 2\n";
            }
            body += " }\n \n";
            if i == 1000 {
                body += " /*\n";
                body += &"     inside a long comment\n".repeat(2400);
                body += " */\n";
            }
        }
        let old = body.lines().filter(|line| !line.starts_with('+')).count();
        let new = body.lines().filter(|line| !line.starts_with('-')).count();
        let patch = format!("diff --git a/b.rs b/b.rs\n@@ -1,{old} +1,{new} @@\n{body}");
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 10_000);
        assert_syntax_matches_full_sides(&view, "b.rs");
    }

    #[test]
    fn huge_single_line_rows_render_in_one_pass() {
        let line = |ms: u32| {
            let frames = format!("{{\"ms\":{ms},\"l\":[\"\\u001b[1m日本 frame\"]}},").repeat(8_000);
            format!("{{\"frames\":[{frames}]}}")
        };
        let patch = format!(
            "diff --git a/replay.json b/replay.json\n@@ -1 +1 @@\n-{}\n+{}\n",
            line(56),
            line(104)
        );
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let _subscription = subscribe(&view, 0..4);
        let started = std::time::Instant::now();
        let rows = view.rows(0..4, &THEME);
        let elapsed = started.elapsed();
        assert!(elapsed.as_secs() < 2, "rendering took {elapsed:?}");
        let added = &rows[3];
        assert!(added.spans.len() > 1_000, "{} spans", added.spans.len());
        let cells = smelt_buffer::text::byte_to_cell(&added.text, added.text.len());
        assert!(cells > usize::from(u16::MAX), "{cells} cells");
        let last = added.spans.iter().map(|span| span.col_start).max().unwrap();
        assert!(last < u16::MAX, "spans start past the span column range");
    }

    #[test]
    fn distant_seeks_parse_a_bounded_window() {
        let patch = "diff --git a/large.rs b/large.rs\n@@ -0,0 +1,100000 @@\n".to_string()
            + &"+fn value() -> u32 {\n+    compute(42, \"hello\")\n+}\n".repeat(33333);
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let rows = highlighted(&view, 99000..99040);
        assert!(rows[0].spans.len() > 3, "{:?}", rows[0]);
        let (chunks, _, parsed) = view.syntax.stats();
        // At most two visible chunks, their neighbors and two ends.
        assert!(chunks <= 8, "{chunks} chunks");
        assert!(
            parsed < chunks as u64 * 4096,
            "seek parsed {parsed} rows for {chunks} chunks"
        );
    }

    #[test]
    fn shared_syntax_cache_keeps_explicit_themes_isolated() {
        let view = DiffView::new(
            Arc::new(Diff::parse(
                "diff --git a/main.rs b/main.rs\n@@ -1 +1 @@\n-let answer = \"old\";\n+let answer = \"new\";\n".into(),
            )),
            3,
        );
        let _subscription = subscribe(&view, 0..4);
        let sibling = view.fork();
        let snapshot = view.snapshot();
        let mut dark = Theme::default();
        dark.set(
            "SmeltDiffAddBg",
            crate::style::Style::new().bg(Color::DarkGreen),
        );
        dark.set(
            "SmeltDiffAddInlineBg",
            crate::style::Style::new().bg(Color::Green),
        );
        let mut light = dark.clone();
        light.set_light(true);
        light.set(
            "SmeltDiffAddBg",
            crate::style::Style::new().bg(Color::DarkBlue),
        );
        light.set(
            "SmeltDiffAddInlineBg",
            crate::style::Style::new().bg(Color::Blue),
        );
        let first = view.rows(3..4, &dark).pop().unwrap();
        let second = sibling.rows(3..4, &light).pop().unwrap();
        assert_eq!(first.text, second.text);
        assert_eq!(first.decoration.window_bg, Some(Color::DarkGreen));
        assert_eq!(second.decoration.window_bg, Some(Color::DarkBlue));
        assert!(first
            .spans
            .iter()
            .any(|span| dark.resolve(span.hl).bg == Some(Color::Green)));
        assert!(second
            .spans
            .iter()
            .any(|span| light.resolve(span.hl).bg == Some(Color::Blue)));
        assert!(first
            .spans
            .iter()
            .zip(&second.spans)
            .any(|(a, b)| { dark.resolve(a.hl).fg != light.resolve(b.hl).fg }));
        assert_eq!(view.rows(3..4, &dark)[0].spans, first.spans);
        assert_eq!(view.snapshot(), snapshot);
        assert_eq!(sibling.snapshot(), snapshot);
    }

    #[test]
    fn syntax_is_lazy_thread_safe_and_coalesces_runs() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<DiffView>();
        let patch = "diff --git a/file.txt b/file.txt\n@@ -0,0 +1,10000 @@\n".to_string()
            + &"+plain text\n".repeat(10000);
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        assert_eq!(
            view.syntax.stats(),
            (0, 0, 0),
            "opening parsed offscreen syntax"
        );
        let rows = highlighted(&view, 0..40);
        assert_eq!(rows[2].spans.len(), 3);
        let (chunks, bytes, parsed) = view.syntax.stats();
        // The visible chunk and its neighbor, plus two for the last screen.
        assert_eq!(chunks, 4);
        // Each row has its offset, but equal runs share one span.
        assert!(bytes < 2048 + chunks * 128 * std::mem::size_of::<u32>());
        assert!(parsed <= 256, "viewport parsed {parsed} rows");
    }

    #[test]
    fn syntax_cache_is_bounded_reuses_the_parse_and_notifies_repaints() {
        let patch = "diff --git a/file.rs b/file.rs\n@@ -0,0 +1,21000 @@\n".to_string()
            + &"+let x = 1;\n".repeat(21000);
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        view.set_wake(crate::Wake::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        let generation = view.snapshot().generation;
        for row in (0..20480).step_by(128) {
            highlighted(&view, row..row + 40);
        }
        let (chunks, bytes, parsed) = view.syntax.stats();
        assert_eq!(chunks, 64);
        assert!(bytes < 2 * 1024 * 1024, "{bytes}");
        assert!(view.snapshot().generation > generation);
        assert!(
            wakes.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "syntax never requested a repaint"
        );
        assert!(
            view.syntax.cached(&view.diff, 12000..12001).is_empty(),
            "test did not revisit an evicted chunk"
        );
        highlighted(&view, 12000..12040);
        let rebuilt = view.syntax.stats().2 - parsed;
        assert!(rebuilt <= 128, "retained parse not reused: {rebuilt} rows");
        let parsed = view.syntax.stats().2;
        highlighted(&view, 20000..20040);
        assert_eq!(view.syntax.stats().2, parsed, "cached syntax was reparsed");
        assert_eq!(view.syntax.stats().0, 64);
    }

    #[test]
    fn syntax_workers_release_the_patch_when_closed_idle_or_during_a_seek() {
        use std::time::{Duration, Instant};
        for active in [false, true] {
            let patch = "diff --git a/large.rs b/large.rs\n@@ -0,0 +1,100000 @@\n".to_string()
                + &"+let value = compute(42, \"hello\");\n".repeat(100000);
            let diff = Arc::new(Diff::parse(patch));
            let weak = Arc::downgrade(&diff);
            let view = DiffView::new(diff, 3);
            let subscription = smelt_buffer::document::RowView::new(Arc::new(view.fork()));
            if active {
                subscription.prepare(&DocumentViewport {
                    rows: 99000..99040,
                    width: 100,
                    cursor: Some(99000),
                });
                let deadline = smelt_test_support::wait::deadline();
                while view.syntax.stats().2 == 0 {
                    assert!(Instant::now() < deadline, "worker did not start");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            drop(subscription);
            drop(view);
            let deadline = smelt_test_support::wait::deadline();
            while weak.upgrade().is_some() {
                assert!(
                    Instant::now() < deadline,
                    "closed worker retained its patch"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn unified_patch_indexes_line_numbers_files_and_metadata() {
        let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n same\n-old\n+new\n\\ No newline at end of file\ndiff --git a/b b/b\nnew file mode 100644\n--- /dev/null\n+++ b/b\n@@ -0,0 +1 @@\n+added\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch.into())), 3);
        assert_eq!(view.diff.files.len(), 2);
        assert_eq!(
            (view.diff.files[0].additions, view.diff.files[0].deletions),
            (1, 1)
        );
        assert_eq!(view.diff.files[1].status, "A");
        assert_eq!(view.file_at(view.file_row(1).unwrap()), Some(1));
        let rows = view.rows(0..100, &THEME);
        assert_eq!(rows[4].text, "+ new");
        assert_eq!(view.source_line(3), None);
        assert_eq!(view.source_line(4), Some(2));
        assert_eq!(
            rows[4].decoration.source_line,
            Some(SourceLine::Diff {
                old: None,
                new: Some(2)
            })
        );
        assert!(view.rows(Range { start: 100, end: 0 }, &THEME).is_empty());
        assert!(view.hunk(0, true).is_some());
    }

    #[test]
    fn directory_order_preserves_patch_bytes_syntax_folds_and_hunks() {
        let paths = [
            "z.rs",
            "src.rs",
            "src/z.rs",
            "a.rs",
            "src/nested/z.rs",
            "src/nested/a.rs",
            "界/a.rs",
            "src/a.rs",
        ];
        let patches: Vec<_> = paths.iter().map(|path| {
            format!("diff --git a/{path} b/{path}\n@@ -1,23 +1,23 @@\n /* comment\n{} */\n-let old = 1;\n+let value = \"{path}\";\n", " context\n".repeat(20))
        }).collect();
        let patch = patches.concat();
        let diff = Diff::parse(patch.clone());
        assert_eq!(diff.patch, patch);
        assert_eq!(
            diff.files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            [
                "src/nested/a.rs",
                "src/nested/z.rs",
                "src/a.rs",
                "src/z.rs",
                "界/a.rs",
                "a.rs",
                "src.rs",
                "z.rs"
            ]
        );
        let view = DiffView::new(Arc::new(diff), 3);
        for index in (0..paths.len()).rev() {
            let path = &view.diff.files[index].path;
            let expected = DiffView::new(
                Arc::new(Diff::parse(
                    patches[paths.iter().position(|p| p == path).unwrap()].clone(),
                )),
                3,
            );
            let start = view.file_row(index).unwrap();
            assert_eq!(view.file_at(start), Some(index));
            for expanded in [false, true] {
                if expanded {
                    assert_eq!(view.toggle_fold(start + 5), Some(start + 5));
                    assert_eq!(expected.toggle_fold(5), Some(5));
                }
                let total = expected.snapshot().total_rows;
                let actual = highlighted(&view, start..start + total);
                let expected_rows = highlighted(&expected, 0..total);
                for (a, e) in actual.iter().zip(&expected_rows) {
                    assert_eq!(a.text, e.text, "{path}");
                    assert_eq!(a.spans, e.spans, "{path}: {}", a.text);
                    assert_eq!(a.decoration.source_line, e.decoration.source_line);
                }
                assert_eq!(actual.len(), expected_rows.len());
                assert_eq!(
                    view.hunk(start, true),
                    expected.hunk(0, true).map(|row| start + row)
                );
            }
        }
    }

    #[test]
    fn context_folds_expand_without_reindexing_patch_text() {
        let mut patch = "diff --git a/x b/x\n@@ -1,21 +1,21 @@\n".to_string();
        for _ in 0..20 {
            patch.push_str(" unchanged\n");
        }
        patch.push_str("-old\n+new\n");
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let total = view.snapshot().total_rows;
        assert_eq!(total, 11);
        assert!(view.rows(5..6, &THEME)[0].text.contains("14 unchanged"));
        assert_eq!(view.toggle_fold(5), Some(5));
        assert_eq!(view.snapshot().total_rows, total + 14);
        assert_eq!(view.toggle_fold(10), Some(5));
        assert_eq!(view.snapshot().total_rows, total);
    }

    #[test]
    fn change_navigation_crosses_full_context_folds_and_files() {
        let patch = "diff --git a/a b/a\n@@ -1,12 +1,12 @@\n-old\n+new\n".to_string()
            + &" context\n".repeat(10)
            + "-old end\n+new end\ndiff --git a/b b/b\n@@ -0,0 +1 @@\n+added\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let first = view.hunk(0, true).unwrap();
        let second = view.hunk(first, true).unwrap();
        let third = view.hunk(second, true).unwrap();
        assert_eq!(view.rows(first..first + 1, &THEME)[0].text, "- old");
        assert_eq!(view.rows(second..second + 1, &THEME)[0].text, "- old end");
        assert_eq!(view.file_at(third), Some(1));
        assert_eq!(view.hunk(third, true), None);
        assert_eq!(view.hunk(second, false), Some(first));
        assert_eq!(view.hunk(first, false), None);
        assert_eq!(view.toggle_fold(first + 5), Some(first + 5));
        assert_eq!(view.hunk(first, true), Some(second + 4));
        assert_eq!(view.file_at(u64::MAX), None);
        assert_eq!(view.toggle_fold(u64::MAX), None);
    }

    #[test]
    fn hunk_selection_builds_partial_patches_both_ways_and_takes_whole_files() {
        let patch = "diff --git a/a b/a\n@@ -1,12 +1,12 @@\n-old\n+new\n".to_string()
            + &" context\n".repeat(10)
            + "-old end\n+new end\n\\ No newline at end of file\n"
            + "diff --git a/b b/b\n@@ -0,0 +1 @@\n+added\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
        let first = view.hunk(0, true).unwrap();
        let second = view.hunk(first, true).unwrap();
        let added = view.hunk(second, true).unwrap();

        let only_first = view.selection(first..=first + 1).unwrap();
        assert!(only_first.whole.is_empty());
        assert_eq!(
            view.diff.patch(&only_first.partial, false).unwrap(),
            "diff --git a/a b/a\n@@ -1,12 +1,12 @@\n-old\n+new\n".to_string()
                + &" context\n".repeat(10)
                + " old end\n"
        );
        let only_second = view.selection(second..=second).unwrap();
        assert_eq!(
            view.diff.patch(&only_second.partial, true).unwrap(),
            "diff --git a/a b/a\n@@ -1,12 +1,12 @@\n new\n".to_string()
                + &" context\n".repeat(10)
                + "-old end\n+new end\n\\ No newline at end of file\n"
        );

        // Both hunks are all of `a`; a header row picks all of `b`.
        let both = view.selection(first..=second).unwrap();
        assert_eq!((both.whole, both.partial.len()), (vec![0], 0));
        let header = view.file_row(1).unwrap();
        let mixed = view.selection(second..=header).unwrap();
        assert_eq!(mixed.files().collect::<Vec<_>>(), vec![1, 0]);
        assert_eq!(view.selection(added..=added).unwrap().whole, vec![1]);

        // Folded context selects nothing, and expanding it neither selects
        // it nor merges the hunks around it.
        let fold = first + 5;
        assert_eq!(view.selection(fold..=fold), None);
        assert_eq!(view.toggle_fold(fold), Some(fold));
        assert_eq!(view.selection(fold + 2..=fold + 2), None);
        assert_eq!(view.selection(first..=first), Some(only_first));
    }

    #[test]
    fn partial_patches_shift_later_hunk_postimages() {
        let original =
            "diff --git a/c b/c\n@@ -1,3 +1,1 @@\n-x\n-y\n c\n@@ -10,1 +8,2 @@\n d\n+z\n";
        let diff = Diff::parse(original.to_string());
        let all = diff.file_lines(0);
        let second = diff.hunks(0, 3)[1].clone();
        assert_eq!(diff.patch(&[(0, vec![all])], false).unwrap(), original);
        assert_eq!(
            diff.patch(&[(0, vec![second.clone()])], false).unwrap(),
            "diff --git a/c b/c\n@@ -10,1 +10,2 @@\n d\n+z\n"
        );
        assert_eq!(
            diff.patch(&[(0, vec![second])], true).unwrap(),
            "diff --git a/c b/c\n@@ -8,1 +8,2 @@\n d\n+z\n"
        );
    }

    #[test]
    #[ignore = "timed benchmark: cargo xtask bench diff"]
    fn diff_index_benchmark() {
        use smelt_test_support::bench;
        use std::time::Instant;
        for count in [10_000, 1_000_000] {
            for context in [false, true] {
                let patch = format!(
                    "diff --git a/large.rs b/large.rs\n@@ -1,{} +1,{} @@\n",
                    if context { count + 1 } else { 1 },
                    count + 1
                ) + &if context {
                    " let value = compute(42, \"hello\"); // context\n"
                } else {
                    "+let value = compute(42, \"hello\"); // addition\n"
                }
                .repeat(count)
                    + "-old\n+new\n";
                let start = Instant::now();
                let view = DiffView::new(Arc::new(Diff::parse(patch)), 3);
                let load = start.elapsed();
                let mut samples = Vec::new();
                for i in 0..200 {
                    let start = Instant::now();
                    if context {
                        assert_eq!(view.toggle_fold(5), Some(5));
                    }
                    let total = view.snapshot().total_rows;
                    let row = if i % 2 == 0 {
                        total.saturating_sub(40)
                    } else {
                        0
                    };
                    let rows = std::hint::black_box(view.rows(row..row + 40, &THEME));
                    assert!(rows.len() <= 40);
                    samples.push(start.elapsed());
                }
                let case = format!(
                    "index-{count}-rows-{}",
                    if context { "context" } else { "added" }
                );
                bench::record_durations("diff", &case, "load", &[load]);
                bench::record_durations("diff", &case, "viewport", &samples);
                bench::record(
                    "diff",
                    &case,
                    "indexed",
                    "bytes",
                    &[view.diff.indexed_bytes() as f64],
                );
                samples.sort();
                assert!(samples[190] < std::time::Duration::from_millis(16));
                if !cfg!(debug_assertions) {
                    assert!(load < std::time::Duration::from_secs(1));
                }
                if context {
                    assert_eq!(view.toggle_fold(5), Some(5));
                }
                let ready = highlighted(&view, 0..40);
                assert!(ready[2].spans.len() > 3, "warm viewport lacks syntax");
                let mut samples = Vec::new();
                for _ in 0..200 {
                    let start = Instant::now();
                    std::hint::black_box(view.rows(0..40, &THEME));
                    samples.push(start.elapsed());
                }
                bench::record_durations("diff", &case, "cached_viewport", &samples);
                samples.sort();
                assert!(samples[190] < std::time::Duration::from_millis(16));
            }
        }
    }

    #[test]
    fn quoted_paths_and_controls_are_safe() {
        let patch = "diff --git \"a/hi\\t\\303\\251\" \"b/hi\\t\\303\\251\"\nnew file mode 100644\n@@ -0,0 +1 @@\n+\u{1b}[31m界\tend\n";
        let view = DiffView::new(Arc::new(Diff::parse(patch.into())), 3);
        assert_eq!(view.diff.files[0].path, "hi\té");
        let rows = view.rows(0..10, &THEME);
        assert!(!rows.iter().any(|row| row.text.contains('\u{1b}')));
        assert!(rows.last().unwrap().text.contains("界    end"));
    }
}
