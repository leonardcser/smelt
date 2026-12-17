//! Buffer parser for the prompt input: projects attachments / @refs into
//! display rows, highlights them, and writes source↔display coord maps to the
//! buffer for cursor mapping. Window layout owns soft wrapping.

use crate::prompt_spans::{build_display_spans, Span, TAB_DISPLAY};
use smelt_buffer::attached::SourceEdit;
use smelt_buffer::attachment::Attachment;
use smelt_buffer::buffer::{Buffer, BufferParser, LineCursorPolicy, LineDecoration, SpanMeta};
use smelt_buffer::cell_width;
use smelt_buffer::coords::{ProjectionMaps, RowProjection};
use smelt_buffer::theme::{intern, HlGroup, Theme};
use std::sync::{Arc, Mutex};

/// Without a placeholder or known commands by default.
#[derive(Default)]
pub struct PromptBufferParser {
    placeholder: Arc<Mutex<Option<String>>>,
    commands: Arc<smelt_core::commands::CommandCatalog>,
}

impl PromptBufferParser {
    pub fn with_placeholder(
        placeholder: Arc<Mutex<Option<String>>>,
        commands: Arc<smelt_core::commands::CommandCatalog>,
    ) -> Self {
        Self {
            placeholder,
            commands,
        }
    }
}

/// A highlighted cell range on a display row, relative to the first projected row.
struct PromptHighlight {
    row: usize,
    cells: std::ops::Range<u16>,
    group: HlGroup,
    meta: SpanMeta,
}

/// One highlight per attachment label, resolved @ref and text of a mark,
/// split at newlines. An attachment label stands in for the caret while the
/// cursor sits on it; the text of a mark is left out of copies.
fn span_highlights(spans: &[Span]) -> Vec<PromptHighlight> {
    let accent = intern("SmeltAccent");
    let attachment_cursor = intern("SmeltAttachmentCursor");
    let mut out = Vec::new();
    let (mut row, mut cell) = (0usize, 0u16);
    for span in spans {
        let (text, highlight) = match span {
            Span::Attachment(t) => (
                t.as_str(),
                Some((accent, SpanMeta::cursor_hl(attachment_cursor))),
            ),
            Span::AtRef(t) => (t.as_str(), Some((accent, SpanMeta::default()))),
            Span::Mark(t, hl) => (t.as_str(), Some((*hl, SpanMeta::unselectable()))),
            Span::Plain(t) | Span::AtToken(t) | Span::AtQuoteStart(t) => (t.as_str(), None),
            Span::Tab => (TAB_DISPLAY, None),
        };
        for (index, piece) in text.split('\n').enumerate() {
            if index > 0 {
                row += 1;
                cell = 0;
            }
            let end = cell.saturating_add(cell_width::text_width_u16(piece));
            if let Some((group, meta)) = highlight.as_ref().filter(|_| end > cell) {
                out.push(PromptHighlight {
                    row,
                    cells: cell..end,
                    group: *group,
                    meta: meta.clone(),
                });
            }
            cell = end;
        }
    }
    out
}

/// The display rows of a stretch of source that starts at a line start.
struct ProjectedRows {
    lines: Vec<String>,
    rows: Vec<RowProjection>,
    highlights: Vec<PromptHighlight>,
    /// No `@"` is left open, so the lines after can be projected on their own.
    closed: bool,
}

/// The text a mark shows before byte `.0` of the source, with its style.
type TextMark<'a> = (usize, &'a str, HlGroup);

/// `spans` of `source` with the text of each mark in `marks`, by byte of
/// `source`, before the char at its byte.
fn with_text_marks(spans: Vec<Span>, source: &str, marks: &[TextMark]) -> Vec<Span> {
    fn push_marks<'a>(
        out: &mut Vec<Span>,
        marks: &mut std::iter::Peekable<impl Iterator<Item = &'a TextMark<'a>>>,
        byte: usize,
    ) {
        while let Some((_, text, hl)) = marks.next_if(|(at, ..)| *at <= byte) {
            out.push(Span::Mark(text.to_string(), *hl));
        }
    }
    if marks.is_empty() {
        return spans;
    }
    let mut out = Vec::with_capacity(spans.len() + marks.len() * 2);
    let mut marks = marks.iter().peekable();
    let mut source_chars = source.char_indices().map(|(byte, _)| byte);
    for span in spans {
        let (text, make): (String, fn(String) -> Span) = match span {
            Span::Plain(t) => (t, Span::Plain),
            Span::AtRef(t) => (t, Span::AtRef),
            Span::AtToken(t) => (t, Span::AtToken),
            Span::AtQuoteStart(t) => (t, Span::AtQuoteStart),
            Span::Mark(..) => {
                out.push(span);
                continue;
            }
            Span::Tab | Span::Attachment(_) => {
                if let Some(byte) = source_chars.next() {
                    push_marks(&mut out, &mut marks, byte);
                }
                out.push(span);
                continue;
            }
        };
        let mut piece = String::new();
        for ch in text.chars() {
            let byte = source_chars.next().unwrap_or(source.len());
            if marks.peek().is_some_and(|(at, ..)| *at <= byte) {
                if !piece.is_empty() {
                    out.push(make(std::mem::take(&mut piece)));
                }
                push_marks(&mut out, &mut marks, byte);
            }
            piece.push(ch);
        }
        if !piece.is_empty() {
            out.push(make(piece));
        }
    }
    push_marks(&mut out, &mut marks, source.len());
    out
}

impl ProjectedRows {
    /// Project `source`, which starts at byte `base` of the whole prompt and
    /// holds `attachments`' markers, with the text of `marks`, whose bytes
    /// are in `source`.
    fn new(source: &str, base: usize, attachments: &[Attachment], marks: &[TextMark]) -> Self {
        let spans = with_text_marks(build_display_spans(source, attachments), source, marks);
        let mut out = Self {
            lines: vec![String::new()],
            rows: vec![RowProjection {
                source_start: base,
                restart: true,
                ..Default::default()
            }],
            highlights: span_highlights(&spans),
            closed: true,
        };
        let mut source_chars = source.chars();
        let mut byte = 0;
        let mut line_start = 0;
        for span in &spans {
            if matches!(span, Span::AtQuoteStart(_)) {
                out.closed = false;
            }
            match span {
                Span::Plain(t) | Span::AtRef(t) | Span::AtToken(t) | Span::AtQuoteStart(t) => {
                    for ch in t.chars() {
                        byte += source_chars
                            .next()
                            .expect("prompt span source character")
                            .len_utf8();
                        if ch == '\n' {
                            line_start = byte;
                            out.lines.push(String::new());
                            out.rows.push(RowProjection {
                                source_start: base + byte,
                                restart: out.closed && matches!(span, Span::Plain(_)),
                                ..Default::default()
                            });
                        } else {
                            out.lines.last_mut().expect("a projected line").push(ch);
                        }
                    }
                }
                Span::Mark(text, _) => {
                    for ch in text.chars() {
                        if ch == '\n' {
                            line_start = byte;
                            out.lines.push(String::new());
                            out.rows.push(RowProjection {
                                source_start: base + byte,
                                continues: true,
                                ..Default::default()
                            });
                            continue;
                        }
                        out.lines.last_mut().expect("a projected line").push(ch);
                        let inserts = &mut out.rows.last_mut().expect("a projected row").inserts;
                        match inserts.last_mut() {
                            Some((at, chars)) if *at == byte - line_start => *chars += 1,
                            _ => inserts.push((byte - line_start, 1)),
                        }
                    }
                }
                Span::Tab | Span::Attachment(_) => {
                    let label = match span {
                        Span::Attachment(label) => label.as_str(),
                        _ => TAB_DISPLAY,
                    };
                    out.rows
                        .last_mut()
                        .expect("a projected row")
                        .expansions
                        .push((byte - line_start, label.chars().count()));
                    out.lines
                        .last_mut()
                        .expect("a projected line")
                        .push_str(label);
                    byte += source_chars
                        .next()
                        .expect("prompt span source character")
                        .len_utf8();
                }
            }
        }
        out
    }

    /// Drop the row the source's final newline starts, which belongs to the
    /// lines kept after it.
    fn without_last_row(mut self) -> Self {
        self.lines.pop();
        self.rows.pop();
        self
    }
}

impl BufferParser for PromptBufferParser {
    fn dependency_key(&self, source: &str, _theme: &Theme) -> u64 {
        u64::from(self.command_token(source).is_some())
    }

    fn parse(&self, buf: &mut Buffer, source: &str, _width: u16) {
        let placeholder = self.placeholder.lock().unwrap().clone();
        let mut marks = buf.source_marks().texts();
        // An empty prompt without marks of its own shows its placeholder as
        // ghost text, the way a suggestion shows.
        if let Some(text) = placeholder.as_deref().filter(|text| !text.is_empty()) {
            if source.is_empty() && marks.is_empty() {
                marks.push((0, text, intern("GhostText")));
            }
        }
        let rows = ProjectedRows::new(source, 0, &buf.attachments, &marks);
        let row_count = buf.line_count();
        self.install(buf, source, 0..row_count, rows, 0);
    }

    fn parse_incremental(
        &self,
        buf: &mut Buffer,
        source: &str,
        _width: u16,
        edit: SourceEdit,
    ) -> bool {
        if source.is_empty() {
            return false;
        }
        let Some(maps) = buf.projection_maps() else {
            return false;
        };
        let Some(first) = maps.restart_row_at(edit.start) else {
            return false;
        };
        let from = maps.rows()[first].source_start;
        let shift = edit.new_end as isize - edit.old_end as isize;
        // Old rows from the line after the edit on stay when the new parse
        // reaches that line in the same state the old one did.
        let line_end = source[edit.new_end..]
            .find('\n')
            .map(|i| edit.new_end + i + 1);
        let kept = line_end.and_then(|end| {
            let old = end.checked_add_signed(-shift)?;
            let row = maps.row_at(old);
            let restarts = maps.rows()[row].source_start == old && maps.rows()[row].restart;
            restarts.then_some((end, row))
        });
        let attachments = &buf.attachments
            [smelt_buffer::attached::markers_in(source, &buf.attachments, 0..from)..];
        let marks: Vec<TextMark> = buf
            .source_marks()
            .texts()
            .into_iter()
            .filter_map(|(at, text, hl)| Some((at.checked_sub(from)?, text, hl)))
            .collect();
        let rest = || ProjectedRows::new(&source[from..], from, attachments, &marks);
        let (rows, old_end) = match kept {
            Some((end, row)) => {
                // Marks at the kept line's start show on its kept rows.
                let before = &marks[..marks.partition_point(|(at, ..)| *at < end - from)];
                let rows = ProjectedRows::new(&source[from..end], from, attachments, before);
                if rows.closed {
                    (rows.without_last_row(), row)
                } else {
                    (rest(), maps.rows().len())
                }
            }
            None => (rest(), maps.rows().len()),
        };
        self.install(buf, source, first..old_end, rows, shift);
        true
    }
}

/// Highlight the source ranges of the style marks of `buf`, whose rows show
/// `source`, on the display rows `rows`.
fn style_marks(buf: &mut Buffer, source: &str, rows: std::ops::Range<usize>) {
    let Some(maps) = buf.projection_maps() else {
        return;
    };
    let mut highlights = Vec::new();
    for (range, hl) in buf.source_marks().styles() {
        for (row, cols) in maps.display_ranges(source, range) {
            if !rows.contains(&row) {
                continue;
            }
            let line = buf.get_line(row).unwrap_or_default();
            let cell = |col| {
                let byte = smelt_buffer::text::byte_of_char(line, col);
                smelt_buffer::text::byte_to_cell(line, byte) as u16
            };
            highlights.push((row, cell(cols.start), cell(cols.end), hl));
        }
    }
    for (row, start, end, hl) in highlights {
        buf.add_highlight_group_with_meta(row, start, end, hl, SpanMeta::default());
    }
}

impl PromptBufferParser {
    /// Accent for a known command token on the first row, and for the shell
    /// `!` prefix of a one-line prompt. Reads only the first row, so edits
    /// below it never change them.
    fn first_line_highlights(&self, source: &str, buf: &Buffer) -> Vec<PromptHighlight> {
        let mut out = Vec::new();
        let first = buf.get_line(0).unwrap_or_default();
        if let Some(token) = self.command_token(source) {
            let rest = smelt_buffer::text::trim_start_whitespace(first);
            let lead = cell_width::text_width_u16(&first[..first.len() - rest.len()]);
            let end = smelt_buffer::text::byte_of_char(rest, token.chars().count());
            out.push(PromptHighlight {
                row: 0,
                cells: lead..lead + cell_width::text_width_u16(&rest[..end]),
                group: intern("SmeltAccent"),
                meta: SpanMeta::default(),
            });
        }
        let is_exec = buf.line_count() == 1
            && (source == "!"
                || matches!(source.as_bytes(), [b'!', c, ..] if !c.is_ascii_whitespace()));
        if is_exec {
            out.push(PromptHighlight {
                row: 0,
                cells: 0..1,
                group: intern("SmeltExecPrefix"),
                meta: SpanMeta::default(),
            });
        }
        out
    }

    /// The known command the first row of `source` starts with.
    fn command_token<'a>(&self, source: &'a str) -> Option<&'a str> {
        let first = source.split('\n').next().unwrap_or_default();
        self.commands
            .command_token(smelt_buffer::text::trim_start_whitespace(first))
    }

    /// Put `projected` in place of the display rows `old`, whose lines' source
    /// moved by `shift` bytes after them.
    fn install(
        &self,
        buf: &mut Buffer,
        source: &str,
        old: std::ops::Range<usize>,
        projected: ProjectedRows,
        shift: isize,
    ) {
        smelt_perf::perf::record_value("prompt:projected_rows", projected.rows.len() as u64);
        let ProjectedRows {
            lines,
            rows,
            mut highlights,
            ..
        } = projected;
        let first = old.start;
        let row_count = rows.len();
        buf.set_lines(first, old.end, lines);
        // Virtual text is excluded from copies, but it isn't a gutter. Keep
        // the projected caret before it even when it fills the entire row.
        for (index, row) in rows.iter().enumerate() {
            if !row.inserts.is_empty() {
                buf.set_decoration(
                    first + index,
                    LineDecoration {
                        cursor_policy: LineCursorPolicy::PreserveRequested,
                        ..Default::default()
                    },
                );
            }
        }
        if first == 0 {
            highlights.extend(self.first_line_highlights(source, buf));
        }
        for highlight in highlights
            .into_iter()
            .filter(|h| h.row < row_count && !h.cells.is_empty())
        {
            buf.add_highlight_group_with_meta(
                first + highlight.row,
                highlight.cells.start,
                highlight.cells.end,
                highlight.group,
                highlight.meta,
            );
        }
        let maps = match buf.take_projection_maps() {
            Some(mut maps) => {
                maps.splice(old, rows, shift);
                maps
            }
            None => ProjectionMaps::new(rows),
        };
        buf.set_projection_maps(maps);
        style_marks(buf, source, first..first + row_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_buffer::attachment::ATTACHMENT_MARKER;
    use smelt_buffer::buffer::BufCreateOpts;

    fn make_buf_with_parser(parser: Arc<dyn BufferParser>) -> Buffer {
        let mut buf = Buffer::new(smelt_buffer::buffer::BufId(0), BufCreateOpts::default());
        buf.set_parser(parser);
        buf
    }

    fn empty_commands() -> Arc<smelt_core::commands::CommandCatalog> {
        Arc::new(smelt_core::commands::CommandCatalog::default())
    }

    fn assert_matches_full_projection(buf: &Buffer, width: u16) {
        let mut full = buf.clone();
        full.invalidate_render_cache();
        full.ensure_rendered_at(width);
        assert_eq!(buf.lines(), full.lines(), "source: {:?}", buf.source());
        assert_eq!(buf.projection_maps(), full.projection_maps());
        for row in 0..buf.line_count() {
            assert_eq!(buf.highlights_at(row), full.highlights_at(row));
            assert_eq!(buf.decoration_at(row), full.decoration_at(row));
            for col in 0..=cell_width::text_width(buf.get_line(row).unwrap()) + 1 {
                assert_eq!(
                    buf.byte_at_display_pos(row, col),
                    full.byte_at_display_pos(row, col)
                );
            }
        }
        for byte in 0..=buf.source().len() + 1 {
            assert_eq!(buf.display_cursor_pos(byte), full.display_cursor_pos(byte));
        }
    }

    #[test]
    fn command_catalog_changes_refresh_cached_and_retained_rows() {
        let names = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let commands = Arc::new(smelt_core::commands::CommandCatalog::new(names.clone()));
        let parser = Arc::new(PromptBufferParser::with_placeholder(
            Arc::new(Mutex::new(None)),
            commands.clone(),
        ));
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("/dynamic args\nlast".into());
        buf.ensure_rendered_at(80);
        assert!(buf.highlights_at(0).is_empty());

        names.lock().unwrap().insert("dynamic".into());
        assert!(buf.ensure_rendered_at(80));
        assert!(!buf.highlights_at(0).is_empty());
        assert!(!buf.ensure_rendered_at(80));

        names.lock().unwrap().remove("dynamic");
        let end = buf.source().len();
        buf.text_mut().insert(end, 'x');
        assert!(buf.ensure_rendered_at(80));
        assert!(buf.highlights_at(0).is_empty());
        assert_matches_full_projection(&buf, 80);

        commands.activate(Arc::new(Mutex::new(std::collections::HashSet::from([
            "dynamic".into(),
        ]))));
        assert!(buf.ensure_rendered_at(80));
        assert!(!buf.highlights_at(0).is_empty());
    }

    #[test]
    fn unchanged_file_references_refresh_on_full_projection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reference.txt");
        std::fs::write(&path, "reference").unwrap();
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser);
        buf.set_source(format!("@\"{}\"\nlast", path.display()));
        buf.ensure_rendered_at(80);
        let highlights = buf.highlights_at(0).to_vec();
        assert!(!highlights.is_empty());
        std::fs::remove_file(&path).unwrap();

        let end = buf.source().len();
        buf.text_mut().insert(end, 'x');
        buf.ensure_rendered_at(80);
        assert_eq!(buf.highlights_at(0), highlights);

        buf.invalidate_render_cache();
        buf.ensure_rendered_at(80);
        assert!(buf.highlights_at(0).is_empty());
        std::fs::write(&path, "reference").unwrap();
        buf.ensure_rendered_at(79);
        assert!(!buf.highlights_at(0).is_empty());
    }

    #[test]
    fn incremental_prompt_projection_matches_full_parse() {
        let id = Attachment::image("中.png".into(), "data:x".into());
        let second_id = Attachment::image("other.png".into(), "data:y".into());
        let parser = Arc::new(PromptBufferParser::default());
        for source in [
            "first\nsecond\nlast".to_string(),
            format!("first\n@\"{}\"\nlast", env!("CARGO_MANIFEST_DIR")),
            "first\ne\u{301}中👩\u{200d}💻\tlast".to_string(),
            "!ls\nlast".to_string(),
            "first\n@\"missing\n@nested\"\nlast".to_string(),
            "first\n@\"missing\nlast".to_string(),
            "first\r\ncontrol\0\nlast".to_string(),
            format!("{ATTACHMENT_MARKER}\nrow\t{ATTACHMENT_MARKER}\nlast"),
            format!("first\n@\"missing{ATTACHMENT_MARKER}\"\n{ATTACHMENT_MARKER} last"),
        ] {
            let ids = [id.clone(), second_id.clone()]
                .into_iter()
                .cycle()
                .take(source.matches(ATTACHMENT_MARKER).count())
                .collect();
            let mut initial = make_buf_with_parser(parser.clone());
            initial.text_mut().install(source.clone(), ids);
            initial.ensure_rendered_at(20);
            for byte in 0..=source.len() {
                for replacement in ["", "x", "\n", "\t", "\u{301}", "\""] {
                    let mut buf = initial.clone();
                    buf.text_mut()
                        .replace_range(byte..(byte + 1).min(source.len()), replacement);
                    buf.ensure_rendered_at(20);
                    assert_matches_full_projection(&buf, 20);
                    let end = buf.source().len();
                    buf.text_mut().insert_str(end, "\nnext");
                    buf.text_mut().insert_str(end.saturating_sub(2), "中");
                    buf.ensure_rendered_at(20);
                    assert_matches_full_projection(&buf, 20);
                    buf.ensure_rendered_at(9);
                    assert_matches_full_projection(&buf, 9);
                }
            }
        }
    }

    #[test]
    fn projection_positions_stay_bounded_before_reparsing_a_shrunk_source() {
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("first\n中\nlast".into());
        buf.ensure_rendered_at(20);
        buf.text_mut().clear();
        for row in 0..buf.line_count() {
            assert_eq!(buf.byte_at_display_pos(row, 100), 0);
        }
        buf.ensure_rendered_at(20);
        assert_matches_full_projection(&buf, 20);
    }

    #[test]
    fn parser_keeps_prompt_lines_unwrapped() {
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser.clone());
        buf.set_source("a".repeat(79));
        buf.ensure_rendered_at(10);
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.get_line(0).unwrap().chars().count(), 79);
    }

    #[test]
    fn parser_splits_source_newlines_only() {
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser.clone());
        buf.set_source("hello world\nsecond".into());
        buf.ensure_rendered_at(10);
        assert_eq!(buf.line_count(), 2);
        assert_eq!(buf.get_line(0).unwrap(), "hello world");
        assert_eq!(buf.get_line(1).unwrap(), "second");
    }

    #[test]
    fn parser_expands_tabs_for_display_without_changing_source_mapping() {
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("a\tb".into());
        buf.ensure_rendered_at(80);

        assert_eq!(buf.get_line(0), Some("a    b"));
        assert_eq!(buf.display_cursor_pos(2), (0, 5));
        assert_eq!(buf.byte_at_display_pos(0, 5), 2);
    }

    #[test]
    fn parser_projects_grapheme_boundaries_to_terminal_cells() {
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser);
        let source = "e\u{301}👩\u{200d}💻9\u{fe0f}🇨🇦";
        buf.set_source(source.into());
        buf.ensure_rendered_at(80);

        let mut col = 0usize;
        assert_eq!(buf.display_cursor_pos(0), (0, 0));
        for (byte, grapheme) in cell_width::grapheme_indices(source) {
            let end = byte + grapheme.len();
            col += cell_width::text_width(grapheme);
            assert_eq!(buf.display_cursor_pos(end), (0, col));
            assert_eq!(buf.byte_at_display_pos(0, col), end);
        }
    }

    #[test]
    fn parser_renders_empty_prompt_placeholder_as_ghost_display() {
        let placeholder = Arc::new(Mutex::new(Some("ghost prediction wraps".to_string())));
        let parser = Arc::new(PromptBufferParser::with_placeholder(
            placeholder,
            empty_commands(),
        ));
        let mut buf = make_buf_with_parser(parser);

        buf.ensure_rendered_at(10);

        assert_eq!(buf.get_line(0), Some("ghost prediction wraps"));
        assert_eq!(buf.byte_at_display_pos(0, 10), 0);
        assert!(buf
            .highlights_at(0)
            .iter()
            .any(|span| !span.meta.selectable));
    }

    #[test]
    fn parser_clears_stale_placeholder_when_placeholder_disappears() {
        let placeholder = Arc::new(Mutex::new(Some("ghost".to_string())));
        let parser = Arc::new(PromptBufferParser::with_placeholder(
            placeholder.clone(),
            empty_commands(),
        ));
        let mut buf = make_buf_with_parser(parser);
        buf.ensure_rendered_at(10);

        *placeholder.lock().unwrap() = None;
        buf.invalidate_render_cache();
        buf.ensure_rendered_at(10);

        assert_eq!(buf.lines().len(), 1);
        assert!(buf.lines()[0].is_empty());
        assert_eq!(buf.byte_at_display_pos(0, 10), 0);
    }

    #[test]
    fn parser_ignores_placeholder_when_source_is_nonempty() {
        let placeholder = Arc::new(Mutex::new(Some("ghost".to_string())));
        let parser = Arc::new(PromptBufferParser::with_placeholder(
            placeholder,
            empty_commands(),
        ));
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("real".into());

        buf.ensure_rendered_at(10);

        assert_eq!(buf.get_line(0), Some("real"));
        assert!(buf.highlights_at(0).iter().all(|span| span.meta.selectable));
    }

    #[test]
    fn parser_highlights_multiline_command_token_only() {
        let names = Arc::new(Mutex::new(std::collections::HashSet::from([
            "simplify".to_string()
        ])));
        let parser = Arc::new(PromptBufferParser::with_placeholder(
            Arc::new(Mutex::new(None)),
            Arc::new(smelt_core::commands::CommandCatalog::new(names)),
        ));
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("/simplify first line\nsecond line".into());
        buf.ensure_rendered_at(80);

        let first_row: Vec<_> = buf
            .highlights_at(0)
            .iter()
            .map(|h| (h.col_start, h.col_end))
            .collect();
        assert_eq!(first_row, [(0, 9)], "only /simplify is highlighted");
        assert!(
            buf.highlights_at(1).is_empty(),
            "expected following lines to stay unhighlighted, got {:?}",
            buf.highlights_at(1)
        );
    }

    #[test]
    fn parser_maps_cursor_past_attachment() {
        use smelt_buffer::ATTACHMENT_MARKER;
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser.clone());
        let source = format!("a{ATTACHMENT_MARKER}b");
        buf.text_mut().install(
            source.clone(),
            vec![Attachment::image("img.png".into(), "data:xx".into())],
        );
        buf.ensure_rendered_at(80);

        // Cursor at start of "b" (byte offset after marker).
        let marker_len = ATTACHMENT_MARKER.len_utf8();
        let b_byte = 1 + marker_len;
        let (row, col) = buf.display_cursor_pos(b_byte);
        assert_eq!(row, 0);
        // "a" + "[img.png]" = 1 + 9 = 10 chars, so "b" is at col 10.
        assert_eq!(col, 10);

        // Reverse: display pos (0, 10) → source byte at "b".
        let byte = buf.byte_at_display_pos(0, 10);
        assert_eq!(byte, b_byte);
        // Reference the parser so the borrow-checker doesn't optimize out the keep-alive.
        let _ = &parser;
    }

    #[test]
    fn marks_show_text_beside_the_source_and_style_its_ranges() {
        use smelt_buffer::source_marks::SourceMark;
        let mut buf = make_buf_with_parser(Arc::new(PromptBufferParser::default()));
        buf.text_mut().replace_range(0..0, "ab\ncd");
        let ns = smelt_buffer::buffer::create_namespace("test.marks");
        let (ghost, strike) = (intern("GhostText"), intern("SmeltDiffDeleteInlineBg"));
        buf.add_source_mark(
            ns,
            SourceMark::Text {
                at: 1,
                text: "XY".into(),
                hl: ghost,
            },
        );
        buf.add_source_mark(
            ns,
            SourceMark::Text {
                at: 4,
                text: "P\nQ".into(),
                hl: ghost,
            },
        );
        buf.add_source_mark(
            ns,
            SourceMark::Style {
                range: 3..5,
                hl: strike,
            },
        );
        buf.ensure_rendered_at(80);

        assert_eq!(buf.lines(), ["aXYb", "cP", "Qd"]);
        assert_eq!(buf.display_cursor_pos(1), (0, 1));
        assert_eq!(buf.display_cursor_pos(4), (1, 1));
        assert_eq!(buf.display_cursor_pos(5), (2, 2));
        assert_eq!(buf.byte_at_display_pos(0, 2), 1);
        let row = |r: usize| {
            buf.highlights_at(r)
                .into_iter()
                .map(|h| (h.col_start, h.col_end, h.hl, h.meta.selectable))
                .collect::<Vec<_>>()
        };
        assert_eq!(row(0), [(1, 3, ghost, false)]);
        assert_eq!(row(1), [(1, 2, ghost, false), (0, 1, strike, true)]);
        assert_eq!(row(2), [(0, 1, ghost, false), (1, 2, strike, true)]);
        assert_eq!(buf.copy_range(0..buf.source().len()).clipboard, "ab\ncd");

        buf.text_mut().replace_range(0..0, "z");
        buf.ensure_rendered_at(80);
        assert_eq!(buf.lines(), ["zaXYb", "cP", "Qd"], "marks move with edits");
        buf.clear_source_marks(ns);
        buf.ensure_rendered_at(80);
        assert_eq!(buf.lines(), ["zab", "cd"]);
    }

    #[test]
    fn edits_beside_marks_project_like_a_full_parse() {
        use smelt_buffer::source_marks::SourceMark;
        let source = "first\nsecond\nlast";
        let ns = smelt_buffer::buffer::create_namespace("test.marks.incremental");
        let mut initial = make_buf_with_parser(Arc::new(PromptBufferParser::default()));
        initial.text_mut().replace_range(0..0, source);
        for (at, text) in [
            (2, "A\nB"),
            (5, "P\nQ"),
            (6, "C"),
            (6, "G\nH"),
            (12, "S"),
            (13, "M\nN"),
            (14, "R\nT"),
            (source.len(), "D\nE"),
        ] {
            initial.add_source_mark(
                ns,
                SourceMark::Text {
                    at,
                    text: text.into(),
                    hl: intern("GhostText"),
                },
            );
        }
        initial.add_source_mark(
            ns,
            SourceMark::Style {
                range: 3..9,
                hl: intern("SmeltDiffDeleteInlineBg"),
            },
        );
        initial.ensure_rendered_at(20);
        for byte in 0..=source.len() {
            for replacement in ["", "x", "\n"] {
                let mut buf = initial.clone();
                buf.text_mut()
                    .replace_range(byte..(byte + 1).min(source.len()), replacement);
                buf.ensure_rendered_at(20);
                assert_matches_full_projection(&buf, 20);
            }
        }
    }

    struct TestParser;
    impl BufferParser for TestParser {
        fn parse(&self, buf: &mut Buffer, _source: &str, _width: u16) {
            buf.set_all_lines(vec!["hello @ref".into()]);
            buf.add_highlight(0, 6, 10, smelt_term::Style::default());
        }
    }

    #[test]
    fn parser_can_add_highlight() {
        let parser: Arc<dyn BufferParser> = Arc::new(TestParser);
        let mut buf = make_buf_with_parser(parser);
        buf.set_source("x".into());
        buf.ensure_rendered_at(80);
        let hls = buf.highlights_at(0);
        assert_eq!(hls.len(), 1);
        assert_eq!(hls[0].col_start, 6);
        assert_eq!(hls[0].col_end, 10);
    }

    #[test]
    fn parser_gives_each_attachment_label_one_cursor_span() {
        use smelt_buffer::ATTACHMENT_MARKER;
        let parser = Arc::new(PromptBufferParser::default());
        let mut buf = make_buf_with_parser(parser);
        buf.text_mut().install(
            format!("hello {ATTACHMENT_MARKER}{ATTACHMENT_MARKER} end"),
            vec![
                Attachment::image("img.png".into(), "data:a".into()),
                Attachment::image("b.png".into(), "data:b".into()),
            ],
        );
        buf.ensure_rendered_at(80);

        let cursor_hl = Some(intern("SmeltAttachmentCursor"));
        let spans: Vec<_> = buf
            .highlights_at(0)
            .iter()
            .map(|h| (h.col_start, h.col_end, h.meta.cursor_hl))
            .collect();
        // "hello " then "[img.png]" (9 cells) and "[b.png]" (7 cells).
        assert_eq!(spans, [(6, 15, cursor_hl), (15, 22, cursor_hl)]);
    }

    #[test]
    fn manual_highlight_roundtrips() {
        let mut buf = Buffer::new(
            smelt_buffer::buffer::BufId(0),
            smelt_buffer::buffer::BufCreateOpts::default(),
        );
        buf.set_all_lines(vec!["hello @ref".into()]);
        buf.add_highlight(0, 6, 10, smelt_term::Style::default());
        let hls = buf.highlights_at(0);
        assert_eq!(hls.len(), 1);
        assert_eq!(hls[0].col_start, 6);
        assert_eq!(hls[0].col_end, 10);
    }
}
