//! Indexed, read-only row sources. Windows retain only a viewport-sized projection.

use std::ops::Range;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;

use crate::buffer::{Buffer, LineDecoration, SourceLine, Span};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentSnapshot {
    pub generation: u64,
    pub total_rows: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DocumentRow {
    pub text: String,
    pub spans: Vec<Span>,
    pub decoration: LineDecoration,
}

/// Foreground spans for editable text, in logical row order. The buffer
/// remains the only source of display text, cursor positions and undo history.
pub trait BufferSyntax: Send + Sync {
    fn spans(
        &self,
        buf: &Buffer,
        rows: Range<usize>,
        theme: &crate::theme::Theme,
        deadline: Instant,
    ) -> Vec<Vec<Span>>;
    fn is_pending(&self) -> bool;
}

/// Identity of one live viewport subscription, independent of document identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewId(u64);

impl ViewId {
    pub fn allocate() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Window-owned presentation inputs. Text access does not change these inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentViewport {
    pub rows: Range<u64>,
    pub width: u16,
    pub cursor: Option<u64>,
}

/// Random-access data behind virtual read-only windows. Row production must be
/// bounded by the requested range, not document size. Generation changes
/// invalidate retained projections. Copying and searching call `rows` and must
/// not replace visible enrichment demand or mutate another window's state.
pub trait RowSource: Send + Sync {
    fn snapshot(&self) -> DocumentSnapshot;
    fn rows(&self, range: Range<u64>, theme: &crate::theme::Theme) -> Vec<DocumentRow>;
    /// At a fixed generation and theme, `rows` can supply just the exposed
    /// edge of a scrolled viewport without changing the overlapping rows.
    fn independent_rows(&self) -> bool {
        false
    }
    /// Register this view's current demand. Called before materializing its rows,
    /// including when the cursor moves without changing the visible row range.
    fn prepare(&self, _view: ViewId, _viewport: &DocumentViewport) {}
    /// Request only these rows after visible work. No frame waits for them.
    fn warm(&self, _view: ViewId, _rows: Range<u64>) {}
    /// Format rows for this window using its width and owning UI's theme. Like
    /// `rows`, copy/search may call this without changing enrichment demand.
    fn viewport_rows(
        &self,
        viewport: &DocumentViewport,
        theme: &crate::theme::Theme,
    ) -> Vec<DocumentRow> {
        self.rows(viewport.rows.clone(), theme)
    }
    /// Block until the rows this view prepared are enriched, or `deadline`
    /// passes. A frame that reveals new rows waits here briefly, so fast
    /// enrichment paints with the rows instead of one frame after them.
    fn wait_ready(&self, _view: ViewId, _deadline: Instant) {}
    /// Release only this viewport's demand when it detaches or closes.
    fn release(&self, _view: ViewId) {}
    /// Whether visible rows have background enrichment pending. Speculative
    /// prefetching must not keep an otherwise idle UI repainting.
    fn is_pending(&self) -> bool {
        false
    }
    /// Document-wide line-number bounds keep virtual gutters stable while scrolling.
    fn line_number_bounds(&self) -> Option<crate::buffer::SourceLine> {
        None
    }
    /// Lets search skip rendering rows that cannot match. Visits each row of
    /// `rows` with text that contains every match its rendered row has, or
    /// `None` if only rendering tells. Returns `false`, visiting nothing, when
    /// the source has no cheaper text than its rendered rows.
    fn search_text(&self, _rows: Range<u64>, _visit: &mut dyn FnMut(u64, Option<&str>)) -> bool {
        false
    }
    /// The first of `rows`, or the last unless `forward`, whose text comes
    /// later. It reads as blank until then.
    fn unread_row(&self, _rows: Range<u64>, _forward: bool) -> Option<u64> {
        None
    }
    /// Get the text of `rows` for `view` until it is released.
    fn seek_text(&self, _view: ViewId, _rows: Range<u64>) {}
    /// Whether the text that `view` seeks came.
    fn sought_text(&self, _view: ViewId) -> TextStatus {
        TextStatus::Here
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextStatus {
    Here,
    Coming,
    /// It could not be loaded.
    Unavailable,
}

/// Rows whose text something waits for. Dropping it gives up on them.
pub struct TextSeek(RowView);

impl TextSeek {
    pub fn new(source: Arc<dyn RowSource>, rows: Range<u64>) -> Self {
        let view = RowView::new(source);
        view.source.seek_text(view.id, rows);
        Self(view)
    }

    pub fn source(&self) -> &Arc<dyn RowSource> {
        self.0.source()
    }

    pub fn status(&self) -> TextStatus {
        self.0.source.sought_text(self.0.id)
    }
}

impl std::fmt::Debug for TextSeek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TextSeek").field(&self.0.id).finish()
    }
}

/// A window's subscription to shared row storage. Cloning creates an independent
/// subscription; dropping releases only its own demand, not another window's.
pub struct RowView {
    source: Arc<dyn RowSource>,
    id: ViewId,
}

impl RowView {
    pub fn new(source: Arc<dyn RowSource>) -> Self {
        Self {
            source,
            id: ViewId::allocate(),
        }
    }

    pub fn source(&self) -> &Arc<dyn RowSource> {
        &self.source
    }

    pub fn prepare(&self, viewport: &DocumentViewport) {
        self.source.prepare(self.id, viewport);
    }

    pub fn warm(&self, rows: Range<u64>) {
        self.source.warm(self.id, rows);
    }

    pub fn wait_ready(&self, deadline: Instant) {
        self.source.wait_ready(self.id, deadline);
    }

    /// Suspend enrichment while unmounted. The subscription can prepare again
    /// when the same window becomes visible, without replacing its document.
    pub fn clear_demand(&self) {
        self.source.release(self.id);
    }
}

impl Clone for RowView {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.source))
    }
}

impl Drop for RowView {
    fn drop(&mut self) {
        self.source.release(self.id);
    }
}

/// A plain-text document with a compact line-offset index.
pub struct TextDocument {
    text: String,
    lines: Vec<Range<usize>>,
}

impl TextDocument {
    pub fn new(text: String) -> Self {
        let mut offset = 0;
        let lines = text
            .split_inclusive('\n')
            .map(|line| {
                let start = offset;
                offset += line.len();
                start..start + line.strip_suffix('\n').unwrap_or(line).len()
            })
            .collect();
        Self { text, lines }
    }
}

impl RowSource for TextDocument {
    fn snapshot(&self) -> DocumentSnapshot {
        DocumentSnapshot {
            generation: 0,
            total_rows: self.lines.len() as u64,
        }
    }

    fn rows(&self, range: Range<u64>, _theme: &crate::theme::Theme) -> Vec<DocumentRow> {
        let start = range.start.min(self.lines.len() as u64) as usize;
        let end = range.end.min(self.lines.len() as u64) as usize;
        self.lines
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|range| DocumentRow {
                text: crate::text::slice(&self.text, range.clone()).to_string(),
                ..Default::default()
            })
            .collect()
    }
}

/// Reuse the intersection with an equally sized, unchanged projection. Only
/// independent rows can be formatted without the rest of the viewport.
pub fn scrolled_rows(
    source: &dyn RowSource,
    buf: &Buffer,
    previous_top: u64,
    rows: Range<u64>,
    theme: &crate::theme::Theme,
) -> Option<Vec<DocumentRow>> {
    let height = rows.end.checked_sub(rows.start)?;
    if !source.independent_rows()
        || buf.line_count() as u64 != height
        || previous_top.abs_diff(rows.start) >= height
    {
        return None;
    }
    let previous_end = previous_top.saturating_add(height);
    let exposed = if rows.start < previous_top {
        rows.start..previous_top
    } else {
        previous_end..rows.end
    };
    let mut fresh = source.rows(exposed.clone(), theme).into_iter();
    rows.map(|row| {
        if exposed.contains(&row) {
            fresh.next()
        } else {
            buf.rendered_row((row - previous_top) as usize)
        }
    })
    .collect()
}

/// Install already-materialized rows without retaining any offscreen text.
pub fn install_rows(buf: &mut Buffer, rows: Vec<DocumentRow>, line_bounds: Option<SourceLine>) {
    let mut rebuild = buf.begin_rendered_lines_rebuild();
    rebuild.lines.clear();
    rebuild.metadata.source_line_bounds = line_bounds;
    for (index, row) in rows.into_iter().enumerate() {
        rebuild.lines.push(row.text);
        for span in row.spans {
            rebuild.metadata.push_span(index, span);
        }
        rebuild.metadata.push_decoration(index, row.decoration);
    }
    buf.finish_rendered_lines_rebuild(rebuild);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{BufCreateOpts, BufId};

    #[test]
    fn scrolling_independent_rows_formats_only_the_exposed_edge() {
        struct Source;
        impl RowSource for Source {
            fn snapshot(&self) -> DocumentSnapshot {
                DocumentSnapshot {
                    generation: 0,
                    total_rows: 100,
                }
            }
            fn independent_rows(&self) -> bool {
                true
            }
            fn rows(&self, range: Range<u64>, _: &crate::theme::Theme) -> Vec<DocumentRow> {
                assert_eq!(range.end - range.start, 1);
                vec![row(range.start)]
            }
        }
        fn row(i: u64) -> DocumentRow {
            DocumentRow {
                text: format!("line {i}"),
                spans: vec![Span {
                    col_start: 1,
                    col_end: 3,
                    hl: Default::default(),
                    meta: Default::default(),
                    hl_eol: false,
                    on_cursor_row: false,
                }],
                decoration: LineDecoration {
                    source_line: Some(SourceLine::Linear {
                        lineno: i as u32 + 1,
                    }),
                    ..Default::default()
                },
            }
        }
        let theme = crate::theme::Theme::default();
        let mut buf = Buffer::new(BufId(1), BufCreateOpts::default());
        install_rows(&mut buf, (10..14).map(row).collect(), None);
        for (old, top) in [(10, 11), (11, 10)] {
            buf.add_highlight(1, 0, 1, crate::buffer::SpanStyle::new().bold());
            let rows = scrolled_rows(&Source, &buf, old, top..top + 4, &theme).unwrap();
            for (i, result) in rows.iter().enumerate() {
                let expected = row(top + i as u64);
                assert_eq!(result.text, expected.text);
                assert_eq!(result.spans, expected.spans);
                assert_eq!(
                    result.decoration.source_line,
                    expected.decoration.source_line
                );
            }
            install_rows(&mut buf, rows, None);
        }
        assert!(scrolled_rows(&Source, &buf, 10, 14..18, &theme).is_none());
    }

    #[test]
    fn indexed_text_bounds_utf8_and_projection_metadata_reset() {
        let source = TextDocument::new("a\n\n界\nlast".into());
        let theme = crate::theme::Theme::default();
        assert_eq!(source.snapshot().total_rows, 4);
        assert_eq!(
            source
                .rows(2..u64::MAX, &theme)
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["界", "last"]
        );
        assert!(source.rows(u64::MAX..u64::MAX, &theme).is_empty());
        let mut buf = Buffer::new(BufId(1), BufCreateOpts::default());
        let bounds = Some(SourceLine::Diff {
            old: Some(1_000_000),
            new: Some(20),
        });
        install_rows(&mut buf, source.rows(2..3, &theme), bounds);
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.source_line_bounds(), bounds);
        install_rows(&mut buf, source.rows(3..4, &theme), None);
        assert_eq!(buf.lines(), &["last"]);
        assert_eq!(buf.source_line_bounds(), None);
        install_rows(&mut buf, Vec::new(), None);
        assert_eq!(buf.lines(), &[""]);
    }
}
