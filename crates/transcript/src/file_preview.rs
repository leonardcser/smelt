//! Random-access file previews. A file is read once, up to a size bound, and
//! indexed by line; rows are produced only for the lines a window shows. A
//! worker colors visible rows first, then likely navigation destinations.

mod syntax;
use crate::syntax_cache::CHUNK_ROWS;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
pub use syntax::editable_syntax;
use syntax::{Chunk, FileSyntax, Interest};

use smelt_buffer::buffer::{LineDecoration, SourceLine, Span, SpanMeta};
use smelt_buffer::document::{DocumentRow, DocumentSnapshot, DocumentViewport, RowSource, ViewId};
use smelt_buffer::theme::{intern, HlGroup, Theme};

use crate::code_search::Pattern;
use crate::content::highlight::source::{LineSource, Syntax, MAX_HIGHLIGHT_LINE_BYTES};
use smelt_buffer::text::{display_text, DisplayOffsets};

/// Bytes probed for a NUL to tell binary files apart.
const BINARY_PROBE: usize = 8 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    Binary,
    /// A directory, FIFO, device or socket, which reading could block on.
    NotFile,
    Io(String),
}

/// Where to draw attention in a preview.
#[derive(Clone, Debug, Default)]
pub struct Marks {
    /// Matches of this pattern are highlighted in every shown line.
    pub pattern: Option<Pattern>,
    /// 1-based line drawn as the current line.
    pub focus: Option<u32>,
}

struct Source {
    text: String,
    lines: Vec<Range<usize>>,
}

impl Source {
    fn line_text(&self, index: usize) -> &str {
        smelt_buffer::text::slice(&self.text, self.lines[index].clone())
    }
}

impl LineSource for Source {
    fn line_count(&self) -> usize {
        self.lines.len()
    }

    fn line(&self, index: usize) -> Option<std::borrow::Cow<'_, str>> {
        let range = self.lines.get(index)?;
        (range.len() <= MAX_HIGHLIGHT_LINE_BYTES).then(|| self.line_text(index).into())
    }
}

pub struct FilePreview {
    source: Arc<Source>,
    syntax: Arc<FileSyntax>,
    truncated: bool,
    marks: Mutex<Marks>,
    generation: AtomicU64,
    active: bool,
}

/// A picker's recent immutable snapshots, most recent last. Never hold the
/// lock during I/O or indexing. Ordinary opens can reuse but don't populate it.
#[derive(Default)]
pub struct RecentFiles(Mutex<Vec<(std::path::PathBuf, Arc<FilePreview>)>>);

impl RecentFiles {
    pub fn open(
        &self,
        path: &Path,
        max_bytes: usize,
        picker: bool,
    ) -> Result<FilePreview, OpenError> {
        let previous = self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(key, _)| key == path)
            .map(|(_, file)| file.clone());
        let mut file = FilePreview::read(path, max_bytes, previous.as_deref())?;
        if picker {
            file.active = false;
            let mut recent = self.0.lock().unwrap();
            recent.retain(|(key, _)| key != path);
            let size = |file: &FilePreview| {
                file.source.text.capacity()
                    + file.source.lines.capacity() * size_of::<Range<usize>>()
            };
            if size(&file) <= 8 << 20 {
                recent.push((path.to_owned(), Arc::new(file.view(false))));
                while recent.len() > 8
                    || recent.iter().map(|(_, p)| size(p)).sum::<usize>() > 8 << 20
                {
                    recent.remove(0);
                }
            }
        }
        Ok(file)
    }
}

impl FilePreview {
    /// Read up to `max_bytes` of `path`. Text past the bound is dropped at a
    /// line boundary and a final row says so.
    pub fn open(path: &Path, max_bytes: usize) -> Result<Self, OpenError> {
        Self::read(path, max_bytes, None)
    }

    fn read(path: &Path, max_bytes: usize, previous: Option<&Self>) -> Result<Self, OpenError> {
        let _perf = smelt_perf::perf::begin("file_preview:open");
        let metadata = std::fs::metadata(path).map_err(|err| OpenError::Io(err.to_string()))?;
        if !metadata.is_file() {
            return Err(OpenError::NotFile);
        }
        let file = std::fs::File::open(path).map_err(|err| OpenError::Io(err.to_string()))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(file, (max_bytes as u64).saturating_add(1)),
            &mut bytes,
        )
        .map_err(|err| OpenError::Io(err.to_string()))?;
        if memchr::memchr(0, &bytes[..bytes.len().min(BINARY_PROBE)]).is_some() {
            return Err(OpenError::Binary);
        }
        let truncated = bytes.len() > max_bytes;
        if truncated {
            bytes.truncate(
                memchr::memrchr(b'\n', &bytes[..max_bytes]).map_or(max_bytes, |at| at + 1),
            );
        }
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        };
        // Compare actual preview bytes rather than timestamps. An atomic save
        // or same-size rewrite must never resurrect stale source or marks.
        if let Some(previous) =
            previous.filter(|p| p.truncated == truncated && p.source.text == text)
        {
            return Ok(previous.view(true));
        }
        let mut lines = Vec::new();
        let mut start = 0;
        for end in memchr::memchr_iter(b'\n', text.as_bytes()) {
            let line_end = if end > start && text.as_bytes()[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            lines.push(start..line_end);
            start = end + 1;
        }
        if start < text.len() || lines.is_empty() {
            lines.push(start..text.len());
        }
        let source = Arc::new(Source { text, lines });
        Ok(Self {
            syntax: Arc::new(FileSyntax::new(
                Syntax::for_path(&path.to_string_lossy()),
                Some(source.clone()),
            )),
            source,
            truncated,
            marks: Mutex::default(),
            generation: AtomicU64::default(),
            active: true,
        })
    }

    pub fn set_wake(&self, wake: crate::Wake) {
        self.syntax.set_wake(wake);
    }

    /// Show `marks` instead of the current ones. Parsed syntax is kept.
    pub fn set_marks(&self, marks: Marks) {
        *self.marks.lock().unwrap() = marks;
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn line_count(&self) -> usize {
        self.source.lines.len()
    }

    fn line_range(&self, rows: Range<u64>) -> Range<usize> {
        let count = self.line_count() as u64;
        rows.start.min(count) as usize..rows.end.min(count) as usize
    }

    /// Source rows before tab expansion, excluding any truncation notice.
    pub fn lines(&self, rows: Range<usize>) -> impl Iterator<Item = &str> {
        (rows.start..rows.end.min(self.line_count())).map(|row| self.source.line_text(row))
    }

    /// Independent marks over the same immutable source and parsed chunks.
    fn view(&self, active: bool) -> Self {
        Self {
            source: self.source.clone(),
            syntax: self.syntax.clone(),
            truncated: self.truncated,
            marks: Mutex::default(),
            generation: AtomicU64::default(),
            active,
        }
    }

    fn row(
        &self,
        index: usize,
        chunk: Option<&Chunk>,
        marks: &Marks,
        theme: &Theme,
    ) -> DocumentRow {
        let source = self.source.line_text(index);
        let text = display_text(source).into_owned();
        let mut spans = Vec::new();
        let mut cells = smelt_buffer::text::CellCursor::new(&text);
        let column =
            |cells: &mut smelt_buffer::text::CellCursor, map: &mut DisplayOffsets, byte| {
                cells.cell(map.display(source, byte)).min(u16::MAX as usize) as u16
            };
        if let Some(chunk) = chunk {
            let mut map = DisplayOffsets::default();
            chunk.paint(
                index,
                source.len(),
                theme,
                |byte| column(&mut cells, &mut map, byte),
                &mut spans,
            );
        }
        if let Some(pattern) = &marks.pattern {
            let mut map = DisplayOffsets::default();
            for range in pattern.find_in_line(source) {
                let (col_start, col_end) = (
                    column(&mut cells, &mut map, range.start),
                    column(&mut cells, &mut map, range.end),
                );
                spans.push(plain_span(col_start, col_end, intern("Search")));
            }
        }
        let lineno = index as u32 + 1;
        DocumentRow {
            text,
            spans,
            decoration: LineDecoration {
                source_line: Some(SourceLine::Linear { lineno }),
                window_bg: (marks.focus == Some(lineno))
                    .then(|| theme.resolve(intern("CursorLine")).bg)
                    .flatten(),
                ..Default::default()
            },
        }
    }
}

fn plain_span(col_start: u16, col_end: u16, hl: HlGroup) -> Span {
    Span {
        col_start,
        col_end,
        hl,
        meta: SpanMeta::default(),
        hl_eol: false,
        on_cursor_row: false,
    }
}

impl RowSource for FilePreview {
    fn snapshot(&self) -> DocumentSnapshot {
        DocumentSnapshot {
            generation: self
                .generation
                .load(Ordering::Acquire)
                .wrapping_add(self.syntax.generation()),
            total_rows: (self.source.lines.len() + usize::from(self.truncated)) as u64,
        }
    }

    fn prepare(&self, view: ViewId, viewport: &DocumentViewport) {
        let interest = if self.active {
            Interest::Open
        } else {
            Interest::Preview
        };
        self.syntax
            .prepare(view, self.line_range(viewport.rows.clone()), interest, None);
    }

    fn warm(&self, view: ViewId, rows: Range<u64>) {
        self.syntax
            .prepare(view, self.line_range(rows), Interest::Warm, None);
    }

    fn wait_ready(&self, view: ViewId, deadline: Instant) {
        self.syntax.wait(view, deadline);
    }

    fn release(&self, view: ViewId) {
        self.syntax.release(view);
    }

    fn is_pending(&self) -> bool {
        self.syntax.pending()
    }

    fn line_number_bounds(&self) -> Option<SourceLine> {
        Some(SourceLine::Linear {
            lineno: self.source.lines.len() as u32,
        })
    }

    fn rows(&self, range: Range<u64>, theme: &Theme) -> Vec<DocumentRow> {
        let count = self.source.lines.len();
        let total = count + usize::from(self.truncated);
        let range = range.start.min(total as u64) as usize..range.end.min(total as u64) as usize;
        let lines = range.start.min(count)..range.end.min(count);
        let chunks = self.syntax.cached(lines.clone());
        let marks = self.marks.lock().unwrap().clone();
        let mut rows: Vec<DocumentRow> = lines
            .map(|index| {
                let chunk = chunks.get(&(index / CHUNK_ROWS * CHUNK_ROWS));
                self.row(index, chunk.map(Arc::as_ref), &marks, theme)
            })
            .collect();
        if range.end > count {
            rows.push(DocumentRow {
                text: "[preview truncated]".to_string(),
                spans: vec![plain_span(0, u16::MAX, intern("Comment"))],
                decoration: LineDecoration {
                    source_line: Some(SourceLine::Synthetic),
                    ..Default::default()
                },
            });
        }
        rows
    }

    fn search_text(&self, rows: Range<u64>, visit: &mut dyn FnMut(u64, Option<&str>)) -> bool {
        let count = self.source.lines.len() as u64;
        for row in rows.start..rows.end.min(count) {
            visit(
                row,
                Some(&display_text(self.source.line_text(row as usize))),
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static THEME: std::sync::LazyLock<Theme> = std::sync::LazyLock::new(Theme::default);

    fn write(text: &[u8], name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    fn viewport(rows: Range<u64>) -> DocumentViewport {
        DocumentViewport {
            rows,
            width: 80,
            cursor: None,
        }
    }

    #[test]
    fn deep_viewports_colour_without_parsing_the_whole_file() {
        let text: String = (0..20_000)
            .map(|i| format!("fn f{i}() {{ let x = \"{i}\"; }}\n"))
            .collect();
        let (_dir, path) = write(text.as_bytes(), "big.rs");
        let preview = Arc::new(FilePreview::open(&path, usize::MAX).unwrap());
        assert_eq!(preview.snapshot().total_rows, 20_000);
        let view = smelt_buffer::document::RowView::new(preview.clone());
        view.prepare(&viewport(15_000..15_040));
        view.wait_ready(Instant::now() + std::time::Duration::from_secs(10));
        assert!(!preview.is_pending());
        let rows = preview.rows(15_000..15_040, &THEME);
        assert_eq!(rows.len(), 40);
        assert_eq!(rows[0].text, "fn f15000() { let x = \"15000\"; }");
        assert!(rows.iter().all(|row| row.spans.len() > 3));
        assert_eq!(
            rows[0].decoration.source_line,
            Some(SourceLine::Linear { lineno: 15_001 })
        );
        let chunks = preview.syntax.cached(0..20_000).len();
        assert!(chunks <= 6, "{chunks}");
    }

    #[test]
    fn reopening_a_picker_hit_reuses_syntax_not_marks_or_stale_text() {
        let (_dir, path) = write(b"fn one() {}\n", "test.rs");
        let recent = RecentFiles::default();
        let picker = recent.open(&path, 1024, true).unwrap();
        picker.set_marks(Marks {
            focus: Some(1),
            pattern: None,
        });
        let view = recent.open(&path, 1024, false).unwrap();
        assert!(Arc::ptr_eq(&picker.syntax, &view.syntax));
        assert!(view.marks.lock().unwrap().focus.is_none());
        std::fs::write(&path, "fn two() {}\n").unwrap();
        let current = recent.open(&path, 1024, false).unwrap();
        assert_eq!(current.lines(0..1).next(), Some("fn two() {}"));
        assert!(!Arc::ptr_eq(&picker.syntax, &current.syntax));
    }

    #[test]
    fn marks_tabs_truncation_and_binary() {
        let (_dir, path) = write(b"\tlet task = 1;\nother\nlast task\n", "a.txt");
        let preview = FilePreview::open(&path, 21).unwrap();
        preview.set_marks(Marks {
            pattern: Some(Pattern::new("TASK", false).unwrap()),
            focus: Some(3),
        });
        let rows = preview.rows(0..10, &THEME);
        assert_eq!(
            rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["    let task = 1;", "other", "[preview truncated]"]
        );
        // Case-sensitive: the pattern has an uppercase letter.
        assert!(rows[0].spans.is_empty());
        let preview = FilePreview::open(&path, 1 << 20).unwrap();
        let generation = preview.snapshot().generation;
        preview.set_marks(Marks {
            pattern: Some(Pattern::new("task", false).unwrap()),
            focus: Some(3),
        });
        assert_ne!(preview.snapshot().generation, generation);
        let rows = preview.rows(0..3, &THEME);
        let search = &rows[0].spans[0];
        assert_eq!((search.col_start, search.col_end), (8, 12));
        assert_eq!(rows[2].spans.len(), 1);
        assert!(rows[0].decoration.window_bg.is_none());
        assert_eq!(
            rows[2].decoration.window_bg,
            THEME.resolve(intern("CursorLine")).bg
        );
        let (_dir, path) = write(b"abc\0def", "bin");
        assert_eq!(
            FilePreview::open(&path, 1 << 20).err(),
            Some(OpenError::Binary)
        );
        assert!(matches!(
            FilePreview::open(&path.with_file_name("missing"), 1),
            Err(OpenError::Io(_))
        ));
        assert_eq!(
            FilePreview::open(path.parent().unwrap(), 1).err(),
            Some(OpenError::NotFile)
        );
    }
}
