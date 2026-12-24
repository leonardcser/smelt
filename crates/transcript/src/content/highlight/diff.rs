//! Inline diffs, built once as a serializable `DiffIr` and replayed per width,
//! plus the numbered file view and code block that share their row layout.

use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use super::sides::{DiffSides, RowSide};
use super::source::{self, LineSource, SourceHighlighter, Syntax, MAX_HIGHLIGHT_LINE_BYTES};
use super::syntax::line_regions;
use super::{GutterStyle, InlineSyntaxSpan};
use crate::content::builder::LineBuilder;
use crate::content::inline_line::{BreakPolicy, InlineLine, InlineRun};
use crate::style::Color;
use crate::transcript_content::{
    ContentRead, ContentTextRow, ContentTextWindow, SharedContentSlice, TranscriptContent,
};
use smelt_buffer::buffer::SpanMeta;

pub(crate) mod diff_inline;

use diff_inline::annotate_inline_highlights;

/// Unchanged lines shown on each side of a change.
const CONTEXT_LINES: usize = 3;
const MAX_ROW_LAYOUTS: usize = 2;
const MAX_HIGHLIGHT_FILE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffIr {
    pub(crate) max_display_lineno: usize,
    pub(crate) syntax_ext: String,
    pub(crate) lines: Vec<DiffLine>,
    #[serde(skip)]
    render_cache: Rc<RefCell<DiffRenderCache>>,
}

impl DiffIr {
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.syntax_ext.capacity())
            .saturating_add(
                self.lines
                    .capacity()
                    .saturating_mul(std::mem::size_of::<DiffLine>()),
            )
            .saturating_add(self.lines.iter().map(DiffLine::dynamic_bytes).sum())
    }
}

/// The syntax parse of one retained file or code block, keyed by language.
#[derive(Clone, Debug, Default)]
pub struct RetainedFileViewCache {
    syntax: Rc<RefCell<Option<(String, SourceHighlighter)>>>,
}

impl RetainedFileViewCache {
    pub fn retained_bytes(&self) -> usize {
        self.syntax
            .borrow()
            .as_ref()
            .map_or(0, |(_, highlighter)| highlighter.retained_bytes())
    }

    fn highlighter(
        &self,
        key: &str,
        syntax: impl FnOnce() -> Syntax,
    ) -> std::cell::Ref<'_, SourceHighlighter> {
        if self
            .syntax
            .borrow()
            .as_ref()
            .is_none_or(|(cached, _)| cached != key)
        {
            *self.syntax.borrow_mut() = Some((key.to_owned(), SourceHighlighter::new(syntax())));
        }
        std::cell::Ref::map(self.syntax.borrow(), |cached| &cached.as_ref().unwrap().1)
    }
}

/// Lines of retained content as rendered: tabs expand to four spaces, and
/// lines too long to highlight restart parsing.
struct RetainedLines<'a>(&'a ContentRead<'a>);

impl LineSource for RetainedLines<'_> {
    fn line_count(&self) -> usize {
        self.0.logical_line_count()
    }

    fn line(&self, index: usize) -> Option<Cow<'_, str>> {
        let range = self.0.line_range(index)?;
        if range.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return None;
        }
        let line = self.0.slice(range);
        Some(if line.contains('\t') {
            Cow::Owned(line.replace('\t', "    "))
        } else {
            line
        })
    }
}

fn retained_syntax<'a>(
    content: &TranscriptContent,
    highlighter: &'a SourceHighlighter,
    lines: std::ops::Range<usize>,
    theme: &crate::theme::Theme,
) -> source::PreparedLines<'a> {
    let read = content.read();
    highlighter.prepare(&RetainedLines(&read), lines, theme)
}

#[derive(Debug, Default)]
struct DiffRenderCache {
    row_layouts: VecDeque<Rc<DiffRowLayout>>,
    sides: Option<Rc<DiffSides>>,
}

fn diff_sides(cache: &DiffIr) -> Rc<DiffSides> {
    let mut render = render_cache(cache);
    let sides = render.sides.get_or_insert_with(|| {
        let syntax = Syntax::for_ext(&cache.syntax_ext);
        let rows = cache.lines.iter().enumerate().map(|(row, line)| {
            let side = match line {
                DiffLine::Context { .. } => RowSide::Both,
                DiffLine::Delete { .. } => RowSide::Old,
                DiffLine::Insert { .. } => RowSide::New,
                DiffLine::Ellipsis => RowSide::Gap,
            };
            (row, side)
        });
        Rc::new(DiffSides::new([syntax, syntax], rows))
    });
    Rc::clone(sides)
}

/// Syntax spans for diff lines `range`, each from its own side's source.
fn diff_line_spans(
    cache: &DiffIr,
    range: std::ops::Range<usize>,
    theme: &crate::theme::Theme,
) -> Vec<Vec<InlineSyntaxSpan>> {
    diff_sides(cache)
        .scopes(
            |row| cache.lines[row].text().map(Cow::Borrowed),
            range,
            &mut || false,
        )
        .unwrap_or_default()
        .spans(theme)
}

#[derive(Debug)]
struct DiffRowLayout {
    max_content: usize,
    line_starts: Vec<usize>,
    total_rows: usize,
}

impl DiffRowLayout {
    fn line_index_for_row(&self, row: usize) -> Option<usize> {
        if row >= self.total_rows {
            return None;
        }
        Some(
            self.line_starts
                .partition_point(|start| *start <= row)
                .saturating_sub(1),
        )
    }
}

fn diff_ir(max_display_lineno: usize, syntax_ext: String, lines: Vec<DiffLine>) -> DiffIr {
    DiffIr {
        max_display_lineno,
        syntax_ext,
        lines,
        render_cache: Rc::default(),
    }
}

/// UTF-8 byte range into a rendered diff line. Diff lines expand tabs before
/// inline ranges are computed, so these offsets always refer to displayed text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffByteRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DiffLine {
    Context {
        lineno: usize,
        text: String,
    },
    Delete {
        lineno: usize,
        text: String,
        #[serde(default)]
        highlights: Vec<DiffByteRange>,
    },
    Insert {
        lineno: usize,
        text: String,
        #[serde(default)]
        highlights: Vec<DiffByteRange>,
    },
    Ellipsis,
}

impl DiffLine {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Context { text, .. } | Self::Delete { text, .. } | Self::Insert { text, .. } => {
                Some(text)
            }
            Self::Ellipsis => None,
        }
    }

    fn dynamic_bytes(&self) -> usize {
        match self {
            Self::Context { text, .. } => text.capacity(),
            Self::Delete {
                text, highlights, ..
            }
            | Self::Insert {
                text, highlights, ..
            } => text.capacity().saturating_add(
                highlights
                    .capacity()
                    .saturating_mul(std::mem::size_of::<DiffByteRange>()),
            ),
            Self::Ellipsis => 0,
        }
    }
}

fn diff_line_layout(text: &str) -> InlineLine<()> {
    InlineLine::new(vec![InlineRun::new(
        text.to_string(),
        (),
        BreakPolicy::PreserveSpaces,
    )])
}

fn context_line(lineno: usize, text: String) -> DiffLine {
    DiffLine::Context { lineno, text }
}

fn delete_line(lineno: usize, text: String) -> DiffLine {
    DiffLine::Delete {
        lineno,
        text,
        highlights: Vec::new(),
    }
}

fn insert_line(lineno: usize, text: String) -> DiffLine {
    DiffLine::Insert {
        lineno,
        text,
        highlights: Vec::new(),
    }
}

fn push_expanded_tabs(out: &mut String, s: &str) {
    let mut rest = s;
    while let Some(tab) = rest.find('\t') {
        out.push_str(&rest[..tab]);
        out.push_str("    ");
        rest = &rest[tab + 1..];
    }
    out.push_str(rest);
}

fn expanded_line(line: &str) -> String {
    if line.contains('\t') {
        let mut out = String::with_capacity(line.len());
        push_expanded_tabs(&mut out, line);
        out
    } else {
        line.to_string()
    }
}

fn expanded_change_line(extra_indent: &str, value: &str) -> String {
    let value = value.strip_suffix('\n').unwrap_or(value);
    let value = value.strip_suffix('\r').unwrap_or(value);
    let mut out = String::with_capacity(extra_indent.len() + value.len());
    out.push_str(extra_indent);
    push_expanded_tabs(&mut out, value);
    out
}

fn retained_lines<'a>(
    content: &'a ContentRead<'_>,
    lines: std::ops::Range<usize>,
) -> Vec<Cow<'a, str>> {
    let end = lines.end.min(content.logical_line_count());
    (lines.start.min(end)..end)
        .filter_map(|line| {
            let range = content.line_range(line)?;
            let end = content
                .line_range(line.saturating_add(1))
                .map_or_else(|| content.len(), |next| next.start);
            Some(content.slice(range.start..end))
        })
        .collect()
}

fn common_prefix_bytes(old: &[SharedContentSlice], new: &[SharedContentSlice]) -> usize {
    let (mut old_chunk, mut new_chunk) = (0usize, 0usize);
    let (mut old_offset, mut new_offset) = (0usize, 0usize);
    let mut common = 0usize;
    while old_chunk < old.len() && new_chunk < new.len() {
        if old_offset == old[old_chunk].len() {
            old_chunk = old_chunk.saturating_add(1);
            old_offset = 0;
            continue;
        }
        if new_offset == new[new_chunk].len() {
            new_chunk = new_chunk.saturating_add(1);
            new_offset = 0;
            continue;
        }
        let old_bytes = &old[old_chunk].as_bytes()[old_offset..];
        let new_bytes = &new[new_chunk].as_bytes()[new_offset..];
        let compared = old_bytes.len().min(new_bytes.len());
        if old_bytes[..compared] != new_bytes[..compared] {
            let equal = old_bytes[..compared]
                .iter()
                .zip(&new_bytes[..compared])
                .take_while(|(old, new)| old == new)
                .count();
            return common.saturating_add(equal);
        }
        common = common.saturating_add(compared);
        old_offset = old_offset.saturating_add(compared);
        new_offset = new_offset.saturating_add(compared);
    }
    common
}

fn common_suffix_bytes(old: &[SharedContentSlice], new: &[SharedContentSlice]) -> usize {
    let (mut old_chunk, mut new_chunk) = (old.len(), new.len());
    let (mut old_end, mut new_end) = (0usize, 0usize);
    let mut common = 0usize;
    loop {
        while old_end == 0 {
            if old_chunk == 0 {
                return common;
            }
            old_chunk -= 1;
            old_end = old[old_chunk].len();
        }
        while new_end == 0 {
            if new_chunk == 0 {
                return common;
            }
            new_chunk -= 1;
            new_end = new[new_chunk].len();
        }
        let compared = old_end.min(new_end);
        let old_bytes = &old[old_chunk].as_bytes()[old_end - compared..old_end];
        let new_bytes = &new[new_chunk].as_bytes()[new_end - compared..new_end];
        if old_bytes != new_bytes {
            let equal = old_bytes
                .iter()
                .rev()
                .zip(new_bytes.iter().rev())
                .take_while(|(old, new)| old == new)
                .count();
            return common.saturating_add(equal);
        }
        common = common.saturating_add(compared);
        old_end -= compared;
        new_end -= compared;
    }
}

/// Builds a full-file diff from retained content without materializing either source.
/// Only changed lines and bounded context are copied into the resulting IR.
pub fn build_retained_diff_ir(
    old: &TranscriptContent,
    new: &TranscriptContent,
    syntax_ext: &str,
) -> DiffIr {
    let _perf = smelt_perf::perf::begin("render:build_retained_diff_ir");
    let old_read = old.read();
    let new_read = new.read();
    let old_line_count = old_read.logical_line_count();
    let new_line_count = new_read.logical_line_count();
    let prefix_bytes = common_prefix_bytes(old_read.chunks(), new_read.chunks());
    let common_prefix_lines = old_read
        .whole_line_prefix_len(prefix_bytes)
        .min(new_read.whole_line_prefix_len(prefix_bytes));
    let suffix_bytes = common_suffix_bytes(old_read.chunks(), new_read.chunks());
    let common_suffix_lines = old_read
        .whole_line_suffix_len(old_read.len().saturating_sub(suffix_bytes))
        .min(new_read.whole_line_suffix_len(new_read.len().saturating_sub(suffix_bytes)))
        .min(old_line_count.min(new_line_count) - common_prefix_lines);

    let start = common_prefix_lines.saturating_sub(CONTEXT_LINES);
    let end =
        |line_count: usize| (line_count - common_suffix_lines + CONTEXT_LINES).min(line_count);
    let old_lines = retained_lines(&old_read, start..end(old_line_count));
    let new_lines = retained_lines(&new_read, start..end(new_line_count));
    let old_refs = old_lines.iter().map(Cow::as_ref).collect::<Vec<_>>();
    let new_refs = new_lines.iter().map(Cow::as_ref).collect::<Vec<_>>();
    let diff = TextDiff::configure().diff_slices(&old_refs, &new_refs);
    let changes = diff
        .iter_all_changes()
        .map(|change| (change.tag(), change.value()))
        .collect::<Vec<_>>();

    let mut lines = Vec::new();
    push_change_lines(&mut lines, &changes, start, "");
    annotate_inline_highlights(&mut lines);
    diff_ir(
        old_line_count.max(new_line_count),
        syntax_ext.to_owned(),
        lines,
    )
}

/// Builds the diff of replacing `old` with `new` in `file`. Both sides are either
/// a snippet of `file`, which supplies the context around it, or a whole file.
/// `anchor` locates the snippet when it is not `old`.
pub fn build_diff_ir(old: &str, new: &str, anchor: &str, syntax_ext: &str, file: &str) -> DiffIr {
    let _perf = smelt_perf::perf::begin("render:build_diff_ir");
    let diff = TextDiff::from_lines(old, new);
    let changes = diff
        .iter_all_changes()
        .map(|change| (change.tag(), change.value()))
        .collect::<Vec<_>>();
    let file_lines = file.lines().collect::<Vec<_>>();
    let old_line_count = old.lines().count();
    let new_line_count = new.lines().count();
    let mut lines = Vec::new();
    let max_display_lineno = if old_line_count == file_lines.len()
        || new_line_count == file_lines.len()
    {
        push_change_lines(&mut lines, &changes, 0, "");
        file_lines.len().max(old_line_count).max(new_line_count)
    } else {
        let snippet = [anchor, old, new]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or_default();
        let at = file.find(snippet).unwrap_or(0);
        let start = file[..at].matches('\n').count();
        let indent = |line: Option<&str>| {
            line.unwrap_or_default()
                .chars()
                .take_while(|ch| ch.is_whitespace())
                .count()
        };
        let extra_indent = " ".repeat(
            indent(file_lines.get(start).copied()).saturating_sub(indent(snippet.lines().next())),
        );
        let is_context = |change: &&(ChangeTag, &str)| change.0 == ChangeTag::Equal;
        let leading = changes.iter().take_while(is_context).count();
        let trailing = changes.iter().rev().take_while(is_context).count();

        let before = start.saturating_sub(CONTEXT_LINES.saturating_sub(leading))..start;
        lines.extend(
            before
                .clone()
                .zip(&file_lines[before])
                .map(|(line, text)| context_line(line + 1, expanded_line(text))),
        );
        let (old_end, new_end) = push_change_lines(&mut lines, &changes, start, &extra_indent);
        if file_lines.is_empty() {
            // Without the file, the position of unchanged lines is unknown.
            lines.retain(|line| !matches!(line, DiffLine::Context { .. }));
        }
        // Read the file after the old text, or after the new text when it already
        // has the insertion, and number its lines as they are after the edit.
        let inserted = new.len() > old.len() && file[at..].starts_with(new);
        lines.extend(
            file_lines
                .iter()
                .skip(if inserted { new_end } else { old_end })
                .take(CONTEXT_LINES.saturating_sub(trailing))
                .zip(new_end + 1..)
                .map(|(text, lineno)| context_line(lineno, expanded_line(text))),
        );
        // Snippet diffs still reserve line-number space for the whole file: the
        // current length matters for deletions, the projected length for insertions.
        file_lines
            .len()
            .max((file_lines.len() + new_line_count).saturating_sub(old_line_count))
            .max(old_end)
            .max(new_end)
    };
    annotate_inline_highlights(&mut lines);
    diff_ir(max_display_lineno, syntax_ext.to_owned(), lines)
}

/// Appends `changes`, numbered from the zero-based line `start` on both sides,
/// eliding unchanged lines away from every change. Returns the line after the
/// last change on each side.
fn push_change_lines(
    lines: &mut Vec<DiffLine>,
    changes: &[(ChangeTag, &str)],
    start: usize,
    extra_indent: &str,
) -> (usize, usize) {
    let (mut old_lineno, mut new_lineno) = (start, start);
    let mut pending_ellipsis = false;
    for ((tag, value), visible) in changes.iter().zip(visible_changes(changes, CONTEXT_LINES)) {
        if *tag != ChangeTag::Insert {
            old_lineno += 1;
        }
        if *tag != ChangeTag::Delete {
            new_lineno += 1;
        }
        if !visible {
            pending_ellipsis = !lines.is_empty();
            continue;
        }
        if std::mem::take(&mut pending_ellipsis) {
            lines.push(DiffLine::Ellipsis);
        }
        let text = expanded_change_line(extra_indent, value);
        lines.push(match tag {
            ChangeTag::Equal => context_line(new_lineno, text),
            ChangeTag::Delete => delete_line(old_lineno, text),
            ChangeTag::Insert => insert_line(new_lineno, text),
        });
    }
    (old_lineno, new_lineno)
}

/// Mark changed lines and the unchanged ones within `context` of them.
fn visible_changes(changes: &[(ChangeTag, &str)], context: usize) -> Vec<bool> {
    let mut visible = vec![false; changes.len()];
    let mut mark = |indices: &mut dyn Iterator<Item = usize>| {
        let mut distance = usize::MAX;
        for index in indices {
            distance = if changes[index].0 == ChangeTag::Equal {
                distance.saturating_add(1)
            } else {
                0
            };
            visible[index] |= distance <= context;
        }
    };
    mark(&mut (0..changes.len()));
    mark(&mut (0..changes.len()).rev());
    visible
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderMeta {
    fg: Color,
    highlighted: bool,
}

#[derive(Debug, Clone)]
struct RenderSpan {
    text: String,
    meta: RenderMeta,
}

fn range_contains(ranges: &[DiffByteRange], idx: usize) -> bool {
    ranges
        .iter()
        .any(|range| idx >= range.start && idx < range.end)
}

fn push_render_span(spans: &mut Vec<RenderSpan>, text: String, meta: RenderMeta) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.meta == meta {
            last.text.push_str(&text);
            return;
        }
    }
    spans.push(RenderSpan { text, meta });
}

fn syntax_spans_for_line_with_highlights(
    line: &str,
    syntax: &[InlineSyntaxSpan],
    plain: Color,
    highlights: &[DiffByteRange],
) -> Vec<RenderSpan> {
    let mut byte_pos = 0usize;
    let mut spans = Vec::new();
    line_regions(line, syntax, plain)
        .into_iter()
        .for_each(|(color, text)| {
            let fg = render_foreground(color);
            if highlights.is_empty() {
                push_render_span(
                    &mut spans,
                    text.to_owned(),
                    RenderMeta {
                        fg,
                        highlighted: false,
                    },
                );
                return;
            }
            let mut chunk = String::new();
            let mut chunk_highlighted: Option<bool> = None;
            for ch in text.chars() {
                let highlighted = range_contains(highlights, byte_pos);
                if let Some(current) = chunk_highlighted {
                    if current != highlighted {
                        push_render_span(
                            &mut spans,
                            std::mem::take(&mut chunk),
                            RenderMeta {
                                fg,
                                highlighted: current,
                            },
                        );
                    }
                }
                chunk_highlighted = Some(highlighted);
                chunk.push(ch);
                byte_pos += ch.len_utf8();
            }
            if let Some(highlighted) = chunk_highlighted {
                push_render_span(&mut spans, chunk, RenderMeta { fg, highlighted });
            }
        });
    spans
}

#[cfg(test)]
fn syntax_spans_for_line(line: &str, syntax: &[InlineSyntaxSpan], plain: Color) -> Vec<RenderSpan> {
    syntax_spans_for_line_with_highlights(line, syntax, plain, &[])
}

fn print_syntax_spans(
    out: &mut LineBuilder,
    spans: &[RenderSpan],
    row_bg: Option<Color>,
    inline_bg: Option<Color>,
) -> usize {
    let col =
        smelt_buffer::cell_width::joined_text_width(spans.iter().map(|span| span.text.as_str()));
    out.save_style();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let bg = if span.meta.highlighted {
            inline_bg.or(row_bg)
        } else {
            row_bg
        };
        if let Some(bg_color) = bg {
            out.set_bg(bg_color);
        }
        out.set_fg(span.meta.fg);
        out.print(&span.text);
    }
    out.pop_style();
    col
}

fn split_syntax_spans_into_rows_with_highlights(
    line: &str,
    syntax: &[InlineSyntaxSpan],
    plain: Color,
    highlights: &[DiffByteRange],
    max_width: usize,
) -> Vec<Vec<RenderSpan>> {
    let spans = syntax_spans_for_line_with_highlights(line, syntax, plain, highlights);
    let line = InlineLine::new(
        spans
            .into_iter()
            .map(|span| InlineRun::new(span.text, span.meta, BreakPolicy::PreserveSpaces))
            .collect(),
    );
    line.wrap_ranges(max_width.max(1))
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|run| RenderSpan {
                    text: run.text,
                    meta: run.meta,
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
fn split_syntax_spans_into_rows(
    line: &str,
    syntax: &[InlineSyntaxSpan],
    plain: Color,
    max_width: usize,
) -> Vec<Vec<RenderSpan>> {
    split_syntax_spans_into_rows_with_highlights(line, syntax, plain, &[], max_width)
}

fn diff_line_rows(layout: &InlineLine<()>, max_width: usize) -> usize {
    layout.wrap_rows(max_width.max(1))
}

#[derive(Clone, Copy)]
struct DiffSidePalette {
    row_bg: Option<Color>,
    inline_bg: Option<Color>,
}

#[derive(Clone, Copy)]
struct DiffPalette {
    add: DiffSidePalette,
    del: DiffSidePalette,
}

fn diff_palette(theme: &crate::theme::Theme) -> DiffPalette {
    let del_row = theme.get("SmeltDiffDeleteBg").bg;
    let add_row = theme.get("SmeltDiffAddBg").bg;
    DiffPalette {
        add: DiffSidePalette {
            row_bg: add_row,
            inline_bg: theme.get("SmeltDiffAddInlineBg").bg.or(add_row),
        },
        del: DiffSidePalette {
            row_bg: del_row,
            inline_bg: theme.get("SmeltDiffDeleteInlineBg").bg.or(del_row),
        },
    }
}

fn render_cache(cache: &DiffIr) -> std::cell::RefMut<'_, DiffRenderCache> {
    cache.render_cache.borrow_mut()
}

fn diff_row_layout(cache: &DiffIr, max_content: usize) -> Rc<DiffRowLayout> {
    if let Some(layout) = render_cache(cache)
        .row_layouts
        .iter()
        .find(|layout| layout.max_content == max_content)
        .cloned()
    {
        return layout;
    }

    let mut line_starts = Vec::with_capacity(cache.lines.len());
    let mut total_rows = 0usize;
    for line in &cache.lines {
        line_starts.push(total_rows);
        total_rows = total_rows.saturating_add(match line {
            DiffLine::Context { text, .. }
            | DiffLine::Delete { text, .. }
            | DiffLine::Insert { text, .. } => diff_line_rows(&diff_line_layout(text), max_content),
            DiffLine::Ellipsis => 1,
        });
    }
    let layout = Rc::new(DiffRowLayout {
        max_content,
        line_starts,
        total_rows,
    });
    let mut render_cache = render_cache(cache);
    render_cache.row_layouts.push_back(Rc::clone(&layout));
    while render_cache.row_layouts.len() > MAX_ROW_LAYOUTS {
        render_cache.row_layouts.pop_front();
    }
    layout
}

/// Paint file and code rows directly from the parse window when byte and
/// column offsets coincide. Other lines need grapheme-aware wrapping.
#[allow(clippy::too_many_arguments)]
fn print_retained_line(
    out: &mut LineBuilder,
    line: &str,
    syntax: impl Iterator<Item = InlineSyntaxSpan>,
    plain: Color,
    width: usize,
    rows: std::ops::Range<usize>,
    bg: Option<Color>,
    mut prefix: impl FnMut(&mut LineBuilder, usize),
) -> u16 {
    let mut emitted = 0u16;
    if line.bytes().all(|b| matches!(b, b' '..=b'~')) {
        let mut spans = syntax.peekable();
        let end = rows.end.min(line.len().div_ceil(width).max(1));
        for row in rows.start..end {
            prefix(out, row);
            out.save_style();
            if let Some(bg) = bg {
                out.set_bg(bg);
            }
            let start = row * width;
            let end = (start + width).min(line.len());
            let mut cursor = start;
            while cursor < end {
                while spans.next_if(|span| span.byte_end <= cursor).is_some() {}
                let (color, next) = spans.peek().map_or((plain, end), |span| {
                    (span.foreground, span.byte_end.min(end))
                });
                out.set_fg(render_foreground(color));
                out.print(smelt_buffer::text::slice(line, cursor..next));
                cursor = next;
            }
            out.pop_style();
            if let Some(bg) = bg.filter(|_| end - start < width) {
                out.fill_line_bg(bg);
            }
            out.newline();
            emitted = emitted.saturating_add(1);
        }
        return emitted;
    }

    let spans =
        syntax_spans_for_line_with_highlights(line, &syntax.collect::<Vec<_>>(), plain, &[]);
    visit_render_span_rows(spans, width, rows, |visual_row, row| {
        prefix(out, visual_row);
        let cols = print_syntax_spans(out, row, bg, None);
        if let Some(bg) = bg.filter(|_| cols < width) {
            out.fill_line_bg(bg);
        }
        out.newline();
        emitted = emitted.saturating_add(1);
    });
    emitted
}

fn render_foreground(color: Color) -> Color {
    match color {
        Color::Rgb { .. } => color,
        _ => Color::Rgb {
            r: 255,
            g: 255,
            b: 255,
        },
    }
}

fn visit_render_span_rows(
    spans: Vec<RenderSpan>,
    max_width: usize,
    row_range: std::ops::Range<usize>,
    mut visit: impl FnMut(usize, &[RenderSpan]),
) {
    let max_width = max_width.max(1);
    let start_row = row_range.start;
    let end_row = row_range.end.max(start_row);
    if start_row == end_row {
        return;
    }

    let line = InlineLine::new(
        spans
            .into_iter()
            .map(|span| InlineRun::new(span.text, span.meta, BreakPolicy::PreserveSpaces))
            .collect(),
    );
    let mut row_index = 0usize;
    let mut row = Vec::new();
    let mut column = 0usize;
    for span in &line.runs {
        let mut segment_start = 0usize;
        for (offset, cluster) in smelt_buffer::cell_width::grapheme_indices(&span.text) {
            let width = smelt_buffer::cell_width::text_width(cluster);
            if column.saturating_add(width) > max_width && column > 0 {
                if (start_row..end_row).contains(&row_index) {
                    push_render_span(
                        &mut row,
                        smelt_buffer::text::slice(&span.text, segment_start..offset).to_owned(),
                        span.meta.clone(),
                    );
                    visit(row_index, &row);
                }
                row.clear();
                row_index = row_index.saturating_add(1);
                if row_index >= end_row {
                    return;
                }
                column = 0;
                segment_start = offset;
            }
            column = column.saturating_add(width);
        }
        if (start_row..end_row).contains(&row_index) {
            push_render_span(
                &mut row,
                smelt_buffer::text::slice(&span.text, segment_start..span.text.len()).to_owned(),
                span.meta.clone(),
            );
        }
    }
    if (start_row..end_row).contains(&row_index) {
        visit(row_index, &row);
    }
}

fn print_expanding_tabs(out: &mut LineBuilder, text: &str) {
    for (index, part) in text.split('\t').enumerate() {
        if index > 0 {
            out.print("    ");
        }
        out.print(part);
    }
}

/// Cells of the ` N ` column that `gutter` writes in the content.
fn inline_gutter_cells(gutter: GutterStyle, lineno_digits: usize) -> usize {
    match gutter {
        GutterStyle::Stamped => 0,
        GutterStyle::InlineLineNumbers => lineno_digits + 2,
    }
}

/// What a source block shows around its text.
enum SourceChrome {
    /// A line-number column, after `indent`.
    File {
        indent: String,
        lineno_digits: usize,
    },
    /// A filled background, with each line copying as its source.
    Code,
}

impl SourceChrome {
    fn copies_source(&self) -> bool {
        matches!(self, Self::Code)
    }

    fn bg(&self, theme: &crate::theme::Theme) -> Option<Color> {
        self.copies_source().then(|| {
            theme
                .resolve(crate::theme::intern("SmeltCodeBlockBg"))
                .bg
                .unwrap_or(Color::Reset)
        })
    }

    /// Start row `row` of `line`, whose text is `source`.
    fn start_row(&self, out: &mut LineBuilder, line: usize, row: usize, source: &str) {
        match self {
            Self::File {
                indent,
                lineno_digits,
            } => {
                out.print_gutter(indent);
                emit_diff_prefix(
                    out,
                    GutterStyle::InlineLineNumbers,
                    smelt_buffer::buffer::SourceLine::Linear {
                        lineno: line.saturating_add(1).min(u32::MAX as usize) as u32,
                    },
                    row,
                    *lineno_digits,
                );
                out.print("  ");
            }
            Self::Code if row == 0 => out.set_source_text(source),
            Self::Code => out.mark_soft_wrap_continuation(),
        }
    }

    fn print_plain_row(
        &self,
        out: &mut LineBuilder,
        source: &str,
        row: &ContentTextRow<'_>,
        bg: Option<Color>,
    ) {
        self.start_row(out, row.logical_line(), row.row_offset(), source);
        out.save_style();
        if let Some(bg) = bg {
            out.set_bg(bg);
        }
        row.visit_text(|text| print_expanding_tabs(out, text));
        out.pop_style();
        if let Some(bg) = bg {
            out.fill_line_bg(bg);
        }
        out.newline();
    }
}

/// Retained content shown as syntax-highlighted source: a numbered file view or
/// a code block. Rows wrap at `text_width`, and large content is plain text.
pub struct SourceBlock<'a> {
    content: &'a TranscriptContent,
    cache: &'a RetainedFileViewCache,
    lang: &'a str,
    text_width: u16,
    chrome: SourceChrome,
}

impl<'a> SourceBlock<'a> {
    /// A file view `width` cells wide, after `indent_cells` of indentation.
    pub fn file(
        content: &'a TranscriptContent,
        cache: &'a RetainedFileViewCache,
        syntax_ext: &'a str,
        width: u16,
        indent_cells: u16,
    ) -> Self {
        let lineno_digits =
            smelt_buffer::buffer::line_number_digits(content.read().logical_line_count());
        let gutter_cells = inline_gutter_cells(GutterStyle::InlineLineNumbers, lineno_digits) + 2;
        Self {
            content,
            cache,
            lang: syntax_ext,
            text_width: width.saturating_sub(gutter_cells as u16).max(1),
            chrome: SourceChrome::File {
                indent: " ".repeat(usize::from(indent_cells)),
                lineno_digits,
            },
        }
    }

    /// A code block `width` cells wide. Empty content takes one row.
    pub fn code(
        content: &'a TranscriptContent,
        cache: &'a RetainedFileViewCache,
        lang: &'a str,
        width: u16,
    ) -> Self {
        Self {
            content,
            cache,
            lang,
            text_width: width.max(1),
            chrome: SourceChrome::Code,
        }
    }

    fn is_empty_code(&self) -> bool {
        self.chrome.copies_source() && self.content.is_empty()
    }

    pub fn rows(&self) -> usize {
        if self.is_empty_code() {
            1
        } else {
            self.content.file_layout_rows(self.text_width)
        }
    }

    /// Row count of the first `max_rows` rows, without laying out the rest.
    pub fn edge_rows(&self, max_rows: usize) -> ContentTextWindow {
        if self.is_empty_code() {
            return ContentTextWindow {
                row_count: max_rows.min(1),
                truncated: max_rows == 0,
            };
        }
        self.content
            .visit_text_layout_head_rows(self.text_width, false, max_rows, |_| {})
    }

    /// Print the first `max_rows` rows, or the last ones for a `tail`.
    pub fn print_edge(
        &self,
        out: &mut LineBuilder,
        max_rows: usize,
        tail: bool,
    ) -> ContentTextWindow {
        if max_rows == 0 {
            return ContentTextWindow {
                row_count: 0,
                truncated: self.rows() > 0,
            };
        }
        if self.content.len() <= MAX_HIGHLIGHT_FILE_BYTES {
            let total = self.rows();
            let row_count = total.min(max_rows);
            let start = if tail { total - row_count } else { 0 };
            self.print(out, start..start + row_count);
            return ContentTextWindow {
                row_count,
                truncated: total > row_count,
            };
        }
        let bg = self.chrome.bg(out.theme());
        let print = |row: ContentTextRow<'_>| {
            let source = if self.chrome.copies_source() {
                row.text()
            } else {
                Cow::default()
            };
            self.chrome.print_plain_row(out, &source, &row, bg);
        };
        if tail {
            self.content
                .visit_text_layout_tail_rows(self.text_width, false, max_rows, print)
        } else {
            self.content
                .visit_text_layout_head_rows(self.text_width, false, max_rows, print)
        }
    }

    /// Print `rows` and return how many there were.
    pub fn print(&self, out: &mut LineBuilder, rows: std::ops::Range<usize>) -> u16 {
        let _perf = smelt_perf::perf::begin("render:source_block");
        let bg = self.chrome.bg(out.theme());
        if self.is_empty_code() {
            if !rows.contains(&0) {
                return 0;
            }
            out.set_source_text("");
            out.fill_line_bg(bg.unwrap_or(Color::Reset));
            out.newline();
            return 1;
        }
        let ranges = self.content.file_layout_ranges(self.text_width, rows);
        let (Some(first), Some(last)) = (ranges.first(), ranges.last()) else {
            return 0;
        };
        let highlighter = (self.content.len() <= MAX_HIGHLIGHT_FILE_BYTES).then(|| {
            self.cache.highlighter(self.lang, || match self.chrome {
                SourceChrome::File { .. } => Syntax::for_ext(self.lang),
                SourceChrome::Code => Syntax::for_lang(self.lang),
            })
        });
        let syntax = highlighter.as_deref().map(|highlighter| {
            retained_syntax(
                self.content,
                highlighter,
                first.line..last.line + 1,
                out.theme(),
            )
        });
        let plain = source::plain_foreground(out.theme());
        let mut emitted = 0u16;
        for range in &ranges {
            let row_range = range.row_offset..range.row_offset.saturating_add(range.row_count);
            let Some(line_range) = self.content.read().line_range(range.line) else {
                break;
            };
            let syntax = syntax
                .as_ref()
                .filter(|_| line_range.len() <= MAX_HIGHLIGHT_LINE_BYTES);
            let source = if syntax.is_some() || self.chrome.copies_source() {
                expanded_line(&self.content.read().slice(line_range))
            } else {
                String::new()
            };
            emitted = emitted.saturating_add(match syntax {
                Some(syntax) => print_retained_line(
                    out,
                    &source,
                    syntax.spans(range.line),
                    plain,
                    usize::from(self.text_width),
                    row_range,
                    bg,
                    |out, row| self.chrome.start_row(out, range.line, row, &source),
                ),
                None => self.content.visit_file_layout_line_rows(
                    self.text_width,
                    range.line,
                    row_range,
                    |row| self.chrome.print_plain_row(out, &source, &row, bg),
                ) as u16,
            });
        }
        emitted
    }
}

/// Columns left for diff text in `width`, after the gutter and the sign.
fn diff_text_width(cache: &DiffIr, width: u16, gutter: GutterStyle) -> usize {
    let lineno_digits = smelt_buffer::buffer::line_number_digits(cache.max_display_lineno);
    usize::from(width)
        .saturating_sub(inline_gutter_cells(gutter, lineno_digits) + 2)
        .max(1)
}

pub fn measure_diff_ir(cache: &DiffIr, width: u16, gutter: GutterStyle) -> usize {
    diff_row_layout(cache, diff_text_width(cache, width, gutter)).total_rows
}

/// Print visual `rows` of a diff `width` cells wide, after `indent_cells` of
/// indentation. Returns how many there were.
pub fn print_diff_ir(
    out: &mut LineBuilder,
    cache: &DiffIr,
    gutter: GutterStyle,
    indent_cells: u16,
    width: u16,
    rows: std::ops::Range<usize>,
) -> u16 {
    let _perf = smelt_perf::perf::begin("render:inline_diff_cached");

    // Single line-number column (` N `). The body sign ("+ "/"- "/"  ") is always
    // written inline regardless of mode. `Stamped` hands off the line number via
    // `SourceLine`; the host window's `LineNumberGutter` paints the column outside
    // the content width - so the in-content prefix is just the sign.
    let lineno_digits = smelt_buffer::buffer::line_number_digits(cache.max_display_lineno);
    let indent = " ".repeat(usize::from(indent_cells));
    let max_content = diff_text_width(cache, width, gutter);
    let skip = rows.start;
    let emit_limit = rows.len().min(usize::from(u16::MAX)) as u16;
    // Diff row fills come from the render theme. Themes that omit
    // `SmeltDiffAddBg` / `SmeltDiffDeleteBg` produce diffs without a row
    // background (text still highlights via syntax colors).
    let palette = diff_palette(out.theme());

    let row_layout = diff_row_layout(cache, max_content);
    let Some(first_line_index) = row_layout.line_index_for_row(skip) else {
        smelt_perf::perf::record_value("render:inline_diff_cached:source_lines", 0);
        return 0;
    };
    // Every line takes at least one row, so no later line can be emitted.
    let line_end = cache
        .lines
        .len()
        .min(first_line_index.saturating_add(usize::from(emit_limit)));
    let syntax = diff_line_spans(cache, first_line_index..line_end, out.theme());
    let plain = source::plain_foreground(out.theme());

    let mut seen_rows = row_layout.line_starts[first_line_index];
    let mut emitted = 0u16;
    let mut source_lines = 0u64;
    'lines: for (line_index, line) in cache.lines[..line_end]
        .iter()
        .enumerate()
        .skip(first_line_index)
    {
        if emitted >= emit_limit {
            break;
        }
        match line {
            DiffLine::Ellipsis => {
                if seen_rows < skip {
                    seen_rows = seen_rows.saturating_add(1);
                    continue;
                }
                out.print_gutter(&indent);
                match gutter {
                    GutterStyle::Stamped => {
                        out.set_source_line(smelt_buffer::buffer::SourceLine::Synthetic);
                    }
                    GutterStyle::InlineLineNumbers => {
                        out.print(&" ".repeat(inline_gutter_cells(gutter, lineno_digits)));
                    }
                }
                out.push_fg(Color::DarkGrey);
                out.print("⋮");
                out.pop_style();
                out.newline();
                emitted = emitted.saturating_add(1);
                seen_rows = seen_rows.saturating_add(1);
            }
            _ => {
                let (source_line, sign, bg, inline_bg, text, highlights) = match line {
                    DiffLine::Context { lineno, text } => (
                        smelt_buffer::buffer::SourceLine::Linear {
                            lineno: *lineno as u32,
                        },
                        None,
                        None,
                        None,
                        text.as_str(),
                        &[][..],
                    ),
                    DiffLine::Delete {
                        lineno,
                        text,
                        highlights,
                    } => (
                        smelt_buffer::buffer::SourceLine::Linear {
                            lineno: *lineno as u32,
                        },
                        Some(('-', Color::Red)),
                        palette.del.row_bg,
                        palette.del.inline_bg,
                        text.as_str(),
                        highlights.as_slice(),
                    ),
                    DiffLine::Insert {
                        lineno,
                        text,
                        highlights,
                    } => (
                        smelt_buffer::buffer::SourceLine::Linear {
                            lineno: *lineno as u32,
                        },
                        Some(('+', Color::Green)),
                        palette.add.row_bg,
                        palette.add.inline_bg,
                        text.as_str(),
                        highlights.as_slice(),
                    ),
                    DiffLine::Ellipsis => unreachable!(),
                };
                source_lines = source_lines.saturating_add(1);
                let visual_rows = split_syntax_spans_into_rows_with_highlights(
                    text,
                    &syntax[line_index - first_line_index],
                    plain,
                    highlights,
                    max_content,
                );
                let pad_meta = SpanMeta::unselectable();
                for (vi, vrow) in visual_rows.iter().enumerate() {
                    if seen_rows < skip {
                        seen_rows = seen_rows.saturating_add(1);
                        continue;
                    }
                    if emitted >= emit_limit {
                        break 'lines;
                    }
                    // For delete/insert rows the bg extends under the indent
                    // (the leftmost cells of the row) and across the trailing
                    // pad, so the strip reads as a single change-band. Indent
                    // and pad cells stay non-selectable; `pad_row_to_layout_width`
                    // emits the trailing spaces with the active bg.
                    out.save_style();
                    if let Some(bgv) = bg {
                        out.set_bg(bgv);
                    }
                    out.print_gutter(&indent);
                    emit_diff_prefix(out, gutter, source_line, vi, lineno_digits);
                    if let Some((ch, color)) = sign {
                        // bg is None when the theme doesn't define
                        // `SmeltDiffAddBg` / `SmeltDiffDeleteBg`; in that
                        // case skip the row-fill but still emit the sign.
                        if vi == 0 {
                            out.push_fg(color);
                            out.print(&format!("{} ", ch));
                            out.pop_style();
                        } else {
                            out.print("  ");
                        }
                        print_syntax_spans(out, vrow, bg, inline_bg);
                        if bg.is_some() {
                            out.pad_row_to_layout_width(pad_meta.clone());
                        }
                    } else {
                        out.print("  ");
                        print_syntax_spans(out, vrow, None, None);
                    }
                    out.pop_style();
                    out.newline();
                    emitted = emitted.saturating_add(1);
                    seen_rows = seen_rows.saturating_add(1);
                }
            }
        }
    }
    smelt_perf::perf::record_value("render:inline_diff_cached:source_lines", source_lines);
    emitted
}

/// Emit the diff row's left-of-content prefix per the chosen gutter style. `Stamped`
/// hands off via `SourceLine` (host window's `LineNumberGutter` paints the column);
/// `InlineLineNumbers` writes a local ` N ` column with the theme's `Comment` group.
fn emit_diff_prefix(
    out: &mut LineBuilder,
    gutter: GutterStyle,
    source_line: smelt_buffer::buffer::SourceLine,
    row: usize,
    lineno_digits: usize,
) {
    match gutter {
        GutterStyle::Stamped => out.stamp_chunk(row, source_line),
        GutterStyle::InlineLineNumbers => {
            let lineno = match source_line {
                smelt_buffer::buffer::SourceLine::Linear { lineno } if row == 0 => {
                    lineno.to_string()
                }
                _ => String::new(),
            };
            out.push_hl(crate::theme::intern("Comment"));
            out.print_gutter(&format!(" {lineno:>lineno_digits$} "));
            out.pop_style();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::builder::{display_width, test_util::render_test};

    fn chunks(parts: &[&str]) -> Vec<SharedContentSlice> {
        parts
            .iter()
            .map(|part| SharedContentSlice::from_owned((*part).to_string()))
            .collect()
    }

    #[test]
    fn styled_row_wrapping_keeps_split_graphemes_together() {
        let first = RenderMeta {
            fg: Color::Red,
            highlighted: false,
        };
        let second = RenderMeta {
            fg: Color::Blue,
            highlighted: true,
        };
        let spans = vec![
            RenderSpan {
                text: "a\u{1f469}".into(),
                meta: first.clone(),
            },
            RenderSpan {
                text: "\u{200d}\u{1f4bb}X".into(),
                meta: second.clone(),
            },
        ];
        let mut rows = Vec::new();
        visit_render_span_rows(spans, 3, 0..usize::MAX, |_, row| rows.push(row.to_vec()));
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            "a\u{1f469}\u{200d}\u{1f4bb}"
        );
        assert!(rows[0].iter().all(|span| span.meta == first));
        assert_eq!(rows[1][0].text, "X");
        assert_eq!(rows[1][0].meta, second);
    }

    #[test]
    fn retained_common_byte_scans_cross_chunks_and_partial_codepoints() {
        let cases = [
            (chunks(&["α", "beta"]), chunks(&["αb", "eta"]), 6, 6),
            (chunks(&["αx"]), chunks(&["βx"]), 1, 1),
            (chunks(&["xĀ"]), chunks(&["yƀ"]), 0, 1),
            (chunks(&["body"]), chunks(&["x", "body"]), 0, 4),
            (chunks(&["bo", "dy"]), chunks(&["body", "x"]), 4, 0),
            (chunks(&["a"]), chunks(&["b"]), 0, 0),
            (chunks(&[]), chunks(&["content"]), 0, 0),
            (chunks(&["content"]), chunks(&[]), 0, 0),
            (chunks(&["", "same", ""]), chunks(&["same"]), 4, 4),
        ];
        for (old, new, expected_prefix, expected_suffix) in cases {
            assert_eq!(
                common_prefix_bytes(&old, &new),
                expected_prefix,
                "prefix differs for {old:?} and {new:?}"
            );
            assert_eq!(
                common_suffix_bytes(&old, &new),
                expected_suffix,
                "suffix differs for {old:?} and {new:?}"
            );
        }
    }

    /// Print `count` rows from `skip` on, or all of them for a zero `count`.
    fn print_rows(
        out: &mut LineBuilder,
        cache: &DiffIr,
        gutter: GutterStyle,
        skip: usize,
        count: usize,
    ) -> u16 {
        let end = if count == 0 { usize::MAX } else { skip + count };
        let width = out.layout_width();
        print_diff_ir(out, cache, gutter, 0, width, skip..end)
    }

    fn count_lines(cache: &DiffIr) -> (usize, usize, usize, usize) {
        let (mut ctx, mut del, mut ins, mut ell) = (0, 0, 0, 0);
        for l in &cache.lines {
            match l {
                DiffLine::Context { .. } => ctx += 1,
                DiffLine::Delete { .. } => del += 1,
                DiffLine::Insert { .. } => ins += 1,
                DiffLine::Ellipsis => ell += 1,
            }
        }
        (ctx, del, ins, ell)
    }

    fn assert_text_layouts_measure(cache: &DiffIr) {
        for line in &cache.lines {
            let text = match line {
                DiffLine::Context { text, .. }
                | DiffLine::Delete { text, .. }
                | DiffLine::Insert { text, .. } => text,
                DiffLine::Ellipsis => continue,
            };
            assert_eq!(
                diff_line_layout(text).measure_unwrapped(),
                display_width(text.as_str())
            );
        }
    }

    #[test]
    fn diff_ir_text_measures_for_tabs_and_unicode() {
        let old = "fn main() {\n\tlet s = \"é😀\";\n}\n";
        let new = "fn main() {\n\tlet s = \"é😀!\";\n}\n";
        let cache = build_diff_ir(old, new, "", "rs", new);
        assert_text_layouts_measure(&cache);
    }

    #[test]
    fn diff_ir_marks_changed_characters_inside_replaced_lines() {
        let old = "let x = 1;\n";
        let new = "let x = 42;\n";
        let cache = build_diff_ir(old, new, "", "rs", new);

        let mut saw_delete = false;
        let mut saw_insert = false;
        for line in &cache.lines {
            match line {
                DiffLine::Delete {
                    text, highlights, ..
                } => {
                    assert_eq!(text, "let x = 1;");
                    let highlighted: String = highlights
                        .iter()
                        .map(|range| &text[range.start..range.end])
                        .collect();
                    assert_eq!(highlighted, "1");
                    saw_delete = true;
                }
                DiffLine::Insert {
                    text, highlights, ..
                } => {
                    assert_eq!(text, "let x = 42;");
                    let highlighted: String = highlights
                        .iter()
                        .map(|range| &text[range.start..range.end])
                        .collect();
                    assert_eq!(highlighted, "42");
                    saw_insert = true;
                }
                _ => {}
            }
        }
        assert!(saw_delete);
        assert!(saw_insert);
    }

    fn plain_syntax() -> (impl Fn(&str) -> Vec<InlineSyntaxSpan>, Color) {
        let theme = crate::theme::Theme::default();
        let plain = source::plain_foreground(&theme);
        (
            move |line: &str| source::line_spans(Syntax::for_ext("txt"), line, &theme),
            plain,
        )
    }

    #[test]
    fn syntax_spans_preserve_inline_highlight_metadata_when_wrapping() {
        let (syntax, plain) = plain_syntax();
        let rows = split_syntax_spans_into_rows_with_highlights(
            "abcdef",
            &syntax("abcdef"),
            plain,
            &[DiffByteRange { start: 2, end: 5 }],
            3,
        );
        let flags: Vec<(String, bool)> = rows
            .iter()
            .flat_map(|row| {
                row.iter()
                    .map(|span| (span.text.clone(), span.meta.highlighted))
            })
            .collect();
        assert_eq!(
            flags,
            vec![
                ("ab".to_string(), false),
                ("c".to_string(), true),
                ("de".to_string(), true),
                ("f".to_string(), false),
            ]
        );
    }

    #[test]
    fn split_syntax_spans_into_rows_wraps_at_max_width() {
        let (syntax, plain) = plain_syntax();
        let rows = split_syntax_spans_into_rows("abcdefghij", &syntax("abcdefghij"), plain, 4);
        assert_eq!(rows.len(), 3);
        let concat: String = rows
            .iter()
            .flat_map(|r| r.iter().map(|s| s.text.as_str()))
            .collect();
        assert_eq!(concat, "abcdefghij");
        assert_eq!(rows[0][0].text, "abcd");
        assert_eq!(rows[1][0].text, "efgh");
        assert_eq!(rows[2][0].text, "ij");
    }

    #[test]
    fn split_syntax_spans_into_rows_counts_display_width() {
        let (syntax, plain) = plain_syntax();
        let rows = split_syntax_spans_into_rows("😀abc", &syntax("😀abc"), plain, 2);
        assert_eq!(rows[0][0].text, "😀");
        assert_eq!(rows[1][0].text, "ab");
    }

    #[test]
    fn split_syntax_spans_into_rows_clamps_max_width_to_one() {
        let (syntax, plain) = plain_syntax();
        let rows = split_syntax_spans_into_rows("ab", &syntax("ab"), plain, 0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].text, "a");
        assert_eq!(rows[1][0].text, "b");
    }

    #[test]
    fn split_syntax_spans_into_rows_emits_empty_row_for_empty_input() {
        let (syntax, plain) = plain_syntax();
        let rows = split_syntax_spans_into_rows("", &syntax(""), plain, 4);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_empty());
    }

    #[test]
    fn syntax_spans_for_line_returns_non_empty_for_plain_text() {
        let (syntax, plain) = plain_syntax();
        let spans = syntax_spans_for_line("hello world", &syntax("hello world"), plain);
        assert!(!spans.is_empty());
        let concat: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(concat, "hello world");
    }

    #[test]
    fn carriage_returns_print_as_many_rows_as_they_measure() {
        // The content is 4 cells wide: a line ending must not wrap, and a
        // carriage return inside a line takes the cell it measures.
        for (old, new) in [("abcd\r\n", "abce\r\n"), ("abc\r\"x\"\n", "abc\r\"y\"\n")] {
            let cache = build_diff_ir(old, new, "", "rs", new);
            let measured = measure_diff_ir(&cache, 6, GutterStyle::Stamped);
            render_test(6, |out| {
                let printed = print_rows(out, &cache, GutterStyle::Stamped, 0, 0);
                assert_eq!(usize::from(printed), measured, "{old:?}");
            });
        }
        let cache = build_diff_ir("abcd\r\n", "abce\r\n", "", "rs", "abce\r\n");
        assert_eq!(measure_diff_ir(&cache, 6, GutterStyle::Stamped), 2);
    }

    #[test]
    fn visible_changes_marks_all_equal_lines_when_no_changes() {
        let changes = vec![
            (ChangeTag::Equal, "a"),
            (ChangeTag::Equal, "b"),
            (ChangeTag::Equal, "c"),
        ];
        let vis = visible_changes(&changes, 3);
        assert_eq!(vis, vec![false, false, false]);
    }

    #[test]
    fn visible_changes_expands_context_around_modifications() {
        // Indices:        0       1       2       3       4       5       6       7
        let changes = vec![
            (ChangeTag::Equal, "a"),
            (ChangeTag::Equal, "b"),
            (ChangeTag::Equal, "c"),
            (ChangeTag::Equal, "d"),
            (ChangeTag::Delete, "x"),
            (ChangeTag::Equal, "e"),
            (ChangeTag::Equal, "f"),
            (ChangeTag::Equal, "g"),
        ];
        let vis = visible_changes(&changes, 2);
        // ctx=2: lines within 2 of the Delete (idx 4) are visible
        // before: 2,3 visible; 0,1 hidden
        // delete: 4 visible
        // after: 5,6 visible; 7 hidden
        assert_eq!(vis, vec![false, false, true, true, true, true, true, false]);
    }

    #[test]
    fn visible_changes_with_zero_context_marks_only_changes() {
        let changes = vec![
            (ChangeTag::Equal, "a"),
            (ChangeTag::Insert, "x"),
            (ChangeTag::Equal, "b"),
        ];
        let vis = visible_changes(&changes, 0);
        assert_eq!(vis, vec![false, true, false]);
    }

    #[test]
    fn visible_changes_handles_empty_changes() {
        let vis = visible_changes(&[], 3);
        assert!(vis.is_empty());
    }

    #[test]
    fn visible_changes_treats_insert_and_delete_symmetrically() {
        let with_insert = vec![
            (ChangeTag::Equal, "a"),
            (ChangeTag::Equal, "b"),
            (ChangeTag::Insert, "+"),
            (ChangeTag::Equal, "c"),
        ];
        let with_delete = vec![
            (ChangeTag::Equal, "a"),
            (ChangeTag::Equal, "b"),
            (ChangeTag::Delete, "-"),
            (ChangeTag::Equal, "c"),
        ];
        assert_eq!(
            visible_changes(&with_insert, 1),
            visible_changes(&with_delete, 1)
        );
    }

    #[test]
    fn build_diff_ir_empty_inputs_produce_no_lines() {
        let cache = build_diff_ir("", "", "", "txt", "");
        let (ctx, del, ins, _) = count_lines(&cache);
        assert_eq!((ctx, del, ins), (0, 0, 0));
    }

    #[test]
    fn retained_diff_matches_full_file_string_diff() {
        let distant_old = (0..20)
            .map(|line| format!("line {line}\tvalue"))
            .collect::<Vec<_>>()
            .join("\n");
        let distant_new = distant_old
            .replacen("line 4\tvalue", "line 4\tchanged", 1)
            .replacen("line 15\tvalue", "line 15\tchanged", 1);
        let cases = [
            ("empty", "", ""),
            ("pure insertion", "", "new\nlines\n"),
            ("pure deletion", "old\nlines\n", ""),
            ("missing final newline", "same\n", "same"),
            ("unicode and tabs", "alpha\tβeta\n", "alpha\tγamma\n"),
            ("distant changes", &distant_old, &distant_new),
        ];

        let assert_matches = |case: &str, old: &str, new: &str| {
            let old_content = TranscriptContent::from(old.to_owned());
            let new_content = TranscriptContent::from(new.to_owned());
            let old_read = old_content.read();
            let new_read = new_content.read();
            assert_eq!(
                retained_lines(&old_read, 0..old_read.logical_line_count()),
                old.split_inclusive('\n').collect::<Vec<_>>(),
                "old retained lines differ for {case}"
            );
            assert_eq!(
                retained_lines(&new_read, 0..new_read.logical_line_count()),
                new.split_inclusive('\n').collect::<Vec<_>>(),
                "new retained lines differ for {case}"
            );
            drop((old_read, new_read));
            let expected = build_diff_ir(old, new, "", "rs", old);
            let retained = build_retained_diff_ir(&old_content, &new_content, "rs");

            assert_eq!(
                retained.max_display_lineno, expected.max_display_lineno,
                "line number width differs for {case}"
            );
            assert_eq!(
                retained.syntax_ext, expected.syntax_ext,
                "syntax differs for {case}"
            );
            assert_eq!(retained.lines, expected.lines, "lines differ for {case}");
        };

        for (case, old, new) in cases {
            assert_matches(case, old, new);
        }

        let mut seed = 0x5eed_u64;
        let mut generated_source = || {
            let mut source = String::new();
            for _ in 0..(seed as usize % 12) {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let line = match seed % 5 {
                    0 => "alpha",
                    1 => "beta\tvalue",
                    2 => "γamma",
                    3 => "repeated",
                    _ => "",
                };
                source.push_str(line);
                if seed & 1 == 0 {
                    source.push('\n');
                } else {
                    source.push_str("\r\n");
                }
            }
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            if seed & 1 == 0 {
                source.pop();
            }
            source
        };
        for case in 0..64 {
            let old = generated_source();
            let new = generated_source();
            assert_matches(&format!("generated case {case}"), &old, &new);
        }

        let large_old = (0..240)
            .map(|line| format!("line {line}: repeated {}", line % 7))
            .collect::<Vec<_>>()
            .join("\n");
        let large_new = large_old
            .replacen("line 40: repeated 5", "line 40: changed", 1)
            .replacen("line 200: repeated 4", "line 200: changed", 1);
        assert_matches("large distant changes", &large_old, &large_new);
    }

    #[test]
    fn build_diff_ir_pure_insert_emits_insert_lines() {
        let cache = build_diff_ir("", "new line\n", "", "txt", "new line\n");
        let (_, del, ins, _) = count_lines(&cache);
        assert!(
            ins >= 1,
            "expected at least one insert, got cache={cache:?}"
        );
        assert_eq!(del, 0);
    }

    #[test]
    fn build_diff_ir_pure_delete_emits_delete_lines() {
        let cache = build_diff_ir("removed\n", "", "removed\n", "txt", "");
        let (_, del, ins, _) = count_lines(&cache);
        assert!(del >= 1);
        assert_eq!(ins, 0);
    }

    #[test]
    fn build_diff_ir_replacement_produces_delete_and_insert() {
        let cache = build_diff_ir(
            "line two\n",
            "LINE TWO\n",
            "line two\n",
            "txt",
            "line one\nline two\nline three\n",
        );
        let (_, del, ins, _) = count_lines(&cache);
        assert!(del >= 1);
        assert!(ins >= 1);
        // Surrounding context lines should be present.
        let saw_context = cache
            .lines
            .iter()
            .any(|l| matches!(l, DiffLine::Context { .. }));
        assert!(saw_context);
    }

    #[test]
    fn build_diff_ir_anchor_locates_position_in_file() {
        let file = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
        let cache = build_diff_ir("gamma\n", "GAMMA\n", "gamma\n", "txt", file);
        // The first emitted line number for the delete should be near gamma (line 3).
        let first_lineno = cache.lines.iter().find_map(|l| match l {
            DiffLine::Delete { lineno, .. } => Some(*lineno),
            _ => None,
        });
        assert_eq!(first_lineno, Some(3));
    }

    #[test]
    fn snippet_diff_context_after_a_removed_line_follows_the_original_file() {
        let file = "a\nold one\nold two\nkeep\n}\nz\n";
        let cache = build_diff_ir("old one\nold two\nkeep", "new one\nkeep", "", "lua", file);
        let context: Vec<_> = cache
            .lines
            .iter()
            .filter_map(|line| match line {
                DiffLine::Context { lineno, text } => Some((*lineno, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(context, [(1, "a"), (3, "keep"), (4, "}"), (5, "z")]);
    }

    #[test]
    fn build_diff_ir_shows_the_change_when_the_file_is_unknown() {
        let cache = build_diff_ir("foo\n", "bar\n", "", "txt", "");
        assert_eq!(count_lines(&cache), (0, 1, 1, 0));
    }

    #[test]
    fn build_diff_ir_collapses_distant_unchanged_lines_with_ellipsis() {
        // Long file so view_end caps off; we still expect the cache to be non-trivial.
        let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let mut old = String::new();
        for i in 0..40 {
            old.push_str(&format!("line {i}\n"));
        }
        let mut new = old.clone();
        new = new
            .replace("line 5", "LINE 5")
            .replace("line 30", "LINE 30");
        let cache = build_diff_ir(&old, &new, "", "txt", &body);
        let (_, _, _, ell) = count_lines(&cache);
        assert!(ell >= 1, "expected at least one ellipsis collapse");
    }

    #[test]
    fn build_diff_ir_snippet_insert_no_duplication() {
        // File on disk already has the inserted content.
        let file = "auto_reload: Bool = false;\n\
             compact_threshold: Number = 0.80;\n\
             /// Anthropic prompt cache TTL. `false` uses the 5-minute ephemeral\n\
             /// TTL; `true` opts into the 1-hour TTL. Has no effect on\n\
             /// non-Anthropic providers.\n\
             cache_ttl_long: Bool = false;\n";

        let old = "compact_threshold: Number = 0.80;\n";
        let new = "compact_threshold: Number = 0.80;\n\
                   /// Anthropic prompt cache TTL. `false` uses the 5-minute ephemeral\n\
                   /// TTL; `true` opts into the 1-hour TTL. Has no effect on\n\
                   /// non-Anthropic providers.\n\
                   cache_ttl_long: Bool = false;\n";
        let cache = build_diff_ir(old, new, old, "rs", file);

        let mut insert_texts: Vec<String> = Vec::new();
        let mut ctx_texts: Vec<String> = Vec::new();
        for line in &cache.lines {
            match line {
                DiffLine::Insert { text, .. } => insert_texts.push(text.clone()),
                DiffLine::Context { text, .. } => ctx_texts.push(text.clone()),
                _ => {}
            }
        }
        for ins in &insert_texts {
            assert!(
                !ctx_texts.contains(ins),
                "insert line {ins:?} duplicated as context"
            );
        }
    }

    #[test]
    fn build_diff_ir_full_file_has_correct_line_numbers() {
        let old = "fn main() {\n    let x = 1;\n}\n";
        let new = "fn main() {\n    let x = 42;\n}\n";
        let cache = build_diff_ir(old, new, "    let x = 1;\n", "rs", new);

        let mut saw_delete = false;
        let mut saw_insert = false;
        for line in &cache.lines {
            match line {
                DiffLine::Delete { lineno, text, .. } => {
                    assert_eq!(*lineno, 2, "delete should be on line 2, got {lineno}");
                    assert!(text.contains("let x = 1"));
                    saw_delete = true;
                }
                DiffLine::Insert { lineno, text, .. } => {
                    assert_eq!(*lineno, 2, "insert should be on line 2, got {lineno}");
                    assert!(text.contains("let x = 42"));
                    saw_insert = true;
                }
                DiffLine::Context { text, .. } => {
                    // Context lines should not duplicate the change lines
                    assert!(
                        !text.contains("let x = 1") && !text.contains("let x = 42"),
                        "context line should not duplicate change: {text}"
                    );
                }
                _ => {}
            }
        }
        assert!(saw_delete, "expected a delete line");
        assert!(saw_insert, "expected an insert line");
    }

    #[test]
    fn whole_file_diffs_show_context_after_lines_were_added() {
        let old = "alpha\nbeta\n";
        let new = "one\ntwo\nthree\nalpha\nbeta\n";
        let context = |cache: &DiffIr| -> Vec<(usize, String)> {
            cache
                .lines
                .iter()
                .filter_map(|line| match line {
                    DiffLine::Context { lineno, text } => Some((*lineno, text.clone())),
                    _ => None,
                })
                .collect()
        };
        let expected = [(4, "alpha".to_string()), (5, "beta".to_string())];
        assert_eq!(context(&build_diff_ir(old, new, "", "txt", old)), expected);
        assert_eq!(
            context(&build_retained_diff_ir(&old.into(), &new.into(), "txt")),
            expected
        );
    }

    fn unchanged_lines_ir(content: &str, ext: &str) -> DiffIr {
        let lines = content
            .lines()
            .enumerate()
            .map(|(index, line)| context_line(index + 1, line.to_string()))
            .collect::<Vec<_>>();
        diff_ir(lines.len(), ext.to_string(), lines)
    }

    #[test]
    fn diff_ir_round_trips_through_json_without_runtime_caches() {
        let cache = unchanged_lines_ir("alpha\nbeta\n", "txt");
        assert_eq!(measure_diff_ir(&cache, 80, GutterStyle::Stamped), 2);
        render_test(80, |out| {
            print_rows(out, &cache, GutterStyle::Stamped, 0, 1);
        });
        {
            let runtime = render_cache(&cache);
            assert!(!runtime.row_layouts.is_empty());
            assert!(runtime.sides.is_some());
        }

        let encoded = serde_json::to_string(&cache).unwrap();
        let decoded: DiffIr = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.syntax_ext, "txt");
        assert_eq!(count_lines(&decoded), (2, 0, 0, 0));
        {
            let runtime = render_cache(&decoded);
            assert!(runtime.row_layouts.is_empty());
            assert!(runtime.sides.is_none());
        }
        assert_eq!(measure_diff_ir(&decoded, 80, GutterStyle::Stamped), 2);
    }

    #[test]
    fn numbered_source_views_share_gutter_width_and_wrapping() {
        for lineno in [1, 9, 10, 99, 100, 999, 1000, 9999, 10_000] {
            let cache = diff_ir(
                lineno,
                "txt".into(),
                vec![context_line(lineno, "abcdefghij".into())],
            );
            let digits = lineno.to_string().len().max(4);
            let width = (digits + 4 + 8) as u16;
            assert_eq!(
                measure_diff_ir(&cache, width, GutterStyle::InlineLineNumbers),
                2
            );
            let block = render_test(width, |out| {
                print_rows(out, &cache, GutterStyle::InlineLineNumbers, 0, 0);
            });
            assert_eq!(block.lines.len(), 2);
            assert!(block.lines[0]
                .text
                .starts_with(&format!(" {lineno:>digits$}   abcdefgh")));
            assert!(block.lines[1]
                .text
                .starts_with(&format!("{}ij", " ".repeat(digits + 4))));
        }
        let content = TranscriptContent::from("abcdefghij");
        let cache = RetainedFileViewCache::default();
        assert_eq!(SourceBlock::file(&content, &cache, "txt", 16, 0).rows(), 2);
        let block = render_test(16, |out| {
            SourceBlock::file(&content, &cache, "txt", 16, 0).print(out, 0..usize::MAX);
        });
        assert_eq!(block.lines.len(), 2);
        assert!(block.lines[0].text.starts_with("    1   abcdefgh"));
        assert!(block.lines[1].text.starts_with("        ij"));
    }

    #[test]
    fn retained_syntax_clips_tokens_across_visible_rows() {
        let red = Color::Rgb { r: 255, g: 0, b: 0 };
        let blue = Color::Rgb { r: 0, g: 0, b: 255 };
        let spans = [(0, 2, blue), (2, 7, red), (7, 12, blue)].into_iter().map(
            |(byte_start, byte_end, foreground)| InlineSyntaxSpan {
                byte_start,
                byte_end,
                foreground,
            },
        );
        let block = render_test(4, |out| {
            print_retained_line(
                out,
                "abcdefghijkl",
                spans,
                Color::Reset,
                4,
                1..3,
                None,
                |_, _| {},
            );
        });
        assert_eq!(block.lines.len(), 2);
        assert_eq!(block.lines[0].spans[0].text, "efg");
        assert_eq!(block.lines[0].spans[0].style.fg, Some(red));
        assert_eq!(block.lines[0].spans[1].text, "h");
        assert_eq!(block.lines[1].spans[0].text, "ijkl");
        assert_eq!(block.lines[1].spans[0].style.fg, Some(blue));
    }

    #[test]
    fn retained_file_view_measures_appends_and_renders_bounded_tail_rows() {
        let content = TranscriptContent::from(
            (0..300)
                .map(|line| format!("let value_{line} = {line};"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let cache = RetainedFileViewCache::default();
        assert_eq!(
            SourceBlock::file(&content, &cache, "txt", 80, 0).rows(),
            300
        );
        render_test(80, |out| {
            assert_eq!(
                SourceBlock::file(&content, &cache, "rs", 80, 0).print(out, 299..299 + 1),
                1
            );
        });
        assert!(cache.retained_bytes() > 0);

        content.append_owned("\nlet appended = true;".into());
        assert_eq!(
            SourceBlock::file(&content, &cache, "txt", 80, 0).rows(),
            301
        );
        render_test(80, |out| {
            assert_eq!(
                SourceBlock::file(&content, &cache, "rs", 80, 0).print(out, 300..300 + 1),
                1
            );
        });
    }

    #[test]
    fn retained_file_view_streams_bounded_rows_from_a_chunked_megabyte_line() {
        let content = TranscriptContent::new();
        let cache = RetainedFileViewCache::default();
        let mut rows = 0usize;
        for _ in 0..128 {
            content.append_owned("x".repeat(8 * 1024));
            let next = SourceBlock::file(&content, &cache, "txt", 80, 0).rows();
            assert!(next >= rows);
            rows = next;
        }
        assert!(rows > 10_000);

        let block = render_test(80, |out| {
            assert_eq!(
                SourceBlock::file(&content, &cache, "json", 80, 0)
                    .print(out, rows.saturating_sub(2)..rows.saturating_sub(2) + 2),
                2
            );
        });
        assert_eq!(block.lines.len(), 2);
        assert!(block.lines.iter().all(|line| line.text.contains('x')));
        assert_eq!(cache.retained_bytes(), 0);
    }

    #[test]
    fn print_diff_ir_respects_max_rows() {
        let cache = diff_ir(
            3,
            "txt".to_string(),
            (1..=3)
                .map(|i| context_line(i, format!("line{i}")))
                .collect(),
        );
        render_test(80, |out| {
            let emitted = print_rows(out, &cache, GutterStyle::Stamped, 0, 2);
            assert_eq!(emitted, 2);
        });
    }

    #[test]
    fn print_diff_ir_skips_leading_rows() {
        let cache = diff_ir(
            3,
            "txt".to_string(),
            (1..=3)
                .map(|i| context_line(i, format!("line{i}")))
                .collect(),
        );
        let block = render_test(80, |out| {
            let emitted = print_rows(out, &cache, GutterStyle::Stamped, 2, 0);
            assert_eq!(emitted, 1);
        });
        let joined: String = block
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("line3"));
        assert!(!joined.contains("line1"));
        assert!(!joined.contains("line2"));
    }

    #[test]
    fn print_diff_ir_skips_visual_rows_inside_wrapped_line() {
        let cache = diff_ir(
            1,
            "txt".to_string(),
            vec![context_line(1, "abcdefghij".to_string())],
        );
        let block = render_test(6, |out| {
            let emitted = print_rows(out, &cache, GutterStyle::Stamped, 1, 1);
            assert_eq!(emitted, 1);
        });
        let joined: String = block
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("efgh"), "got: {joined:?}");
        assert!(!joined.contains("abcd"), "got: {joined:?}");
    }

    #[test]
    fn deep_diff_ranges_reuse_the_cached_parse() {
        let content = (0..5_000)
            .map(|i| format!("let value_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        for ext in ["rs", "sh"] {
            let cache = unchanged_lines_ir(&content, ext);
            render_test(80, |out| {
                assert_eq!(print_rows(out, &cache, GutterStyle::Stamped, 4_000, 20), 20);
            });
            source::PARSED_LINES.with(|count| count.set(0));
            render_test(80, |out| {
                assert_eq!(print_rows(out, &cache, GutterStyle::Stamped, 4_010, 20), 20);
            });
            let parsed = source::PARSED_LINES.with(std::cell::Cell::get);
            assert!(parsed < 160, "{ext}: deep range parsed {parsed} lines");
        }
    }

    #[test]
    fn deep_diff_range_matches_full_render_with_multiline_syntax_and_wrapping() {
        let mut lines = Vec::new();
        for i in 0..240 {
            let line = match i {
                10 => "/* begin multiline comment".to_string(),
                210 => "end multiline comment */".to_string(),
                145 => {
                    "comment unicode é😀 and a wrapped tail abcdefghijklmnopqrstuvwxyz".to_string()
                }
                _ => format!("comment row {i:03} abcdefghijklmnopqrstuvwxyz"),
            };
            lines.push(line);
        }
        let content = lines.join("\n");
        let full_cache = unchanged_lines_ir(&content, "rs");
        let range_cache = unchanged_lines_ir(&content, "rs");
        let skip = 170;
        let count = 18;
        let full = render_test(32, |out| {
            print_rows(out, &full_cache, GutterStyle::Stamped, 0, 0);
        });
        let range = render_test(32, |out| {
            assert_eq!(
                usize::from(print_rows(
                    out,
                    &range_cache,
                    GutterStyle::Stamped,
                    skip,
                    count
                )),
                count
            );
        });
        let signature = |line: &crate::content::builder::test_util::TestLine| {
            (
                line.text.clone(),
                line.spans
                    .iter()
                    .map(|span| format!("{}|{:?}|{:?}", span.text, span.style, span.meta))
                    .collect::<Vec<_>>(),
            )
        };
        let expected = full
            .lines
            .iter()
            .skip(skip)
            .take(count)
            .map(signature)
            .collect::<Vec<_>>();
        let actual = range.lines.iter().map(signature).collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn diff_row_layout_cache_is_width_specific_and_bounded() {
        let cache = unchanged_lines_ir(
            "alpha abcdefghijklmnopqrstuvwxyz\nbeta abcdefghijklmnopqrstuvwxyz",
            "txt",
        );
        let shared = cache.clone();
        let narrow = measure_diff_ir(&cache, 12, GutterStyle::Stamped);
        let wide = measure_diff_ir(&cache, 80, GutterStyle::Stamped);
        assert!(narrow > wide);
        assert_eq!(wide, 2);
        assert_eq!(measure_diff_ir(&shared, 12, GutterStyle::Stamped), narrow);
        let _ = measure_diff_ir(&cache, 24, GutterStyle::Stamped);

        let runtime = render_cache(&shared);
        assert_eq!(runtime.row_layouts.len(), MAX_ROW_LAYOUTS);
        assert!(runtime
            .row_layouts
            .iter()
            .all(|layout| !layout.line_starts.is_empty()));
    }

    #[test]
    fn print_diff_ir_renders_delete_insert_and_ellipsis_markers() {
        let cache = diff_ir(
            10,
            "txt".to_string(),
            vec![
                context_line(1, "ctx".to_string()),
                DiffLine::Ellipsis,
                delete_line(5, "old".to_string()),
                insert_line(5, "new".to_string()),
            ],
        );
        let block = render_test(80, |out| {
            print_rows(out, &cache, GutterStyle::InlineLineNumbers, 0, 0);
        });
        let joined: String = block
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("ctx"));
        assert!(joined.contains("old"));
        assert!(joined.contains("new"));
        assert!(joined.contains("⋮"));
        assert!(joined.contains('-'));
        assert!(joined.contains('+'));
    }
}
