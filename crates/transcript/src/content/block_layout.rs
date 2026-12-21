//! Composable width-independent layout trees returned by Lua display callbacks.
//!
//! Lua builds declarative `BlockLayout` trees. The TUI compiles transient leaves
//! such as source diffs into serializable `LayoutIr` before caching/rendering.
//! Width and theme are intentionally absent from these types.

use crate::content::highlight::{DiffIr, InlineSyntaxSpan, RetainedFileViewCache};
use crate::transcript_content::{ContentId, TranscriptContent};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const DEFAULT_TOOL_BLOCK_ROWS: u16 = 20;

/// Inline-diff render directive. The worker calls `print_inline_diff` directly,
/// so width / indent / bg-fill / wrap math all live in one render path with no
/// scratch-buffer seam.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffSpec {
    pub old: String,
    pub new: String,
    pub path: String,
    pub anchor: String,
    pub lang: Option<String>,
    #[serde(default)]
    pub full_file: bool,
    #[serde(default)]
    pub base: String,
}

/// File-view render directive (all-Context diff IR). Used by `write_file` and
/// notebook insert mode - same renderer as `Diff`, single line-number column.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileViewSpec {
    pub content: String,
    pub path: String,
    pub lang: Option<String>,
}

/// Plain text layout leaf. Wrapping is computed at measurement/render time.
/// An empty `style` renders the text dimmed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TextSpec {
    pub content: String,
    pub style: protocol::SpanStyle,
    pub ansi: bool,
}

/// Clone-cheap syntax ranges compiled into display IR. Source spans are stored in
/// line order, with one shared highlighted range slice per source span.
#[derive(Clone, Debug, Default)]
pub struct RetainedInlineSyntax {
    source_spans: Arc<[Arc<[InlineSyntaxSpan]>]>,
    line_offsets: Arc<[usize]>,
}

impl RetainedInlineSyntax {
    pub fn new(source_spans: Vec<Arc<[InlineSyntaxSpan]>>, line_offsets: Vec<usize>) -> Self {
        debug_assert_eq!(line_offsets.first().copied(), Some(0));
        debug_assert!(line_offsets.windows(2).all(|range| range[0] <= range[1]));
        debug_assert!(line_offsets
            .last()
            .is_some_and(|offset| *offset == source_spans.len()));
        Self {
            source_spans: source_spans.into(),
            line_offsets: line_offsets.into(),
        }
    }

    pub fn spans(&self, line: usize, source_span: usize) -> Option<&[InlineSyntaxSpan]> {
        let start = *self.line_offsets.get(line)?;
        let end = *self.line_offsets.get(line.saturating_add(1))?;
        let index = start.checked_add(source_span)?;
        (index < end)
            .then(|| self.source_spans.get(index))
            .flatten()
            .map(AsRef::as_ref)
    }

    fn retained_bytes(&self) -> usize {
        self.source_spans
            .len()
            .saturating_mul(std::mem::size_of::<Arc<[InlineSyntaxSpan]>>())
            .saturating_add(
                self.line_offsets
                    .len()
                    .saturating_mul(std::mem::size_of::<usize>()),
            )
            .saturating_add(
                self.source_spans
                    .iter()
                    .map(|spans| {
                        spans
                            .len()
                            .saturating_mul(std::mem::size_of::<InlineSyntaxSpan>())
                    })
                    .sum::<usize>(),
            )
    }
}

/// Styled inline text leaf. Each line is wrapped at measurement/render time,
/// preserving span-level syntax, theme, and selectability metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunsSpec {
    pub lines: protocol::StyledLines,
    /// Base style under every span; span styles stack on top.
    pub style: protocol::SpanStyle,
    #[serde(default)]
    pub continuation_indent: u16,
    /// Most rows to show. When the text needs more, the last row shown ends
    /// with an ellipsis.
    #[serde(default)]
    pub max_rows: Option<u16>,
    /// Spans after the text that a `max_rows` cut never hides: they follow
    /// the ellipsis on the last row shown.
    #[serde(default)]
    pub tail: Vec<protocol::StyledSpan>,
    /// Spans after the tail. When a `max_rows` cut leaves too little room,
    /// the text and the note each keep at least half of it and end with an
    /// ellipsis.
    #[serde(default)]
    pub note: Vec<protocol::StyledSpan>,
    /// Theme-specific syntax ranges retained only in compiled display IR.
    #[serde(skip)]
    pub syntax_highlights: RetainedInlineSyntax,
}

/// One preformatted styled line. Unlike [`RunsSpec`], this leaf does not wrap.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LineSpec {
    pub spans: Vec<protocol::StyledSpan>,
    /// Base style under every span; span styles stack on top.
    pub style: protocol::SpanStyle,
    /// Theme-specific syntax ranges retained only in compiled display IR.
    #[serde(skip)]
    pub syntax_highlights: RetainedInlineSyntax,
}

/// Markdown text leaf. `inline` preserves the historical thinking renderer's
/// line-by-line inline-markdown behavior; otherwise the full markdown block
/// parser is used.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarkdownSpec {
    pub content: String,
    pub dim: bool,
    pub italic: bool,
    pub inline: bool,
}

/// Rendering policy for an opaque transcript content reference.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ContentRenderSpec {
    Text {
        style: protocol::SpanStyle,
        ansi: bool,
    },
    Markdown {
        dim: bool,
        italic: bool,
        inline: bool,
    },
    Code {
        lang: String,
        #[serde(skip)]
        cache: RetainedFileViewCache,
    },
    File {
        path: String,
        lang: Option<String>,
        #[serde(skip)]
        cache: RetainedFileViewCache,
    },
}

/// Payload-independent leaf resolved by Rust through the transcript content store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentSpec {
    pub id: ContentId,
    pub render: ContentRenderSpec,
}

/// Retained diff directive whose source payloads stay behind opaque transcript content IDs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentDiffSpec {
    pub old_id: ContentId,
    pub new_id: ContentId,
    pub anchor_id: Option<ContentId>,
    pub path: String,
    pub lang: Option<String>,
    pub full_file: bool,
}

/// Resolved shared content retained by display IR. Cloning this leaf clones only the handle.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetainedContentSpec {
    pub content: TranscriptContent,
    pub render: ContentRenderSpec,
}

/// Syntax-highlighted code leaf.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodeSpec {
    pub content: String,
    pub lang: String,
}

/// Width-dependent horizontal separator leaf.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeparatorSpec {
    pub label: Vec<protocol::StyledSpan>,
    /// Style of the line fill and the label.
    pub style: protocol::SpanStyle,
    #[serde(default)]
    pub selectable: bool,
}

/// Image directive whose display snapshot stays behind an opaque transcript
/// content ID. `label` is shown when images are off or the snapshot is
/// unreadable; `source` is what copying the image yields.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageSpec {
    pub id: ContentId,
    pub label: String,
    pub source: String,
    pub max_rows: Option<u16>,
}

/// Width-dependent image leaf holding the base64 display snapshot. The
/// renderer fits it to the available columns and `max_rows` at layout time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetainedImageSpec {
    pub content: TranscriptContent,
    pub label: String,
    pub source: String,
    pub max_rows: Option<u16>,
}

/// Full-width background panel wrapper. The panel fill takes the background
/// of `style.bg`, else of `style.hl_group`, else of `Normal`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PanelSpec {
    pub style: protocol::SpanStyle,
    pub padding: u16,
}

/// Serializable source-view render directive.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SourceViewIr {
    Diff(DiffIr),
}

/// Width-independent leaf stored in display IR.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LayoutLeaf {
    Text(TextSpec),
    Content(RetainedContentSpec),
    Runs(RunsSpec),
    Line(LineSpec),
    Markdown(MarkdownSpec),
    Code(CodeSpec),
    Separator(SeparatorSpec),
    SourceView(SourceViewIr),
    Image(RetainedImageSpec),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupChildPart {
    Full,
    ToolHeader,
}

/// Width-independent leaf returned by Lua before transient source directives are
/// compiled into serializable display IR.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LuaLeaf {
    Text(TextSpec),
    Content(ContentSpec),
    ContentDiff(ContentDiffSpec),
    GroupChildren(GroupChildPart),

    Runs(RunsSpec),
    Line(LineSpec),
    Markdown(MarkdownSpec),
    Code(CodeSpec),
    Separator(SeparatorSpec),
    Diff(DiffSpec),
    FileView(FileViewSpec),
    Image(ImageSpec),
}

pub type IrLeaf = LayoutLeaf;
pub type LayoutIr = BlockLayout<LayoutLeaf>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapKeep {
    Head { marker: Option<CapMarker> },
    Tail { marker: Option<CapMarker> },
    HeadTail { head: u16, marker: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapMarker {
    Above,
    Below,
}

impl CapKeep {
    pub fn has_marker(self) -> bool {
        match self {
            CapKeep::Head { marker } | CapKeep::Tail { marker } => marker.is_some(),
            CapKeep::HeadTail { marker, .. } => marker,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapSpec {
    pub rows: u16,
    pub keep: CapKeep,
    pub total_rows: Option<u64>,
}

impl CapSpec {
    /// Most child rows shown in full. An edge marker takes a row itself, so
    /// a head or tail cap with one shows one extra row rather than a marker
    /// that hides it. A `head_tail` cap instead drops a blank omitted row.
    pub fn untruncated_rows(&self) -> usize {
        let edge_marker = matches!(
            self.keep,
            CapKeep::Head { marker: Some(_) } | CapKeep::Tail { marker: Some(_) }
        );
        usize::from(self.rows) + usize::from(edge_marker)
    }

    /// Rows kept of a child with `child_rows` rows, and whether any are cut.
    pub fn kept_rows(&self, child_rows: usize) -> (usize, bool) {
        if child_rows > self.untruncated_rows() {
            (usize::from(self.rows), true)
        } else {
            (child_rows, false)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GutterSpec {
    pub text: String,
    #[serde(default)]
    pub styled: bool,
}

/// Declarative request to recompute the containing top-level render node.
/// Compilation strips this wrapper from display IR and records its schedule as
/// cache metadata, so it never changes measurement, rendering, or selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshSpec {
    pub after_ms: u64,
}

/// Leading row chrome applied after capping/wrapping. This is the general form
/// of transcript row prefixes; [`GutterSpec`] is the fixed-text shorthand used
/// by older renderers. The first rendered row receives `first`; every later row
/// receives `rest`. Prefix spans keep their own selectability so callers can
/// choose between copyable labels and pure chrome.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RowPrefixSpec {
    pub first: Vec<protocol::StyledSpan>,
    pub rest: Vec<protocol::StyledSpan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Constraint {
    /// Fixed width in display columns.
    Length(u16),
    /// Shrink to the child's renderer-defined intrinsic width, capped by the parent.
    /// Intrinsic width means the unwrapped content width when it is cheap to measure;
    /// renderers that are inherently width-dependent may use a conservative fallback.
    Fit,
    /// Fill the remaining width proportionally to the weight.
    Fill(u16),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HboxItem<L = LuaLeaf> {
    pub constraint: Constraint,
    pub layout: BlockLayout<L>,
    /// Owns row-level copy and source metadata for the composed row. Lua hboxes
    /// default this to the first item and reject multiple owners.
    #[serde(default)]
    pub copy_owner: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum BlockLayout<L = LuaLeaf> {
    Empty,
    Leaf(L),
    Vbox(Vec<BlockLayout<L>>),
    Hbox(Vec<HboxItem<L>>),
    Gutter {
        child: Box<BlockLayout<L>>,
        spec: GutterSpec,
    },
    RowPrefix {
        child: Box<BlockLayout<L>>,
        spec: RowPrefixSpec,
    },
    Panel {
        child: Box<BlockLayout<L>>,
        spec: PanelSpec,
    },
    Style {
        child: Box<BlockLayout<L>>,
        spec: protocol::SpanStyle,
    },
    Cap {
        child: Box<BlockLayout<L>>,
        spec: CapSpec,
    },
    Refresh {
        child: Box<BlockLayout<L>>,
        spec: RefreshSpec,
    },
}

impl SourceViewIr {
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(match self {
            Self::Diff(diff) => diff
                .retained_bytes()
                .saturating_sub(std::mem::size_of_val(diff)),
        })
    }
}

impl BlockLayout<LayoutLeaf> {
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(layout_dynamic_bytes(self))
    }
}

fn layout_dynamic_bytes(layout: &LayoutIr) -> usize {
    match layout {
        BlockLayout::Empty => 0,
        BlockLayout::Leaf(leaf) => leaf_dynamic_bytes(leaf),
        BlockLayout::Vbox(items) => items
            .capacity()
            .saturating_mul(std::mem::size_of::<LayoutIr>())
            .saturating_add(items.iter().map(layout_dynamic_bytes).sum()),
        BlockLayout::Hbox(items) => items
            .capacity()
            .saturating_mul(std::mem::size_of::<HboxItem<LayoutLeaf>>())
            .saturating_add(
                items
                    .iter()
                    .map(|item| layout_dynamic_bytes(&item.layout))
                    .sum(),
            ),
        BlockLayout::Gutter { child, spec } => {
            boxed_layout_bytes(child).saturating_add(spec.text.capacity())
        }
        BlockLayout::RowPrefix { child, spec } => boxed_layout_bytes(child)
            .saturating_add(styled_spans_bytes(&spec.first, spec.first.capacity()))
            .saturating_add(styled_spans_bytes(&spec.rest, spec.rest.capacity())),
        BlockLayout::Panel { child, spec } => {
            boxed_layout_bytes(child).saturating_add(spec.style.dynamic_retained_bytes())
        }
        BlockLayout::Style { child, spec } => {
            boxed_layout_bytes(child).saturating_add(spec.dynamic_retained_bytes())
        }
        BlockLayout::Cap { child, .. } | BlockLayout::Refresh { child, .. } => {
            boxed_layout_bytes(child)
        }
    }
}

fn boxed_layout_bytes(child: &LayoutIr) -> usize {
    std::mem::size_of::<LayoutIr>().saturating_add(layout_dynamic_bytes(child))
}

fn leaf_dynamic_bytes(leaf: &LayoutLeaf) -> usize {
    match leaf {
        LayoutLeaf::Text(spec) => spec
            .content
            .capacity()
            .saturating_add(spec.style.dynamic_retained_bytes()),
        LayoutLeaf::Content(spec) => match &spec.render {
            ContentRenderSpec::Text { style, .. } => style.dynamic_retained_bytes(),
            ContentRenderSpec::Markdown { .. } => 0,
            ContentRenderSpec::Code { lang, cache } => {
                lang.capacity().saturating_add(cache.retained_bytes())
            }
            ContentRenderSpec::File { path, lang, cache } => path
                .capacity()
                .saturating_add(optional_string_bytes(lang))
                .saturating_add(cache.retained_bytes()),
        },
        LayoutLeaf::Runs(spec) => styled_lines_bytes(&spec.lines)
            .saturating_add(styled_spans_bytes(&spec.tail, spec.tail.capacity()))
            .saturating_add(styled_spans_bytes(&spec.note, spec.note.capacity()))
            .saturating_add(spec.style.dynamic_retained_bytes())
            .saturating_add(spec.syntax_highlights.retained_bytes()),
        LayoutLeaf::Line(spec) => styled_spans_bytes(&spec.spans, spec.spans.capacity())
            .saturating_add(spec.style.dynamic_retained_bytes())
            .saturating_add(spec.syntax_highlights.retained_bytes()),
        LayoutLeaf::Markdown(spec) => spec.content.capacity(),
        LayoutLeaf::Code(spec) => spec.content.capacity().saturating_add(spec.lang.capacity()),
        LayoutLeaf::Separator(spec) => styled_spans_bytes(&spec.label, spec.label.capacity())
            .saturating_add(spec.style.dynamic_retained_bytes()),
        LayoutLeaf::Image(spec) => spec.label.capacity().saturating_add(spec.source.capacity()),
        LayoutLeaf::SourceView(source_view) => source_view
            .retained_bytes()
            .saturating_sub(std::mem::size_of_val(source_view)),
    }
}

fn styled_lines_bytes(lines: &protocol::StyledLines) -> usize {
    lines
        .0
        .capacity()
        .saturating_mul(std::mem::size_of::<Vec<protocol::StyledSpan>>())
        .saturating_add(
            lines
                .0
                .iter()
                .map(|line| styled_spans_bytes(line, line.capacity()))
                .sum(),
        )
}

fn styled_spans_bytes(spans: &[protocol::StyledSpan], capacity: usize) -> usize {
    capacity
        .saturating_mul(std::mem::size_of::<protocol::StyledSpan>())
        .saturating_add(
            spans
                .iter()
                .map(protocol::StyledSpan::dynamic_retained_bytes)
                .sum(),
        )
}

fn optional_string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::capacity)
}

pub type LayoutNode<L = LuaLeaf> = BlockLayout<L>;

impl<L> BlockLayout<L> {
    /// Leaf payloads in depth-first order; the composer walks leaves in this order.
    pub fn leaves(&self) -> Vec<&L> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a L>) {
        match self {
            BlockLayout::Empty => {}
            BlockLayout::Leaf(l) => out.push(l),
            BlockLayout::Vbox(items) => {
                for child in items {
                    child.collect_leaves(out);
                }
            }
            BlockLayout::Hbox(items) => {
                for item in items {
                    item.layout.collect_leaves(out);
                }
            }
            BlockLayout::Gutter { child, .. }
            | BlockLayout::RowPrefix { child, .. }
            | BlockLayout::Panel { child, .. }
            | BlockLayout::Style { child, .. }
            | BlockLayout::Cap { child, .. }
            | BlockLayout::Refresh { child, .. } => {
                child.collect_leaves(out);
            }
        }
    }
}

/// Allocate column widths from raw constraints (the leaf type is irrelevant). Returns
/// one width per constraint, summing to at most `total`. `Length` is consumed first,
/// then `Fit` takes the provided intrinsic width, and remaining width is split among
/// `Fill` columns by weight; rounding excess lands on the last fill column.
pub fn solve_hbox_widths_from_constraints(constraints: &[Constraint], total: u16) -> Vec<u16> {
    let fit_widths = vec![0u16; constraints.len()];
    solve_hbox_widths_with_fit(constraints, &fit_widths, total)
}

pub fn solve_hbox_widths_with_fit(
    constraints: &[Constraint],
    fit_widths: &[u16],
    total: u16,
) -> Vec<u16> {
    let mut widths = vec![0u16; constraints.len()];
    let mut used: u16 = 0;
    let mut total_fill: u32 = 0;
    let mut last_fill: Option<usize> = None;

    for (i, c) in constraints.iter().enumerate() {
        if let Constraint::Length(n) = *c {
            let take = n.min(total.saturating_sub(used));
            widths[i] = take;
            used = used.saturating_add(take);
        }
    }

    for (i, c) in constraints.iter().enumerate() {
        match *c {
            Constraint::Fit => {
                let want = fit_widths.get(i).copied().unwrap_or(0);
                let take = want.min(total.saturating_sub(used));
                widths[i] = take;
                used = used.saturating_add(take);
            }
            Constraint::Fill(w) => {
                total_fill += w as u32;
                last_fill = Some(i);
            }
            Constraint::Length(_) => {}
        }
    }

    let remaining = total.saturating_sub(used) as u32;
    if total_fill > 0 && remaining > 0 {
        let mut allocated: u32 = 0;
        for (i, c) in constraints.iter().enumerate() {
            if let Constraint::Fill(w) = *c {
                let share = remaining * (w as u32) / total_fill;
                widths[i] = share as u16;
                allocated += share;
            }
        }
        if let Some(last) = last_fill {
            let leftover = remaining.saturating_sub(allocated) as u16;
            widths[last] = widths[last].saturating_add(leftover);
        }
    }
    widths
}

/// Convenience wrapper: extract constraints and dispatch to `_from_constraints`.
pub fn solve_hbox_widths<L>(items: &[HboxItem<L>], total: u16) -> Vec<u16> {
    let constraints: Vec<Constraint> = items.iter().map(|i| i.constraint).collect();
    solve_hbox_widths_from_constraints(&constraints, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(n: u64) -> BlockLayout<u64> {
        BlockLayout::Leaf(n)
    }

    #[test]
    fn leaves_walks_nested_layout_depth_first() {
        let layout = BlockLayout::Vbox(vec![
            leaf(1),
            BlockLayout::Hbox(vec![
                HboxItem {
                    constraint: Constraint::Length(5),
                    layout: leaf(2),
                    copy_owner: true,
                },
                HboxItem {
                    constraint: Constraint::Fill(1),
                    layout: BlockLayout::Vbox(vec![leaf(3), leaf(4)]),
                    copy_owner: false,
                },
            ]),
            leaf(5),
        ]);
        let ids: Vec<u64> = layout.leaves().into_iter().copied().collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn solve_hbox_widths_allocates_length_fit_then_weighted_fill() {
        use Constraint::{Fill, Fit, Length};
        type Case = (&'static [Constraint], &'static [u16], u16, &'static [u16]);
        let cases: [Case; 10] = [
            (&[Length(10), Length(5)], &[0, 0], 30, &[10, 5]),
            (&[Length(20)], &[0], 15, &[15]),
            (&[Fit, Length(8), Fill(1)], &[12, 0, 0], 40, &[12, 8, 20]),
            (&[Length(8), Fit], &[0, 20], 15, &[8, 7]),
            (&[Fit, Fill(1)], &[20, 0], 10, &[10, 0]),
            (&[Fill(1), Fill(3)], &[0, 0], 40, &[10, 30]),
            (&[Fill(1), Fill(1), Fill(1)], &[0; 3], 100, &[33, 33, 34]),
            (&[Length(10), Fill(1), Fill(1)], &[0; 3], 50, &[10, 20, 20]),
            (&[Length(20), Fill(1)], &[0, 0], 20, &[20, 0]),
            (&[], &[], 80, &[]),
        ];
        for (constraints, fits, total, expected) in cases {
            assert_eq!(
                solve_hbox_widths_with_fit(constraints, fits, total),
                expected,
                "{constraints:?} in {total}"
            );
        }
    }
}
