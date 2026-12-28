//! A diff view as data, for another process.
//!
//! It has the structure of the patch: headers, hunks, and how many lines of
//! which kind follow each other. The text of the first lines comes with it, and
//! that of the others once somebody asks (see [`late`](super::late)).

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use super::late::LateText;
use super::{tree, Diff, DiffView, Kind, Section};

/// Bytes of shown lines that come with the structure. Most diffs fit, so they
/// need no second request.
const FIRST_BYTES: usize = 256 * 1024;

/// Bytes of an answer to a request for lines. The last line may exceed it.
const ANSWER_BYTES: usize = 128 * 1024;

/// Marks a run of lines without their text, such as `= 12` for context lines.
const RUN: char = '=';

/// How the patch of a file starts.
const PATCH: &str = "diff --git ";

/// The kind of a line of a hunk by its first character.
pub(super) fn body_kind(text: &str) -> Kind {
    match text.as_bytes().first() {
        Some(b' ') => Kind::Context,
        Some(b'+') => Kind::Add,
        Some(b'-') => Kind::Delete,
        _ => Kind::Meta,
    }
}

/// The kind and number of the lines that `text` stands for.
pub(super) fn parse_run(text: &str) -> Option<(Kind, u32)> {
    let run = text.strip_prefix(RUN)?;
    let count = run.trim_start_matches([' ', '+', '-']).parse().ok()?;
    Some((body_kind(run), count))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ViewData {
    comparison: bool,
    context: usize,
    files: Vec<FileData>,
    commits: Vec<tree::CommitSection>,
    /// The first raw row of each open fold.
    open: HashSet<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileData {
    section: Section,
    status: String,
    /// Left out if the patch names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<PathData>,
    /// The patch of the file, or the notes on why it has none.
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum PathData {
    Text(String),
    /// It is not UTF-8.
    Bytes(Vec<u8>),
}

impl From<&[u8]> for PathData {
    fn from(path: &[u8]) -> Self {
        match std::str::from_utf8(path) {
            Ok(path) => Self::Text(path.to_owned()),
            Err(_) => Self::Bytes(path.to_owned()),
        }
    }
}

impl From<PathData> for Vec<u8> {
    fn from(path: PathData) -> Self {
        match path {
            PathData::Text(path) => path.into_bytes(),
            PathData::Bytes(path) => path,
        }
    }
}

impl FileData {
    fn index(self) -> Diff {
        let known = ["A", "C", "D", "M", "R", "T", "U", "?"];
        let status = known.into_iter().find(|known| *known == self.status);
        let status = status.unwrap_or("M");
        if self.text.starts_with(PATCH) {
            let mut part = Diff::index(self.section, self.text, true);
            for file in &mut part.files {
                file.status = status;
            }
            return part;
        }
        // The first line stands for the file.
        let notes: Vec<_> = self.text.lines().skip(1).collect();
        let path = self.path.map(Vec::from).unwrap_or_default();
        Diff::listed(path, self.section, status, &notes)
    }
}

impl Diff {
    /// The patch of file `index` with runs in place of the lines in `closed`
    /// folds, and of those that exceed `budget` bytes. `None` if this diff
    /// lacks text itself.
    fn structure(
        &self,
        index: usize,
        closed: &[Range<usize>],
        budget: &mut usize,
    ) -> Option<String> {
        let lines = self.file_lines(index);
        let mut closed = closed.iter().peekable();
        let mut out = String::new();
        // The patch is copied up to here.
        let mut at = self.lines[lines.start].text.range()?.start;
        let mut run: Option<(Kind, usize)> = None;
        let push_run = |out: &mut String, run: Option<(Kind, usize)>| {
            if let Some((kind, count)) = run {
                let sign = match kind {
                    Kind::Add => '+',
                    Kind::Delete => '-',
                    _ => ' ',
                };
                out.push_str(&format!("{RUN}{sign}{count}\n"));
            }
        };
        for raw in lines.clone() {
            let line = self.lines[raw];
            let text = line.text.range()?;
            while closed.next_if(|fold| fold.end <= raw).is_some() {}
            let folded = closed.peek().is_some_and(|fold| fold.start <= raw);
            let body = matches!(line.kind, Kind::Context | Kind::Add | Kind::Delete);
            if body && !folded {
                // What comes with the structure has no holes but folds.
                *budget = budget.checked_sub(text.len()).unwrap_or(0);
            }
            if !body || !(folded || *budget == 0) {
                push_run(&mut out, run.take());
                continue;
            }
            match &mut run {
                Some((kind, count)) if *kind == line.kind => *count += 1,
                _ => {
                    push_run(&mut out, run.replace((line.kind, 1)));
                    // Its sign comes before its text, a newline after it.
                    out.push_str(smelt_buffer::text::slice(&self.patch, at..text.start - 1));
                }
            }
            at = text.end + 1;
        }
        push_run(&mut out, run);
        let end = self.lines[lines.end - 1].text.range()?.end;
        out.push_str(smelt_buffer::text::slice(&self.patch, at..end));
        Some(out)
    }

    /// The text of raw `lines`, joined by newlines: all of them, or the first
    /// that fit in an answer. `None` if there is no text.
    pub fn text(&self, lines: &[Range<usize>]) -> Option<String> {
        let mut text: Option<String> = None;
        for raw in lines.iter().cloned().flatten() {
            let line = (raw < self.lines.len()).then(|| self.source(raw))??;
            match &mut text {
                Some(text) if text.len() >= ANSWER_BYTES => break,
                Some(text) => {
                    text.push('\n');
                    text.push_str(line);
                }
                None => text = Some(line.to_owned()),
            }
        }
        text
    }

    /// Expect the text of the lines without it later. Views start with folds
    /// that keep `context` lines around each change.
    fn expect_text(&mut self, context: usize) {
        let late = |raw: usize| self.lines[raw].text.range().is_none();
        if !(0..self.lines.len()).any(late) {
            return;
        }
        let mut unfolded = Vec::new();
        let mut start = 0;
        for fold in self.context_folds(0..self.lines.len(), context) {
            unfolded.push(start..fold.start);
            start = fold.end;
        }
        unfolded.push(start..self.lines.len());
        self.late = Some(LateText::new(self.lines.len(), unfolded));
    }
}

impl DiffView {
    /// The view for another process, which asks for the missing text with
    /// [`Diff::text`]. `None` if this one lacks text itself.
    pub fn to_data(&self) -> Option<ViewData> {
        let projection = self.projection.lock().unwrap();
        let closed: Vec<_> = projection
            .segments
            .iter()
            .filter(|segment| segment.fold && !segment.expanded)
            .map(|segment| segment.raw.clone())
            .collect();
        let mut budget = FIRST_BYTES;
        let files = self.diff.files.iter().enumerate().map(|(index, file)| {
            let lines = self.diff.file_lines(index);
            let first = closed.partition_point(|fold| fold.end <= lines.start);
            let last = closed.partition_point(|fold| fold.start < lines.end);
            let folds = &closed[first..last];
            let text = self.diff.structure(index, folds, &mut budget)?;
            Some(FileData {
                section: file.section,
                status: file.status.to_owned(),
                path: (!text.starts_with(PATCH)).then(|| file.raw_path.as_slice().into()),
                text,
            })
        });
        Some(ViewData {
            comparison: self.diff.comparison,
            context: self.context,
            files: files.collect::<Option<_>>()?,
            commits: self.commits.to_vec(),
            open: projection.open_folds(),
        })
    }

    pub fn from_data(data: ViewData) -> Self {
        let parts = data.files.into_iter().map(FileData::index).collect();
        let mut diff = Diff::join(parts, data.comparison);
        diff.expect_text(data.context);
        Self::with_commits(Arc::new(diff), data.context, data.commits).with_open_folds(&data.open)
    }
}
