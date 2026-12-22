//! Buffer - lines + namespaced extmarks.
//!
//! Mirrors `nvim_buf_set_extmark`: a `Buffer` holds text lines plus
//! `Extmark`s grouped into namespaces. Highlights, decorations, and
//! virtual text are all extmarks queried per-line at render time.

use crate::attached::AttachedText;
use crate::attachment::{Attachment, ATTACHMENT_MARKER};
use crate::source_marks::{SourceMark, SourceMarks};
use crate::undo::UndoHistory;
use smelt_style::style::{Color, Style};
use smelt_style::theme::{intern_anonymous_style, HlGroup, Theme};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Buffer handle. IDs below `LUA_BUF_ID_BASE` are Rust-minted; IDs at
/// or above are plugin-minted. Collisions surface as a loud notify.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufId(pub u64);

impl BufId {
    pub fn raw(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for BufId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "buf:{}", self.0)
    }
}

/// Smallest id minted by plugin-side `smelt.buf.new`. Keeps Lua
/// buffers in a disjoint range from Rust's sequential allocator.
pub const LUA_BUF_ID_BASE: u64 = 1 << 32;

/// Parser attached to a `Buffer`. Rebuilds lines, extmarks, and
/// decorations from a source string whenever `(source_tick, width)`
/// changes. `on_attach` fires once at installation for namespace setup.
///
/// Parsers whose source bytes don't map 1:1 to display chars (e.g. the prompt,
/// where attachment markers expand to `[label]`) should write a
/// [`ProjectionMaps`](crate::coords::ProjectionMaps) into the buffer via
/// [`Buffer::set_projection_maps`] inside `parse`. Parsers that don't write
/// maps fall through to identity coord mapping.
pub trait BufferParser: Send + Sync {
    /// Rebuild the buffer's lines / extmarks / decorations from
    /// `source` at the given render `width`.
    fn parse(&self, buf: &mut Buffer, source: &str, width: u16);

    /// Update an existing projection after the source changed only within
    /// `edit`, at an unchanged width. Return false without mutating `buf` to
    /// request a full parse instead.
    fn parse_incremental(
        &self,
        _buf: &mut Buffer,
        _source: &str,
        _width: u16,
        _edit: crate::attached::SourceEdit,
    ) -> bool {
        false
    }

    /// Key for external inputs that affect this source's projection, such as
    /// the theme when rows keep its colors. A changed key forces a full parse,
    /// including when the source itself is unchanged.
    fn dependency_key(&self, _source: &str, _theme: &Theme) -> u64 {
        0
    }

    /// Called once when the parser is installed. Default no-op.
    fn on_attach(&self, _buf: &mut Buffer) {}
}

/// Two outputs from a single yank: the kill-ring text (paste-back fidelity:
/// attachments travel with their markers through `y`/`p`) and the system
/// clipboard text (human-readable: markers expand to `[label]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyOutput {
    pub kill_ring: AttachedText,
    pub clipboard: String,
}

impl CopyOutput {
    /// Both outputs equal `s`, which carries no attachments.
    pub fn same(s: String) -> Self {
        Self {
            kill_ring: AttachedText::plain(s.clone()),
            clipboard: s,
        }
    }

    /// `text` for the kill ring and its labelled form for the clipboard.
    pub fn attached(text: AttachedText) -> Self {
        Self {
            clipboard: text.labelled().into_owned(),
            kill_ring: text,
        }
    }

    /// `true` when both outputs are empty (the only state callers should skip).
    pub fn is_empty(&self) -> bool {
        self.kill_ring.is_empty() && self.clipboard.is_empty()
    }

    /// `(kill_ring, clipboard)`. Useful when both halves need to be moved
    /// into different sinks without intermediate clones.
    pub fn into_parts(self) -> (AttachedText, String) {
        (self.kill_ring, self.clipboard)
    }
}

/// Per-buffer transform from a byte range to a [`CopyOutput`].
///
/// `src` is the resolved base string [`Buffer::copy_range`] picked (`source`
/// when non-empty, else `text()`); `range` is in-bounds, on grapheme boundaries,
/// and addresses bytes in `src`. The buffer is passed alongside so impls can
/// read sidecar state (attachments, decorations).
pub trait BufferCopy: Send + Sync {
    fn copy(&self, buf: &Buffer, src: &str, range: std::ops::Range<usize>) -> CopyOutput;
}

/// Process-global namespace id. Stable for the process lifetime;
/// the same name always yields the same id across every `Buffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NsId(pub u32);

fn namespace_registry() -> &'static std::sync::RwLock<NamespaceRegistry> {
    use std::sync::{OnceLock, RwLock};
    static REG: OnceLock<RwLock<NamespaceRegistry>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(NamespaceRegistry::default()))
}

/// Idempotent name → id minter. Same `name` always returns the same id.
pub fn create_namespace(name: &str) -> NsId {
    let reg = namespace_registry();
    if let Some(id) = reg.read().unwrap().name_to_id.get(name).copied() {
        return id;
    }
    let mut w = reg.write().unwrap();
    if let Some(id) = w.name_to_id.get(name).copied() {
        return id;
    }
    let id = NsId(w.name_to_id.len() as u32);
    w.name_to_id.insert(name.to_string(), id);
    id
}

/// Reset the process-global namespace interner. Intended for
/// deterministic-simulation tests and fuzz harnesses that reuse one
/// process across scenarios; in production this map grows monotonically
/// and is never reset.
pub fn reset_namespaces_for_test() {
    namespace_registry().write().unwrap().name_to_id.clear();
}

/// Current number of interned namespace ids. Used by leak invariants to
/// confirm that scenario teardown returns the registry to its baseline.
pub fn namespace_count() -> usize {
    namespace_registry().read().unwrap().name_to_id.len()
}

#[derive(Default)]
struct NamespaceRegistry {
    name_to_id: HashMap<String, NsId>,
}

/// Identifier returned by `Buffer::set_extmark`. Unique within its namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtmarkId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpanAction {
    OpenUrl(String),
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        col: Option<u32>,
    },
    /// View the image behind a label of a user message, by the label's index.
    ViewImage(usize),
}

/// One selectable object occurrence. Repeated uses of the same raster have
/// distinct identities, so adjacent equations never coalesce into one object.
#[derive(Debug, PartialEq, Eq)]
pub struct AtomicObject {
    id: u64,
    pub image: Arc<smelt_style::image::RasterImage>,
}

impl AtomicObject {
    pub fn new(image: Arc<smelt_style::image::RasterImage>) -> Arc<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            image,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtomicSpan {
    pub object: Arc<AtomicObject>,
    /// Row within this object, independent of viewport clipping.
    pub row: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanMeta {
    pub selectable: bool,
    pub copy_as: Option<String>,
    pub action: Option<SpanAction>,
    pub atomic: Option<AtomicSpan>,
    /// When the window cursor rests on any cell of this span, the whole span
    /// stands in for the caret: this group layers over the span's own style.
    pub cursor_hl: Option<HlGroup>,
}

impl Default for SpanMeta {
    fn default() -> Self {
        Self {
            selectable: true,
            copy_as: None,
            action: None,
            atomic: None,
            cursor_hl: None,
        }
    }
}

impl SpanMeta {
    pub fn unselectable() -> Self {
        Self {
            selectable: false,
            ..Default::default()
        }
    }

    pub fn copy_as(copy_as: impl Into<String>) -> Self {
        Self {
            copy_as: Some(copy_as.into()),
            ..Default::default()
        }
    }

    pub fn action(action: SpanAction) -> Self {
        Self {
            action: Some(action),
            ..Default::default()
        }
    }

    pub fn cursor_hl(hl: HlGroup) -> Self {
        Self {
            cursor_hl: Some(hl),
            ..Default::default()
        }
    }
}

/// Digit columns reserved for a source line number, excluding surrounding spacing.
/// A four-digit minimum keeps ordinary source files aligned across views.
pub fn line_number_digits(max_line: usize) -> usize {
    (max_line.checked_ilog10().unwrap_or(0) as usize + 1).max(4)
}

/// Per-row mapping back to a source line number rendered by a gutter provider.
/// Rows without a mapping do not display a line number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceLine {
    /// 1-based file line number. Use for plain code buffers and the post-edit side
    /// of a diff where every row corresponds to a real file line.
    Linear { lineno: u32 },
    /// Both old and new line numbers. Either side is `None` when the row exists only
    /// on the other (added: `old=None`; removed: `new=None`).
    Diff { old: Option<u32>, new: Option<u32> },
    /// Header / hunk-separator / blank divider rows that aren't line-numbered.
    Synthetic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineCursorPolicy {
    #[default]
    SnapPastChrome,
    PreserveRequested,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LineDecoration {
    /// A dim horizontal rule across the window, independent of horizontal pan.
    pub horizontal_rule: bool,
    /// Background across the entire window row, including gutters and padding.
    pub window_bg: Option<Color>,
    /// Background fill across the content region, excluding gutters and padding.
    /// Set via `Buffer::set_decoration` for buffers that aren't built through
    /// `LineBuilder` (e.g. the cmdline status bar). Transcript content blocks
    /// pad with inline styled spaces via `LineBuilder::pad_row_to_layout_width`
    /// instead, so the bg, content, and chrome cells share one mechanism.
    pub fill_bg: Option<Color>,
    pub soft_wrapped: bool,
    /// Rows with this bit opt into chrome-delimited region selection. A
    /// double-click can select the selectable run between neighboring
    /// non-selectable spans. Renderers use this for structured rows such as
    /// Markdown table data rows without making the window inspect glyphs.
    pub cell_selectable: bool,
    /// Rows with this bit opt into contiguous block selection. A triple-click
    /// expands through adjacent rows with the same bit. This is generic row
    /// metadata for preformatted structures, not transcript-specific behavior.
    pub block_selectable: bool,
    /// Rows of a fenced code block, including the continuation rows of wrapped
    /// lines. Vim's `ic` and `ac` select the contiguous run of these rows.
    pub code_block: bool,
    /// A marker row that stands in for rows a cap left out, such as
    /// "… 12 lines omitted …". Text on either side of it is not contiguous.
    pub elision: bool,
    /// When `true`, copy treats this row as part of the previous row's copy
    /// group: the `source_text` on the group's first row stands for the whole
    /// group once all of it is selected. Unlike `soft_wrapped`, the row keeps
    /// its own line when the group is copied in part, so table rows stay rows.
    /// See [`crate::copy`].
    pub copy_continuation: bool,
    /// Omit this decorative row and its separator if the composed row has no
    /// selectable cells or source text. Copyable content from siblings wins.
    pub copy_excluded: bool,
    pub source_text: Option<String>,
    /// Copy the entire source block whenever any selectable part of this row is selected.
    /// Shared across rendered rows of one atomic block.
    pub atomic_source_text: Option<Arc<str>>,
    /// Alternate row source used when a selection spans outside a structured
    /// copy group. Code blocks use this to preserve fenced markdown for full
    /// transcript copies while keeping contained copies fence-free.
    pub external_source_text: Option<String>,
    /// Logical line mapping for this row. `None` = fall back to `row + 1`.
    pub source_line: Option<SourceLine>,
    /// `true` when the row's content was already laid out at the producer's
    /// chosen width (parser output, markdown tables, diff hunks). The host
    /// window's `WrappedLayout` skips wrapping these rows so the producer's
    /// layout is preserved verbatim.
    pub pre_formatted: bool,
    /// How cursor column resolution treats this rendered row. Prompt ghost text
    /// preserves the source-mapped column instead of snapping across its
    /// unselectable placeholder cells.
    pub cursor_policy: LineCursorPolicy,
}

pub type SpanStyle = Style;

/// Materialized highlight span for one line, returned by `Buffer::highlights_at`.
/// Carries an interned [`HlGroup`] id; the theme resolves it at paint time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub col_start: u16,
    pub col_end: u16,
    pub hl: HlGroup,
    pub meta: SpanMeta,
    /// When true, background extends past `col_end` to the right edge of the row.
    pub hl_eol: bool,
    /// When true, the renderer applies this span only on the window's cursor row.
    /// Use for selection-aware decoration (e.g. accent fg on the selected option in a list).
    pub on_cursor_row: bool,
}

/// Contiguous renderer-owned metadata for a batch of display rows.
///
/// Unlike generic extmarks, this representation retains flat vectors and can
/// be cleared and refilled without allocating one tree node per span or row.
/// Rows are pushed in order, so each row's highlights are one slice.
#[derive(Clone, Debug, Default)]
pub struct RenderedRowMetadata {
    highlights: Vec<Span>,
    /// Index into `highlights` of each row's first span, up to the last row
    /// that has any.
    row_starts: Vec<usize>,
    decorations: Vec<LineDecoration>,
    pub(crate) source_line_bounds: Option<SourceLine>,
}

impl RenderedRowMetadata {
    fn retained_bytes(&self) -> usize {
        vec_bytes(&self.highlights) + vec_bytes(&self.row_starts) + vec_bytes(&self.decorations)
    }

    pub fn push_highlight(
        &mut self,
        row: usize,
        col_start: u16,
        col_end: u16,
        hl: HlGroup,
        meta: SpanMeta,
    ) {
        self.push_span(
            row,
            Span {
                col_start,
                col_end,
                hl,
                meta,
                hl_eol: false,
                on_cursor_row: false,
            },
        );
    }

    pub(crate) fn push_span(&mut self, row: usize, span: Span) {
        debug_assert!(
            row + 1 >= self.row_starts.len(),
            "rendered highlights must be pushed in row order"
        );
        while self.row_starts.len() <= row {
            self.row_starts.push(self.highlights.len());
        }
        self.highlights.push(span);
    }

    /// Range of `row`'s spans in `highlights`.
    fn row_range(&self, row: usize) -> std::ops::Range<usize> {
        let Some(&start) = self.row_starts.get(row) else {
            return 0..0;
        };
        start
            ..self
                .row_starts
                .get(row + 1)
                .copied()
                .unwrap_or(self.highlights.len())
    }

    /// Highlights of `row` in insertion order.
    fn row_highlights(&self, row: usize) -> &[Span] {
        &self.highlights[self.row_range(row)]
    }

    /// Drop the highlights of `rows`, keeping every other row's.
    fn clear_highlight_rows(&mut self, rows: std::ops::Range<usize>) {
        let end_row = rows.end.min(self.row_starts.len());
        if rows.start >= end_row {
            return;
        }
        let start = self.row_starts[rows.start];
        let end = self.row_range(end_row - 1).end;
        self.highlights.drain(start..end);
        for row_start in &mut self.row_starts[rows.start + 1..] {
            *row_start = (*row_start).max(end) - (end - start);
        }
    }

    pub fn push_decoration(&mut self, row: usize, decoration: LineDecoration) {
        debug_assert_eq!(row, self.decorations.len());
        if row == self.decorations.len() {
            self.decorations.push(decoration);
        } else if let Some(target) = self.decorations.get_mut(row) {
            *target = decoration;
        }
    }

    pub fn push_default_decoration(&mut self, row: usize) {
        self.push_decoration(row, LineDecoration::default());
    }

    pub fn highlights_at(&self, row: usize) -> Vec<Span> {
        self.row_highlights(row).to_vec()
    }

    pub fn decoration_at(&self, row: usize) -> Option<&LineDecoration> {
        self.decorations.get(row)
    }

    pub fn decoration_at_mut(&mut self, row: usize) -> Option<&mut LineDecoration> {
        self.decorations.get_mut(row)
    }

    fn clear(&mut self) {
        self.highlights.clear();
        self.row_starts.clear();
        self.decorations.clear();
        self.source_line_bounds = None;
    }
}

/// Text and row metadata temporarily owned while rebuilding a rendered buffer.
#[derive(Default)]
pub struct RenderedBufferRebuild {
    pub lines: Vec<String>,
    pub metadata: RenderedRowMetadata,
}

/// One-line virtual text overlay. Derived from `ExtmarkPayload::VirtText` marks.
#[derive(Clone, Debug)]
pub struct VirtualText {
    pub col: usize,
    pub text: String,
    pub hl_group: Option<String>,
    pub pos: VirtTextPos,
}

/// Per-row visual-mode selection range in content columns (before gutter offset).
/// Empty lines use `col_start = 0, col_end = 1` to paint one virtual cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectionRange {
    pub line: usize,
    pub col_start: u16,
    pub col_end: u16,
}

#[derive(Default)]
pub struct BufCreateOpts {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEdit {
    pub before_tick: u64,
    pub after_tick: u64,
    pub start: usize,
    pub old_end: usize,
    pub old_line_count: usize,
    pub new_end: usize,
}

// ─── Extmark model ─────────────────────────────────────────────────

/// How a Highlight extmark blends with its row's existing background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HlMode {
    /// Replace the existing bg outright (default).
    #[default]
    Replace,
    /// Combine fg/bg attributes over the existing row paint.
    Combine,
    /// Blend (alpha) - currently treated as Combine.
    Blend,
}

/// Placement of virtual text on its line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VirtTextPos {
    /// Append at end of line content.
    #[default]
    Eol,
    /// Overlay at `start_col`, replacing real content cells.
    Overlay,
    /// Right-align at `width - virt_text_width`.
    RightAlign,
}

/// Positional anchor with a payload. Addressable by `(NsId, ExtmarkId)`.
#[derive(Clone, Debug)]
pub struct Extmark {
    pub start_row: usize,
    pub start_col: usize,
    pub end_row: usize,
    pub end_col: usize,
    pub payload: ExtmarkPayload,
    /// Paint priority. Higher paints on top; ties break by ns-id then insertion order.
    pub priority: u32,
    /// Start anchor sticks right of an insertion at its column. Default `true`.
    pub right_gravity: bool,
    /// End anchor sticks right of an insertion at its column. Default `false`.
    pub end_right_gravity: bool,
}

/// Payload carried by an extmark.
#[derive(Clone, Debug)]
pub enum ExtmarkPayload {
    Highlight {
        hl: HlGroup,
        meta: SpanMeta,
        /// Extend highlight to end-of-line even if `end_col` is shorter.
        hl_eol: bool,
        /// How this highlight blends with the row's existing paint.
        hl_mode: HlMode,
        /// Replace each visible cell in the range with this string (single grapheme).
        conceal: Option<String>,
        /// When true, paint only on the window's cursor row. Used for selection-aware
        /// decoration (e.g. accent fg on a list's selected label) without per-event
        /// re-rendering.
        on_cursor_row: bool,
    },
    Decoration(LineDecoration),
    VirtText {
        text: String,
        hl_group: Option<String>,
        pos: VirtTextPos,
    },
}

/// Options for `set_extmark`. `end_row`/`end_col` default to the start position.
#[derive(Clone, Debug)]
pub struct ExtmarkOpts {
    pub end_row: Option<usize>,
    pub end_col: Option<usize>,
    pub payload: ExtmarkPayload,
    pub priority: u32,
    pub right_gravity: bool,
    pub end_right_gravity: bool,
    /// When set, replace this mark id instead of allocating a new one.
    pub id: Option<ExtmarkId>,
}

impl ExtmarkOpts {
    /// Interns `style` as a content-hashed [`HlGroup`]. Prefer
    /// [`Self::highlight_group`] for theme-reactive styles.
    pub fn highlight(end_col: usize, style: SpanStyle, meta: SpanMeta) -> Self {
        Self::highlight_group(end_col, intern_anonymous_style(style), meta)
    }

    pub fn highlight_group(end_col: usize, hl: HlGroup, meta: SpanMeta) -> Self {
        Self {
            end_row: None,
            end_col: Some(end_col),
            payload: ExtmarkPayload::Highlight {
                hl,
                meta,
                hl_eol: false,
                hl_mode: HlMode::Replace,
                conceal: None,
                on_cursor_row: false,
            },
            priority: 0,
            right_gravity: true,
            end_right_gravity: false,
            id: None,
        }
    }

    pub fn decoration(dec: LineDecoration) -> Self {
        Self {
            end_row: None,
            end_col: None,
            payload: ExtmarkPayload::Decoration(dec),
            priority: 0,
            right_gravity: true,
            end_right_gravity: false,
            id: None,
        }
    }

    pub fn virt_text(text: String, hl_group: Option<String>) -> Self {
        Self {
            end_row: None,
            end_col: None,
            payload: ExtmarkPayload::VirtText {
                text,
                hl_group,
                pos: VirtTextPos::Eol,
            },
            priority: 0,
            right_gravity: true,
            end_right_gravity: false,
            id: None,
        }
    }

    /// Set paint priority. Higher paints on top.
    pub fn with_priority(mut self, priority: u32) -> Self {
        self.priority = priority;
        self
    }

    /// Re-target an existing extmark id instead of minting a new one.
    pub fn with_id(mut self, id: ExtmarkId) -> Self {
        self.id = Some(id);
        self
    }

    /// Limit this highlight to the cursor row of whatever window is rendering the buffer.
    /// No-op for non-Highlight payloads.
    pub fn with_on_cursor_row(mut self, on_cursor_row: bool) -> Self {
        if let ExtmarkPayload::Highlight {
            on_cursor_row: ref mut flag,
            ..
        } = &mut self.payload
        {
            *flag = on_cursor_row;
        }
        self
    }

    /// Extend the highlight to end-of-line. No-op for non-Highlight payloads.
    pub fn with_hl_eol(mut self, hl_eol: bool) -> Self {
        if let ExtmarkPayload::Highlight {
            hl_eol: ref mut e, ..
        } = &mut self.payload
        {
            *e = hl_eol;
        }
        self
    }

    /// Set virt_text position. No-op for non-VirtText payloads.
    pub fn with_virt_pos(mut self, pos: VirtTextPos) -> Self {
        if let ExtmarkPayload::VirtText { pos: ref mut p, .. } = &mut self.payload {
            *p = pos;
        }
        self
    }
}

#[derive(Default, Clone)]
struct NamespaceState {
    extmarks: BTreeMap<ExtmarkId, Extmark>,
    /// Secondary index: row → ids on that row. Lets `highlights_at`,
    /// `virtual_text_at`, and `decoration_at` skip the full extmark scan
    /// (was O(N), now O(marks_on_row)). Kept in sync by the helpers below.
    by_row: BTreeMap<usize, Vec<ExtmarkId>>,
    next_id: u32,
}

impl NamespaceState {
    /// Payload strings such as virtual text are not counted.
    fn retained_bytes(&self) -> usize {
        btree_map_bytes::<ExtmarkId, Extmark>(self.extmarks.len())
            + btree_map_bytes::<usize, Vec<ExtmarkId>>(self.by_row.len())
            + self.by_row.values().map(vec_bytes).sum::<usize>()
    }

    fn insert_mark(&mut self, id: ExtmarkId, mark: Extmark) {
        let row = mark.start_row;
        if let Some(prev) = self.extmarks.insert(id, mark) {
            self.row_remove(prev.start_row, id);
        }
        self.by_row.entry(row).or_default().push(id);
    }

    fn remove_mark(&mut self, id: ExtmarkId) -> Option<Extmark> {
        let mark = self.extmarks.remove(&id)?;
        self.row_remove(mark.start_row, id);
        Some(mark)
    }

    fn row_remove(&mut self, row: usize, id: ExtmarkId) {
        if let Some(ids) = self.by_row.get_mut(&row) {
            if let Some(pos) = ids.iter().position(|x| *x == id) {
                ids.swap_remove(pos);
            }
            if ids.is_empty() {
                self.by_row.remove(&row);
            }
        }
    }

    /// Move every mark starting on row `from` or below by `shift` rows.
    fn shift_rows(&mut self, from: usize, shift: isize) {
        for (row, ids) in self.by_row.split_off(&from) {
            for id in &ids {
                if let Some(mark) = self.extmarks.get_mut(id) {
                    mark.start_row = mark.start_row.saturating_add_signed(shift);
                    mark.end_row = mark.end_row.saturating_add_signed(shift);
                }
            }
            self.by_row
                .entry(row.saturating_add_signed(shift))
                .or_default()
                .extend(ids);
        }
    }

    /// Marks on `row` in `(id, mark)` form. Order is row-insertion order;
    /// callers needing `(priority, ns, id)` sorting apply it themselves.
    fn marks_at(&self, row: usize) -> impl Iterator<Item = (ExtmarkId, &Extmark)> + '_ {
        self.by_row.get(&row).into_iter().flat_map(move |ids| {
            ids.iter()
                .filter_map(|id| self.extmarks.get(id).map(|m| (*id, m)))
        })
    }
}

fn vec_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity() * std::mem::size_of::<T>()
}

/// Estimated heap bytes of a `BTreeMap` holding `len` entries. Leaves hold up
/// to 11 entries and splits leave them about half full.
fn btree_map_bytes<K, V>(len: usize) -> usize {
    const LEAF_CAPACITY: usize = 11;
    if len == 0 {
        return 0;
    }
    let leaf = 2 * std::mem::size_of::<usize>()
        + LEAF_CAPACITY * (std::mem::size_of::<K>() + std::mem::size_of::<V>());
    len.div_ceil(LEAF_CAPACITY / 2 + 1) * leaf
}

#[derive(Default, Clone)]
struct ExtmarkStore {
    /// `BTreeMap` so iteration is sorted by `NsId`, matching the priority/ns/id
    /// tiebreak that highlight and virt-text queries assume.
    namespaces: BTreeMap<NsId, NamespaceState>,
}

impl ExtmarkStore {
    fn retained_bytes(&self) -> usize {
        btree_map_bytes::<NsId, NamespaceState>(self.namespaces.len())
            + self
                .namespaces
                .values()
                .map(NamespaceState::retained_bytes)
                .sum::<usize>()
    }

    fn create_namespace(&mut self, name: &str) -> NsId {
        let id = create_namespace(name);
        self.namespaces.entry(id).or_default();
        id
    }

    fn ns_mut(&mut self, ns: NsId) -> &mut NamespaceState {
        self.namespaces.entry(ns).or_default()
    }

    fn ns(&self, ns: NsId) -> Option<&NamespaceState> {
        self.namespaces.get(&ns)
    }

    fn set_extmark(&mut self, ns: NsId, mark: Extmark) -> ExtmarkId {
        let state = self.ns_mut(ns);
        let id = ExtmarkId(state.next_id);
        state.next_id += 1;
        state.insert_mark(id, mark);
        id
    }

    fn replace_extmark(&mut self, ns: NsId, id: ExtmarkId, mark: Extmark) {
        let state = self.ns_mut(ns);
        state.insert_mark(id, mark);
        if id.0 >= state.next_id {
            state.next_id = id.0 + 1;
        }
    }

    fn del_extmark(&mut self, ns: NsId, id: ExtmarkId) -> Option<Extmark> {
        self.namespaces.get_mut(&ns)?.remove_mark(id)
    }

    /// Move every mark on row `from` or below by `shift` rows.
    fn shift_rows(&mut self, from: usize, shift: isize) {
        if shift == 0 {
            return;
        }
        for state in self.namespaces.values_mut() {
            state.shift_rows(from, shift);
        }
    }

    fn clear_namespace(&mut self, ns: NsId, line_start: usize, line_end: usize) {
        let Some(state) = self.namespaces.get_mut(&ns) else {
            return;
        };
        let to_remove: Vec<ExtmarkId> = state
            .extmarks
            .iter()
            .filter(|(_, m)| overlaps_lines(m, line_start, line_end))
            .map(|(id, _)| *id)
            .collect();
        for id in to_remove {
            state.remove_mark(id);
        }
    }
}

fn overlaps_lines(m: &Extmark, line_start: usize, line_end: usize) -> bool {
    let m_end = m.end_row.max(m.start_row);
    m.start_row < line_end && m_end >= line_start
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeLayer {
    Search,
    Selection,
    YankFlash,
}

impl RangeLayer {
    const COUNT: usize = 3;

    pub fn paint_order() -> [Self; Self::COUNT] {
        [Self::Search, Self::Selection, Self::YankFlash]
    }

    pub fn highlight_group(self) -> &'static str {
        match self {
            Self::Search => "Search",
            Self::Selection => "Visual",
            Self::YankFlash => "YankFlash",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Search => 0,
            Self::Selection => 1,
            Self::YankFlash => 2,
        }
    }
}

#[derive(Clone)]
pub struct Buffer {
    pub(crate) id: BufId,
    /// Arc-wrapped so clones and sync-to-view are cheap refcount bumps;
    /// `Arc::make_mut` deep-copies only when the Arc is shared.
    lines: Arc<Vec<String>>,
    /// Joined byte offset every BLOCK rows. Most display-only buffers never
    /// need this index. Same-row edits shift only subsequent checkpoints.
    line_starts: OnceLock<Vec<usize>>,
    rendered_rows: Arc<RenderedRowMetadata>,
    extmarks: ExtmarkStore,
    /// Bumped on every mutation that affects rendered output.
    changedtick: u64,
    /// Bumped only when the backing line text changes.
    lines_tick: u64,
    last_line_edit: Option<LineEdit>,
    /// Interned at construction so convenience methods skip a hashmap lookup.
    ns_highlights: NsId,
    ns_decorations: NsId,
    ns_virt_text: NsId,
    parser: Option<Arc<dyn BufferParser>>,
    copier: Option<Arc<dyn BufferCopy>>,
    /// The theme of the UI showing this buffer, for parsers that resolve colors.
    theme: Arc<Theme>,
    source: String,
    source_changes: crate::attached::SourceChanges,
    /// Marks a parser shows over the source; they follow its edits.
    source_marks: SourceMarks,
    /// What the last parse saw: source revision, width, dependency key and
    /// marks revision.
    last_render: Option<(u64, u16, u64)>,
    pub history: UndoHistory,
    /// One per `ATTACHMENT_MARKER` in `source`, in order.
    pub attachments: Vec<Attachment>,
    /// Whether pastes keep their attachments; otherwise they arrive as text.
    holds_attachments: bool,
    pub readonly: bool,
    range_layers: [Vec<SelectionRange>; RangeLayer::COUNT],
    /// Source↔display coord maps. Written by parsers in `parse()` when source
    /// bytes don't map 1:1 to display chars. `None` falls back to identity.
    projection_maps: Option<crate::coords::ProjectionMaps>,
}

/// The theme of a buffer no UI shows yet.
fn unthemed() -> &'static Arc<Theme> {
    static THEME: std::sync::OnceLock<Arc<Theme>> = std::sync::OnceLock::new();
    THEME.get_or_init(Arc::default)
}

impl Buffer {
    pub const NS_HIGHLIGHTS: &'static str = "buffer.highlights";
    pub const NS_DECORATIONS: &'static str = "buffer.decorations";
    /// Convenience namespace for `set_virtual_text`. Production virt-text
    /// uses per-feature namespaces via `set_extmark` + `ExtmarkOpts::virt_text`.
    pub const NS_VIRT_TEXT: &'static str = "buffer.virt_text";

    /// Estimated heap bytes this buffer owns, for cache budgets. Undo
    /// history and parser state are not counted.
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + vec_bytes(&self.lines)
            + self.line_starts.get().map_or(0, vec_bytes)
            + self.lines.iter().map(String::capacity).sum::<usize>()
            + self.rendered_rows.retained_bytes()
            + self.extmarks.retained_bytes()
            + self.source.capacity()
            + vec_bytes(&self.attachments)
            + self.range_layers.iter().map(vec_bytes).sum::<usize>()
    }

    pub fn new(id: BufId, _opts: BufCreateOpts) -> Self {
        let mut extmarks = ExtmarkStore::default();
        let ns_highlights = extmarks.create_namespace(Self::NS_HIGHLIGHTS);
        let ns_decorations = extmarks.create_namespace(Self::NS_DECORATIONS);
        let ns_virt_text = extmarks.create_namespace(Self::NS_VIRT_TEXT);
        Self {
            id,
            lines: Arc::new(vec![String::new()]),
            line_starts: OnceLock::new(),
            rendered_rows: Arc::new(RenderedRowMetadata::default()),
            extmarks,
            changedtick: 0,
            lines_tick: 0,
            last_line_edit: None,
            ns_highlights,
            ns_decorations,
            ns_virt_text,
            parser: None,
            copier: None,
            theme: unthemed().clone(),
            source: String::new(),
            source_changes: crate::attached::SourceChanges::default(),
            source_marks: SourceMarks::default(),
            last_render: None,
            history: UndoHistory::default(),
            attachments: Vec::new(),
            holds_attachments: false,
            readonly: false,
            range_layers: std::array::from_fn(|_| Vec::new()),
            projection_maps: None,
        }
    }

    /// Override a per-row visual range layer. Empty `ranges` clears the layer.
    pub fn set_range_layer(&mut self, layer: RangeLayer, ranges: Vec<SelectionRange>) {
        let slot = &mut self.range_layers[layer.index()];
        if *slot == ranges {
            return;
        }
        *slot = ranges;
    }

    /// Returns the ranges set for `layer`. Empty when inactive.
    pub fn range_layer(&self, layer: RangeLayer) -> &[SelectionRange] {
        &self.range_layers[layer.index()]
    }

    pub fn clear_range_layer(&mut self, layer: RangeLayer) {
        self.range_layers[layer.index()].clear();
    }

    /// Attach a parser, firing `on_attach` once and invalidating the render cache.
    pub fn has_parser(&self) -> bool {
        self.parser.is_some()
    }

    pub fn set_parser(&mut self, parser: Arc<dyn BufferParser>) {
        parser.on_attach(self);
        self.parser = Some(parser);
        self.last_render = None;
    }

    /// Detach the parser. The buffer shows its source as its lines again.
    pub fn clear_parser(&mut self) {
        if self.parser.take().is_none() {
            return;
        }
        self.last_render = None;
        self.projection_maps = None;
        self.install_source_lines();
    }

    /// Force the next [`Self::ensure_rendered_at`] call to re-run the parser.
    pub fn invalidate_render_cache(&mut self) {
        self.last_render = None;
    }

    /// Builder form of `set_parser`.
    pub fn attach(mut self, parser: Arc<dyn BufferParser>) -> Self {
        self.set_parser(parser);
        self
    }

    /// Install a [`BufferCopy`] sidecar. Without one, [`Self::copy_range`]
    /// returns the raw source slice for both outputs.
    pub fn set_copier(&mut self, copier: Arc<dyn BufferCopy>) {
        self.copier = Some(copier);
    }

    pub fn has_copier(&self) -> bool {
        self.copier.is_some()
    }

    /// Let pastes into this buffer keep their attachments.
    pub fn hold_attachments(&mut self) {
        self.holds_attachments = true;
    }

    /// Push the most recent kill-ring source range to the system clipboard,
    /// transformed by this buffer's [`BufferCopy`]. Idempotent; no-op when
    /// the kill ring lacks a source range or yields empty output. Records
    /// the write on the kill ring so external-clipboard-update detection
    /// stays correct.
    pub fn sync_clipboard_from_kill_ring(&self, clipboard: &mut crate::clipboard::Clipboard) {
        let Some((start, end)) = clipboard.kill_ring.source_range() else {
            return;
        };
        let out = self.copy_range(start..end);
        let kill_text = clipboard.kill_ring.current();

        // If the buffer was mutated after the yank (e.g. vim d/x), the text at
        // source_range no longer matches what was captured. Fall back to the
        // kill-ring text so we copy the actual deleted/yanked text, not whatever
        // shifted into its place.
        let clipboard_text = if out.kill_ring == *kill_text {
            out.clipboard
        } else {
            kill_text.labelled().into_owned()
        };

        if clipboard_text.is_empty() {
            return;
        }
        if clipboard.write(&clipboard_text).is_ok() {
            clipboard.kill_ring.record_clipboard_write(clipboard_text);
        }
    }

    /// The whole source with its attachments.
    pub fn attached_text(&self) -> AttachedText {
        AttachedText::new(self.source.clone(), self.attachments.clone())
    }

    /// Snapshot a byte range as a [`CopyOutput`]. The range is in the buffer's
    /// editable-byte space - `source` when the parser writes it, otherwise
    /// `lines.join("\n")`. Endpoints are snapped to grapheme boundaries and
    /// clamped; buffers without a copier copy the source with its attachments.
    pub fn copy_range(&self, range: std::ops::Range<usize>) -> CopyOutput {
        let owned;
        let src: &str = if self.source.is_empty() {
            owned = self.text();
            &owned
        } else {
            &self.source
        };
        let clamped = crate::text::snapped_grapheme_range(src, range);
        if clamped.is_empty() {
            return CopyOutput::default();
        }
        match self.copier.clone() {
            Some(c) => c.copy(self, src, clamped),
            None if self.source.is_empty() => CopyOutput::same(src[clamped].to_string()),
            None => CopyOutput::attached(AttachedText::slice_of(src, &self.attachments, clamped)),
        }
    }

    /// Read the editable source text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The marks a parser that projects the source shows over it.
    pub fn source_marks(&self) -> &SourceMarks {
        &self.source_marks
    }

    /// Show `mark` over the source, its bytes snapped to char boundaries.
    /// Only a parser that projects the source shows it.
    pub fn add_source_mark(&mut self, ns: NsId, mark: SourceMark) {
        let snap = |p| crate::text::snap(&self.source, p);
        let mark = mark.map_bytes(snap, snap);
        self.source_marks.add(ns, mark);
        self.last_render = None;
    }

    pub fn clear_source_marks(&mut self, ns: NsId) {
        if self.source_marks.clear(ns) {
            self.last_render = None;
        }
    }

    pub fn clear_all_source_marks(&mut self) {
        if self.source_marks.clear_all() {
            self.last_render = None;
        }
    }

    /// The whole text: the source, or for a buffer without a parser whose
    /// lines were written directly, those lines.
    pub fn full_text(&self) -> std::borrow::Cow<'_, str> {
        if self.parser.is_none() && self.source.is_empty() {
            return std::borrow::Cow::Owned(self.text());
        }
        std::borrow::Cow::Borrowed(&self.source)
    }

    /// Mutation counter for editable source and paired attachment ids.
    /// Rendering and decoration changes do not advance this counter.
    pub fn source_tick(&self) -> u64 {
        self.source_changes.revision
    }

    /// Update a copy of this buffer's source at `tick`. Multiple intervening
    /// edits (or a wholesale replacement) require copying the entire source.
    pub fn update_source_copy(&self, tick: u64, copy: &mut String) {
        let (start, tail) = self.source_changes.last_unchanged;
        if tick.wrapping_add(1) == self.source_tick() && start + tail <= copy.len() {
            let changed = crate::text::slice(self.source(), start..self.source.len() - tail);
            let old_end = copy.len() - tail;
            crate::text::replace_range(copy, start..old_end, changed);
        } else {
            self.source().clone_into(copy);
        }
    }

    /// Mutable access to source + attachment ids as a single
    /// invariant-preserving wrapper. Use this instead of raw `&mut String`
    /// for any mutation that might add/remove attachment markers - the
    /// wrapper drains/inserts ids automatically. Mutations advance `source_tick`.
    /// The attachment whose marker starts at source byte `pos`.
    pub fn attachment_at(&self, pos: usize) -> Option<&Attachment> {
        let pos = crate::text::snap(&self.source, pos);
        if !crate::text::slice(&self.source, pos..self.source.len()).starts_with(ATTACHMENT_MARKER)
        {
            return None;
        }
        let index = crate::text::slice(&self.source, 0..pos)
            .matches(ATTACHMENT_MARKER)
            .count();
        self.attachments.get(index)
    }

    /// The editable text, recording each edit in the undo history. Mutations
    /// advance `source_tick`; callers follow with `sync_after_edit` to refresh
    /// `lines`.
    pub fn text_mut(&mut self) -> crate::attached::AttachedTextMut<'_> {
        self.adopt_lines_as_source();
        crate::attached::AttachedTextMut::tracked(
            &mut self.source,
            &mut self.attachments,
            &mut self.source_changes,
            Some(&mut self.history),
            self.holds_attachments,
        )
        .with_marks(&mut self.source_marks)
    }

    /// Without a parser, lines written directly are the text: the source,
    /// dropped when they were written, is joined back from them.
    fn adopt_lines_as_source(&mut self) {
        if self.parser.is_none() && self.source.is_empty() && !self.lines_is_blank() {
            self.source = self.lines.join("\n");
            self.source_changes.touch();
        }
    }

    /// Without a parser, lines written directly replace the text, so drop
    /// the source and the undo history of edits to it.
    fn forget_source(&mut self) {
        if self.parser.is_none() && !self.source.is_empty() {
            self.source.clear();
            self.source_changes.touch();
            self.source_changes.settle();
            self.history.take();
        }
    }

    fn lines_is_blank(&self) -> bool {
        self.lines.iter().all(|s| s.is_empty())
    }

    /// Replace the source driving the parser, keeping its attachments. Not
    /// an edit: it starts a fresh undo history. No-op if source is unchanged.
    pub fn set_source(&mut self, source: String) {
        self.adopt_lines_as_source();
        if source == self.source {
            return;
        }
        self.history.take();
        let attachments = std::mem::take(&mut self.attachments);
        crate::attached::AttachedTextMut::tracked(
            &mut self.source,
            &mut self.attachments,
            &mut self.source_changes,
            None,
            self.holds_attachments,
        )
        .with_marks(&mut self.source_marks)
        .install(source, attachments);
    }

    /// Replace the full text. A buffer without a parser shows it as its lines
    /// right away; a parsed buffer renders it on its next layout.
    pub fn set_text(&mut self, source: String) {
        self.set_source(source);
        if self.parser.is_none() {
            self.install_source_lines();
        }
    }

    fn install_source_lines(&mut self) {
        let lines = self.source.split('\n').map(String::from).collect();
        self.clear_rendered_row_metadata();
        self.install_all_lines(lines);
        self.source_changes.settle();
    }

    /// Re-render at `width`. With a parser, re-runs `parse` if `(source_tick,
    /// width)` is stale. Without a parser, no-op - caller-written lines are
    /// final and wrap (if any) is owned by the host window.
    ///
    /// Returns `true` when a re-render actually happened.
    pub fn ensure_rendered_at(&mut self, width: u16) -> bool {
        let Some(parser) = self.parser.clone() else {
            return false;
        };
        let dependency_key = parser.dependency_key(&self.source, &self.theme);
        if self.last_render == Some((self.source_changes.revision, width, dependency_key)) {
            return false;
        }
        let source = std::mem::take(&mut self.source);
        let incremental = self
            .last_render
            .is_some_and(|(_, w, key)| w == width && key == dependency_key)
            && self
                .source_changes
                .edit(source.len())
                .is_some_and(|edit| parser.parse_incremental(self, &source, width, edit));
        if !incremental {
            // Full parsers start with no stale rows, highlights or mappings.
            self.set_all_lines(vec![String::new()]);
            self.projection_maps = None;
            parser.parse(self, &source, width);
        }
        self.source = source;
        self.source_changes.settle();
        self.last_render = Some((self.source_changes.revision, width, dependency_key));
        true
    }

    pub fn id(&self) -> BufId {
        self.id
    }

    pub fn theme(&self) -> &Arc<Theme> {
        &self.theme
    }

    /// Parsed rows that depend on the theme follow it on the next render.
    pub fn set_theme(&mut self, theme: Arc<Theme>) {
        self.theme = theme;
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn get_lines(&self, start: usize, end: usize) -> &[String] {
        let end = end.min(self.lines.len());
        let start = start.min(end);
        &self.lines[start..end]
    }

    pub fn get_line(&self, idx: usize) -> Option<&str> {
        self.lines.get(idx).map(|s| s.as_str())
    }

    /// Replace rows `start..end` with `replacement`. Extmarks and range layers
    /// on the replaced rows go; those below move with their rows.
    pub fn set_lines(&mut self, start: usize, end: usize, replacement: Vec<String>) {
        self.splice_lines(start, end, replacement);
        self.forget_source();
    }

    fn splice_lines(&mut self, start: usize, end: usize, replacement: Vec<String>) {
        self.rendered_rows = Arc::new(RenderedRowMetadata::default());
        let end = end.min(self.lines.len());
        let start = start.min(end);
        let old_line_count = self.lines.len();
        let replacement_len = replacement.len();
        let before_tick = self.changedtick;
        if end == start + 1 && replacement_len == 1 {
            if let Some(starts) = self.line_starts.get_mut() {
                let delta = replacement[0].len() as isize - self.lines[start].len() as isize;
                if delta != 0 {
                    for offset in &mut starts[start / Self::BLOCK + 1..] {
                        *offset = offset.saturating_add_signed(delta);
                    }
                }
            }
        } else {
            self.line_starts.take();
        }
        let lines = Arc::make_mut(&mut self.lines);
        lines.splice(start..end, replacement);
        let inserted_len = if lines.is_empty() {
            lines.push(String::new());
            1
        } else {
            replacement_len
        };
        // Clear extmarks in the replaced range (wholesale line replacement
        // drops all marks in the slice, mirroring nvim's behavior).
        for ns in [self.ns_highlights, self.ns_decorations, self.ns_virt_text] {
            self.extmarks.clear_namespace(ns, start, end);
        }
        let shift = inserted_len as isize - (end - start) as isize;
        self.extmarks.shift_rows(end, shift);
        for layer in &mut self.range_layers {
            layer.retain(|r| r.line < start || r.line >= end);
            for range in layer.iter_mut().filter(|r| r.line >= end) {
                range.line = range.line.saturating_add_signed(shift);
            }
        }
        self.changedtick += 1;
        self.lines_tick += 1;
        self.last_line_edit = Some(LineEdit {
            before_tick,
            after_tick: self.changedtick,
            start,
            old_end: end,
            old_line_count,
            new_end: start + inserted_len,
        });
    }

    /// Take ownership of the current line allocations before immediately
    /// rebuilding the whole buffer with [`Self::set_all_lines`].
    ///
    /// When no cloned buffer still shares the line store, the returned strings
    /// retain their capacities so a retained projection can overwrite rows
    /// without allocating them again.
    pub fn take_all_lines_for_rebuild(&mut self) -> Vec<String> {
        self.line_starts.take();
        let lines = std::mem::replace(&mut self.lines, Arc::new(Vec::new()));
        Arc::try_unwrap(lines).unwrap_or_else(|shared| shared.iter().cloned().collect())
    }

    /// Begin rebuilding renderer-owned rows while retaining their text and
    /// metadata allocations.
    pub fn begin_rendered_lines_rebuild(&mut self) -> RenderedBufferRebuild {
        let lines = self.take_all_lines_for_rebuild();
        let metadata = std::mem::replace(
            &mut self.rendered_rows,
            Arc::new(RenderedRowMetadata::default()),
        );
        let mut metadata =
            Arc::try_unwrap(metadata).unwrap_or_else(|shared| shared.as_ref().clone());
        metadata.clear();
        self.clear_extmark_row_metadata();
        RenderedBufferRebuild { lines, metadata }
    }

    /// Finish a rebuild started by [`Self::begin_rendered_lines_rebuild`].
    pub fn finish_rendered_lines_rebuild(&mut self, rebuild: RenderedBufferRebuild) {
        self.rendered_rows = Arc::new(rebuild.metadata);
        self.install_all_lines(rebuild.lines);
        self.forget_source();
    }

    pub fn set_all_lines(&mut self, lines: Vec<String>) {
        self.clear_rendered_row_metadata();
        self.install_all_lines(lines);
        self.forget_source();
    }

    fn clear_rendered_row_metadata(&mut self) {
        self.rendered_rows = Arc::new(RenderedRowMetadata::default());
        self.clear_extmark_row_metadata();
    }

    fn clear_extmark_row_metadata(&mut self) {
        // Drop well-known namespaces; custom namespaces persist.
        for ns in [self.ns_highlights, self.ns_decorations, self.ns_virt_text] {
            self.extmarks.clear_namespace(ns, 0, usize::MAX);
        }
        for layer in &mut self.range_layers {
            layer.clear();
        }
    }

    fn install_all_lines(&mut self, lines: Vec<String>) {
        let new_lines = if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        };
        self.line_starts.take();
        self.lines = Arc::new(new_lines);
        self.changedtick += 1;
        self.lines_tick += 1;
        self.last_line_edit = None;
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    const BLOCK: usize = 64;

    fn checkpoints(&self) -> &[usize] {
        if self.lines.len() <= Self::BLOCK {
            return &[0];
        }
        self.line_starts.get_or_init(|| {
            let mut offset = 0;
            self.lines
                .chunks(Self::BLOCK)
                .map(|block| {
                    let start = offset;
                    offset += block.iter().map(|line| line.len() + 1).sum::<usize>();
                    start
                })
                .collect()
        })
    }

    fn row_start(&self, row: usize) -> usize {
        let block = row / Self::BLOCK;
        self.checkpoints()[block]
            + self.lines[block * Self::BLOCK..row]
                .iter()
                .map(|line| line.len() + 1)
                .sum::<usize>()
    }

    /// Row containing a joined byte offset, and the offset of its start.
    fn row_at(&self, byte: usize) -> (usize, usize) {
        let starts = self.checkpoints();
        let block = starts.partition_point(|&start| start <= byte) - 1;
        let mut row = block * Self::BLOCK;
        let mut start = starts[block];
        while row + 1 < self.lines.len() && start + self.lines[row].len() < byte {
            start += self.lines[row].len() + 1;
            row += 1;
        }
        (row, start)
    }

    /// Snap a display-text anchor as if the rows were joined by newlines.
    pub fn snap_text_anchor(&self, byte: usize) -> usize {
        let (row, start) = self.row_at(byte);
        start
            + crate::text::snap_grapheme_in_line(
                self.get_line(row).unwrap_or_default(),
                byte - start,
                row + 1 < self.line_count(),
            )
    }

    /// Byte length of [`Self::text`], without joining the lines.
    pub fn text_len(&self) -> usize {
        self.lines
            .last()
            .map_or(0, |line| self.row_start(self.lines.len() - 1) + line.len())
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    // ── Editable buffer API ──────────────────────────────────────────

    /// Call after mutating source via [`Self::text_mut`].
    /// Re-projects source into lines and extmarks:
    ///   - With parser: update the projection from the recorded source edits.
    ///   - Without parser: identity split of `source` into `lines`.
    pub fn sync_after_edit(&mut self, width: u16) {
        if self.parser.is_some() {
            self.ensure_rendered_at(width);
        } else {
            self.sync_lines_to_source();
        }
    }

    /// Re-split only the lines the pending source edit touched.
    fn sync_lines_to_source(&mut self) {
        let Some(edit) = self.source_changes.edit(self.source.len()) else {
            return;
        };
        self.source_changes.settle();
        debug_assert_eq!(
            self.text_len(),
            edit.old_end + (self.source.len() - edit.new_end),
            "lines show the source the edit applies to"
        );
        let (first, from) = self.row_at(edit.start);
        let (last, _) = self.row_at(edit.old_end);
        let to = crate::text::slice(&self.source, edit.new_end..self.source.len())
            .find('\n')
            .map_or(self.source.len(), |i| edit.new_end + i);
        let lines = crate::text::slice(&self.source, from..to)
            .split('\n')
            .map(String::from)
            .collect();
        self.splice_lines(first, last + 1, lines);
    }

    /// Map an editable-space byte offset to a display `(row, byte_col)` where
    /// `byte_col` is the byte offset inside `lines[row]`. Companion to
    /// [`Self::display_cursor_pos`], which converts that byte offset to a cell column.
    /// Used by callers that then project through `WrappedLayout` (which works in
    /// byte space).
    ///
    /// A projected source boundary can fall inside a display grapheme, as when
    /// a control shown as U+FFFD joins a following ZWJ. The source position
    /// follows what the glyph shows, so it lands after that display grapheme.
    pub fn display_byte_pos(&self, cpos: usize) -> (usize, usize) {
        if let Some(maps) = &self.projection_maps {
            let cpos = crate::text::snap_grapheme(&self.source, cpos);
            let (row, char_col) = maps.cursor_pos(&self.source, cpos);
            let line = self.lines.get(row).map(String::as_str).unwrap_or("");
            let byte_col = crate::text::byte_of_char(line, char_col);
            return (row, crate::text::ceil_grapheme(line, byte_col));
        }
        if self.lines.is_empty() {
            return (0, 0);
        }
        let (row, start) = self.row_at(cpos);
        (
            row,
            crate::text::snap_grapheme(&self.lines[row], cpos - start),
        )
    }

    /// Map an editable-space byte offset to a display `(row, col)`.
    ///
    /// Uses the parser-written [`ProjectionMaps`](crate::coords::ProjectionMaps)
    /// if present; otherwise walks `lines()` directly (1:1 identity mapping).
    /// `col` is always in terminal cells, even though `ProjectionMaps` stores
    /// display-character indexes internally.
    pub fn display_cursor_pos(&self, cpos: usize) -> (usize, usize) {
        let (row, byte_col) = self.display_byte_pos(cpos);
        (
            row,
            crate::text::byte_to_cell(self.get_line(row).unwrap_or_default(), byte_col),
        )
    }

    /// Map a display `(row, col)` back to an editable-space byte offset.
    ///
    /// Uses the parser-written [`ProjectionMaps`](crate::coords::ProjectionMaps)
    /// if present; otherwise walks `lines()` directly (1:1 identity mapping).
    /// `col` is in terminal cells; projection maps are addressed by the
    /// corresponding display-character column after cell snapping.
    pub fn byte_at_display_pos(&self, row: usize, col: usize) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let row = row.min(self.lines.len() - 1);
        let line = &self.lines[row];
        self.byte_at_display_byte_pos(row, crate::text::cell_to_byte(line, col))
    }

    /// Map a display `(row, byte_col)` back to an editable-space byte offset.
    ///
    /// `byte_col` is a byte offset inside `lines[row]`, snapped to a grapheme
    /// boundary and clamped to that row. Use [`Self::byte_at_display_pos`] for
    /// terminal-cell columns.
    pub fn byte_at_display_byte_pos(&self, row: usize, byte_col: usize) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let row = row.min(self.lines.len() - 1);
        let line = &self.lines[row];
        let byte_col = crate::text::snap_grapheme(line, byte_col.min(line.len()));
        if let Some(maps) = &self.projection_maps {
            let char_col = crate::text::char_pos(line, byte_col).min(line.chars().count());
            return maps.byte_at(&self.source, row, char_col);
        }
        self.row_start(row) + byte_col
    }

    /// Set source↔display coord maps. Parsers call this from `parse()` when
    /// their source bytes don't map 1:1 to display chars. Public Buffer APIs
    /// convert map character columns to terminal-cell columns.
    pub fn set_projection_maps(&mut self, maps: crate::coords::ProjectionMaps) {
        self.projection_maps = Some(maps);
    }

    /// Take parser-owned maps when replacing only a projection suffix.
    pub fn take_projection_maps(&mut self) -> Option<crate::coords::ProjectionMaps> {
        self.projection_maps.take()
    }

    /// Clear coord maps so subsequent cursor queries fall back to identity.
    pub fn clear_projection_maps(&mut self) {
        self.projection_maps = None;
    }

    /// Read the source↔display coord maps, if any.
    pub fn projection_maps(&self) -> Option<&crate::coords::ProjectionMaps> {
        self.projection_maps.as_ref()
    }

    /// Monotonic counter, bumped on every mutation that affects rendering -
    /// `lines` edits plus decoration changes. Use as a cheap fingerprint for
    /// cache invalidation tied to displayed output.
    pub fn changedtick(&self) -> u64 {
        self.changedtick
    }

    /// Monotonic counter for backing line-text replacements. Unlike
    /// [`Self::changedtick`], decoration-only changes do not bump this value.
    pub fn lines_tick(&self) -> u64 {
        self.lines_tick
    }

    pub fn last_line_edit(&self) -> Option<LineEdit> {
        self.last_line_edit
    }

    // ── Extmark API (the primary surface) ──────────────────────────

    /// Get-or-create a namespace by name.
    pub fn create_namespace(&mut self, name: &str) -> NsId {
        self.extmarks.create_namespace(name)
    }

    /// Place an extmark in `ns`. Returns the mark's id.
    pub fn set_extmark(
        &mut self,
        ns: NsId,
        line: usize,
        col: usize,
        opts: ExtmarkOpts,
    ) -> ExtmarkId {
        let mark = Extmark {
            start_row: line,
            start_col: col,
            end_row: opts.end_row.unwrap_or(line),
            end_col: opts.end_col.unwrap_or(col),
            payload: opts.payload,
            priority: opts.priority,
            right_gravity: opts.right_gravity,
            end_right_gravity: opts.end_right_gravity,
        };
        match opts.id {
            Some(id) => {
                self.extmarks.replace_extmark(ns, id, mark);
                id
            }
            None => self.extmarks.set_extmark(ns, mark),
        }
    }

    /// Clear extmarks in `ns` within `[line_start, line_end)`. Use `0..usize::MAX` for all.
    pub fn clear_namespace(&mut self, ns: NsId, line_start: usize, line_end: usize) {
        self.extmarks.clear_namespace(ns, line_start, line_end);
    }

    /// All extmarks in `ns`, in insertion order.
    pub fn extmarks(&self, ns: NsId) -> Vec<(ExtmarkId, &Extmark)> {
        match self.extmarks.ns(ns) {
            Some(state) => state.extmarks.iter().map(|(id, m)| (*id, m)).collect(),
            None => Vec::new(),
        }
    }

    // ── Convenience wrappers (highlights / decorations / virt_text / marks) ─

    pub fn add_highlight(&mut self, line: usize, col_start: u16, col_end: u16, style: SpanStyle) {
        self.add_highlight_with_meta(line, col_start, col_end, style, SpanMeta::default());
    }

    pub fn add_highlight_with_meta(
        &mut self,
        line: usize,
        col_start: u16,
        col_end: u16,
        style: SpanStyle,
        meta: SpanMeta,
    ) {
        self.set_extmark(
            self.ns_highlights,
            line,
            col_start as usize,
            ExtmarkOpts::highlight(col_end as usize, style, meta),
        );
    }

    /// Like [`Self::add_highlight_with_meta`] but takes an interned [`HlGroup`]
    /// directly, preserving theme-reactivity when copying spans across buffers.
    pub fn add_highlight_group_with_meta(
        &mut self,
        line: usize,
        col_start: u16,
        col_end: u16,
        hl: HlGroup,
        meta: SpanMeta,
    ) {
        self.set_extmark(
            self.ns_highlights,
            line,
            col_start as usize,
            ExtmarkOpts::highlight_group(col_end as usize, hl, meta),
        );
    }

    pub fn clear_highlights(&mut self, start_line: usize, end_line: usize) {
        Arc::make_mut(&mut self.rendered_rows).clear_highlight_rows(start_line..end_line);
        let ns = self.ns_highlights;
        self.clear_namespace(ns, start_line, end_line);
    }

    pub fn highlights_at(&self, line: usize) -> Vec<Span> {
        let mut out = Vec::new();
        self.highlights_at_into(line, &mut out);
        out
    }

    /// Only the projection belongs to the source. Window extmarks must not
    /// become part of its rows as they move through the scratch buffer.
    pub(crate) fn rendered_row(&self, row: usize) -> Option<crate::document::DocumentRow> {
        Some(crate::document::DocumentRow {
            text: self.lines.get(row)?.clone(),
            spans: self.rendered_rows.highlights_at(row),
            decoration: self.rendered_rows.decoration_at(row)?.clone(),
        })
    }

    /// Append one renderer-owned source row to a contiguous metadata batch.
    pub fn append_rendered_row_metadata(
        &self,
        source_row: usize,
        target_row: usize,
        target: &mut RenderedRowMetadata,
    ) {
        if self.rendered_rows.decorations.get(source_row).is_some() {
            for span in self.rendered_rows.row_highlights(source_row) {
                target.push_span(target_row, span.clone());
            }
        } else {
            for span in self.highlights_at(source_row) {
                target.push_span(target_row, span);
            }
        }
        target.push_decoration(target_row, self.decoration_at(source_row).clone());
    }

    pub fn action_at_cell(&self, line: usize, cell_col: usize) -> Option<SpanAction> {
        self.highlights_at(line)
            .into_iter()
            .rev()
            .find(|span| {
                span.meta.action.is_some()
                    && cell_col >= span.col_start as usize
                    && cell_col < span.col_end as usize
            })
            .and_then(|span| span.meta.action)
    }

    /// Extend `out` with all Highlight extmarks for `line`, sorted by
    /// (priority, ns-id, insertion order). Reuses the caller's buffer to
    /// avoid one allocation per call in tight render loops.
    pub fn highlights_at_into(&self, line: usize, out: &mut Vec<Span>) {
        self.collect_highlights(line, |_| true, out);
    }

    /// [`Self::highlights_at_into`] restricted to spans that paint inside the
    /// cell range `cols`: those overlapping it, plus `hl_eol` fills. A panned
    /// viewport over a very long row only pays for what it shows.
    pub fn visible_highlights_into(
        &self,
        line: usize,
        cols: std::ops::Range<u16>,
        out: &mut Vec<Span>,
    ) {
        self.collect_highlights(
            line,
            |span| span.hl_eol || (span.col_start < cols.end && span.col_end > cols.start),
            out,
        );
    }

    /// Highlights of `line` that pass `keep`.
    fn collect_highlights(&self, line: usize, keep: impl Fn(&Span) -> bool, out: &mut Vec<Span>) {
        // We need to sort by (priority, ns, id) before producing `Span`s, but
        // `Span` doesn't carry those keys. Thread-local scratch keeps the
        // tuple buffer reused across calls without re-allocating per row.
        // Not reentrant: `with_borrow_mut` will panic if this is ever called
        // from inside another `highlights_at_into` (e.g. via a paint hook).
        thread_local! {
            static SCRATCH: std::cell::RefCell<Vec<(u32, u32, u32, Span)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        SCRATCH.with_borrow_mut(|buf| {
            buf.clear();
            for (index, span) in self.rendered_rows.row_highlights(line).iter().enumerate() {
                if !keep(span) {
                    continue;
                }
                buf.push((
                    0,
                    self.ns_highlights.0,
                    index.min(u32::MAX as usize) as u32,
                    span.clone(),
                ));
            }
            // namespaces iterates in NsId order (BTreeMap); marks_at filters by
            // row in O(k) using the secondary index. Priority/ns/id sort below.
            for (ns, state) in self.extmarks.namespaces.iter() {
                for (id, mark) in state.marks_at(line) {
                    if let ExtmarkPayload::Highlight {
                        hl,
                        meta,
                        hl_eol,
                        on_cursor_row,
                        ..
                    } = &mark.payload
                    {
                        let span = Span {
                            col_start: mark.start_col as u16,
                            col_end: mark.end_col as u16,
                            hl: *hl,
                            meta: meta.clone(),
                            hl_eol: *hl_eol,
                            on_cursor_row: *on_cursor_row,
                        };
                        if keep(&span) {
                            buf.push((mark.priority, ns.0, id.0, span));
                        }
                    }
                }
            }
            // Rendered highlights arrive in order, and a stable sort allocates
            // its merge buffer even for sorted input.
            if !buf.is_sorted_by_key(|(p, n, i, _)| (*p, *n, *i)) {
                buf.sort_by_key(|(p, n, i, _)| (*p, *n, *i));
            }
            out.extend(buf.drain(..).map(|(_, _, _, s)| s));
        });
    }

    /// Logical line mapping for `row`, used by gutter providers like `LineNumberGutter`.
    /// Falls through to the per-row decoration's `source_line`; `None` means "use row + 1".
    pub fn source_line_at(&self, row: usize) -> Option<SourceLine> {
        self.decoration_at(row).source_line
    }

    /// Whether rows may carry explicit numbering instead of positional numbers.
    pub fn has_line_decorations(&self) -> bool {
        !self.rendered_rows.decorations.is_empty()
            || self
                .extmarks
                .ns(self.ns_decorations)
                .is_some_and(|ns| !ns.extmarks.is_empty())
    }

    /// Document-wide line-number bounds for a viewport-sized projection.
    pub fn source_line_bounds(&self) -> Option<SourceLine> {
        self.rendered_rows.source_line_bounds
    }

    pub fn set_decoration(&mut self, line: usize, decoration: LineDecoration) {
        if line < self.rendered_rows.decorations.len() {
            Arc::make_mut(&mut self.rendered_rows).decorations[line] = decoration;
            self.changedtick += 1;
            if let Some(edit) = self.last_line_edit.as_mut() {
                if line >= edit.start {
                    edit.after_tick = self.changedtick;
                }
            }
            return;
        }
        // One decoration per line: replace any prior mark at this row.
        let ns = self.ns_decorations;
        let to_remove: Vec<ExtmarkId> = self
            .extmarks
            .ns(ns)
            .into_iter()
            .flat_map(|s| s.marks_at(line).map(|(id, _)| id))
            .collect();
        for id in to_remove {
            self.extmarks.del_extmark(ns, id);
        }
        self.set_extmark(ns, line, 0, ExtmarkOpts::decoration(decoration));
        // Decorations affect rendering (gutter widths, pre_formatted wrap policy,
        // bg fills). Bump the tick so caches keyed on it (LineNumberGutter widths,
        // Window wrap layout) invalidate.
        self.changedtick += 1;
        if let Some(edit) = self.last_line_edit.as_mut() {
            if line >= edit.start {
                edit.after_tick = self.changedtick;
            }
        }
    }

    pub fn decoration_at(&self, line: usize) -> &LineDecoration {
        if let Some(decoration) = self.rendered_rows.decorations.get(line) {
            return decoration;
        }
        static DEFAULT: LineDecoration = LineDecoration {
            horizontal_rule: false,
            window_bg: None,
            fill_bg: None,
            soft_wrapped: false,
            cell_selectable: false,
            block_selectable: false,
            code_block: false,
            elision: false,
            copy_continuation: false,
            copy_excluded: false,
            source_text: None,
            atomic_source_text: None,
            external_source_text: None,
            source_line: None,
            pre_formatted: false,
            cursor_policy: LineCursorPolicy::SnapPastChrome,
        };
        let Some(state) = self.extmarks.ns(self.ns_decorations) else {
            return &DEFAULT;
        };
        for (_id, mark) in state.marks_at(line) {
            if let ExtmarkPayload::Decoration(dec) = &mark.payload {
                return dec;
            }
        }
        &DEFAULT
    }

    /// Set a single virt_text on `line` in `NS_VIRT_TEXT`, replacing any prior.
    pub fn set_virtual_text(&mut self, line: usize, text: String, hl_group: Option<String>) {
        let ns = self.ns_virt_text;
        let to_remove: Vec<ExtmarkId> = self
            .extmarks
            .ns(ns)
            .into_iter()
            .flat_map(|s| s.marks_at(line).map(|(id, _)| id))
            .collect();
        for id in to_remove {
            self.extmarks.del_extmark(ns, id);
        }
        self.set_extmark(ns, line, 0, ExtmarkOpts::virt_text(text, hl_group));
    }

    /// Clear virt_text on `line` in `NS_VIRT_TEXT`.
    pub fn clear_virtual_text(&mut self, line: usize) {
        let ns = self.ns_virt_text;
        let to_remove: Vec<ExtmarkId> = self
            .extmarks
            .ns(ns)
            .into_iter()
            .flat_map(|s| s.marks_at(line).map(|(id, _)| id))
            .collect();
        for id in to_remove {
            self.extmarks.del_extmark(ns, id);
        }
    }

    /// All virt-text entries for `line`, sorted by (priority, ns-id, insertion order).
    pub fn virtual_text_at(&self, line: usize) -> Vec<VirtualText> {
        let mut out = Vec::new();
        self.virtual_text_at_into(line, &mut out);
        out
    }

    pub fn virtual_text_at_into(&self, line: usize, out: &mut Vec<VirtualText>) {
        // See `highlights_at_into` for the SCRATCH design rationale and
        // reentrancy caveat - same pattern, different payload.
        thread_local! {
            static SCRATCH: std::cell::RefCell<Vec<(u32, u32, u32, VirtualText)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        SCRATCH.with_borrow_mut(|buf| {
            buf.clear();
            for (ns, state) in self.extmarks.namespaces.iter() {
                for (id, mark) in state.marks_at(line) {
                    if let ExtmarkPayload::VirtText {
                        text,
                        hl_group,
                        pos,
                    } = &mark.payload
                    {
                        buf.push((
                            mark.priority,
                            ns.0,
                            id.0,
                            VirtualText {
                                col: mark.start_col,
                                text: text.clone(),
                                hl_group: hl_group.clone(),
                                pos: *pos,
                            },
                        ));
                    }
                }
            }
            buf.sort_by_key(|(p, n, i, _)| (*p, *n, *i));
            out.extend(buf.drain(..).map(|(_, _, _, v)| v));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_buf() -> Buffer {
        Buffer::new(BufId(1), BufCreateOpts::default())
    }

    #[test]
    fn rendered_highlights_index_rows_and_clear_ranges() {
        let mut metadata = RenderedRowMetadata::default();
        for (row, col) in [(0, 0), (0, 1), (2, 2), (3, 3), (5, 5)] {
            metadata.push_highlight(row, col, col + 1, HlGroup::default(), SpanMeta::default());
        }
        let cols = |metadata: &RenderedRowMetadata, row| {
            metadata
                .highlights_at(row)
                .iter()
                .map(|span| span.col_start)
                .collect::<Vec<_>>()
        };
        assert_eq!(cols(&metadata, 0), [0, 1]);
        assert_eq!(cols(&metadata, 1), [] as [u16; 0]);
        assert_eq!(cols(&metadata, 6), [] as [u16; 0]);
        metadata.clear_highlight_rows(1..4);
        assert_eq!(cols(&metadata, 0), [0, 1]);
        assert_eq!(cols(&metadata, 2), [] as [u16; 0]);
        assert_eq!(cols(&metadata, 3), [] as [u16; 0]);
        assert_eq!(cols(&metadata, 5), [5]);
        metadata.clear_highlight_rows(4..99);
        assert_eq!(cols(&metadata, 5), [] as [u16; 0]);
        assert_eq!(cols(&metadata, 0), [0, 1]);
    }

    #[test]
    fn new_buffer_has_one_empty_line() {
        let buf = make_buf();
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.get_line(0), Some(""));
    }

    #[test]
    fn set_lines_replaces_range() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into(), "b".into(), "c".into()]);
        buf.set_lines(1, 2, vec!["x".into(), "y".into()]);
        assert_eq!(buf.lines(), &["a", "x", "y", "c"]);
    }

    #[test]
    fn set_lines_clamps_range() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into()]);
        buf.set_lines(0, 100, vec!["replaced".into()]);
        assert_eq!(buf.lines(), &["replaced"]);
    }

    #[test]
    fn set_lines_moves_marks_below_with_their_rows() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into(), "b".into(), "c".into(), "d".into()]);
        buf.add_highlight(0, 0, 1, SpanStyle::default());
        buf.add_highlight(1, 0, 1, SpanStyle::default());
        buf.add_highlight(3, 0, 1, SpanStyle::default());
        buf.set_lines(1, 2, vec!["x".into(), "y".into(), "z".into()]);
        let rows: Vec<usize> = (0..buf.line_count())
            .filter(|&row| !buf.highlights_at(row).is_empty())
            .collect();
        assert_eq!(rows, [0, 5]);
        buf.set_lines(1, 5, Vec::new());
        let rows: Vec<usize> = (0..buf.line_count())
            .filter(|&row| !buf.highlights_at(row).is_empty())
            .collect();
        assert_eq!(rows, [0, 1]);
    }

    #[test]
    fn indexed_anchors_match_the_joined_text() {
        let mut buf = make_buf();
        let text = "a\r\ne\u{301}\n\n🇨🇦\r\n日x\n".repeat(30) + "\r";
        buf.set_text(text.clone());
        for byte in 0..=text.len() + 2 {
            assert_eq!(
                buf.snap_text_anchor(byte),
                crate::text::snap_grapheme(&text, byte),
                "at {byte}"
            );
        }
    }

    #[test]
    fn byte_positions_follow_edits_across_row_blocks() {
        let mut buf = make_buf();
        buf.set_text("a中\n".repeat(160));
        for (row, replacement) in [(63, "longer"), (64, ""), (127, "x\ny"), (0, "z")] {
            let start = buf.byte_at_display_byte_pos(row, 0);
            buf.text_mut().replace_range(start..start + 1, replacement);
            buf.sync_after_edit(80);
            assert_eq!(buf.text(), buf.source());
            for (i, offset) in crate::text::line_start_offsets(buf.lines())
                .into_iter()
                .enumerate()
            {
                assert_eq!(buf.display_byte_pos(offset), (i, 0));
                assert_eq!(buf.byte_at_display_pos(i, 0), offset);
            }
            assert_eq!(buf.text_len(), buf.source().len());
        }
    }

    #[test]
    fn edits_without_a_parser_keep_lines_split_from_the_source() {
        let mut buf = make_buf();
        buf.set_text("one\ntwo\nthree".into());
        let edits: [(std::ops::Range<usize>, &str); 6] = [
            (4..4, "new\n"),
            (0..3, ""),
            (2..9, "\n\n"),
            (0..0, "start "),
            (5..5, "\u{65e5}"),
            (0..100, "all"),
        ];
        for (range, text) in edits {
            let end = range.end.min(buf.source().len());
            buf.text_mut().replace_range(range.start..end, text);
            buf.sync_after_edit(80);
            let split: Vec<&str> = buf.source().split('\n').collect();
            assert_eq!(buf.lines(), split, "after {text:?}");
        }
    }

    #[test]
    fn replacing_text_from_code_starts_a_fresh_undo_history() {
        let mut buf = make_buf();
        buf.set_text("abc".into());
        buf.text_mut().insert_str(3, "def");
        buf.sync_after_edit(80);
        buf.set_text("x".into());
        assert_eq!(buf.text_mut().undo(), None);

        buf.text_mut().insert_str(1, "y");
        buf.sync_after_edit(80);
        buf.set_lines(0, 1, vec!["written".into()]);
        assert_eq!(buf.text_mut().undo(), None);
        assert_eq!(buf.source(), "written");
    }

    #[test]
    fn set_text_without_parser_shows_the_text() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["stale".into(), "rows".into()]);
        buf.set_text("first\nsecond".into());
        assert_eq!(buf.source(), "first\nsecond");
        assert_eq!(buf.lines(), &["first", "second"]);
        // Rows written since must not survive a repeat of the same text.
        buf.set_all_lines(vec!["painted".into()]);
        buf.set_text("first\nsecond".into());
        assert_eq!(buf.lines(), &["first", "second"]);
    }

    #[test]
    fn incremental_parser_receives_coalesced_edits_only_for_valid_projections() {
        struct RecordingParser(std::sync::Mutex<Vec<Option<usize>>>);
        impl BufferParser for RecordingParser {
            fn parse(&self, buf: &mut Buffer, source: &str, _: u16) {
                self.0.lock().unwrap().push(None);
                buf.set_all_lines(vec![source.into()]);
            }
            fn parse_incremental(
                &self,
                buf: &mut Buffer,
                source: &str,
                _: u16,
                edit: crate::attached::SourceEdit,
            ) -> bool {
                self.0.lock().unwrap().push(Some(edit.start));
                buf.set_all_lines(vec![source.into()]);
                true
            }
        }
        let parser = Arc::new(RecordingParser(std::sync::Mutex::new(Vec::new())));
        let mut buf = make_buf().attach(parser.clone());
        buf.set_source("abcdef".into());
        buf.ensure_rendered_at(20);
        let _ = buf.text_mut();
        assert!(!buf.ensure_rendered_at(20));
        buf.text_mut().insert(6, 'x');
        buf.text_mut().replace_range(2..3, "z");
        buf.sync_after_edit(20);
        buf.text_mut().insert(7, 'y');
        buf.ensure_rendered_at(10);
        buf.text_mut().insert(8, 'z');
        buf.invalidate_render_cache();
        buf.ensure_rendered_at(10);
        assert_eq!(*parser.0.lock().unwrap(), [None, Some(2), None, None]);
    }

    #[test]
    fn ensure_rendered_at_without_parser_is_noop() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a very long line that would wrap".into()]);
        assert!(!buf.ensure_rendered_at(10));
        assert_eq!(buf.line_count(), 1);
    }

    #[test]
    fn set_all_lines_empty_keeps_one_line() {
        let mut buf = make_buf();
        buf.set_all_lines(vec![]);
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.get_line(0), Some(""));
    }

    #[test]
    fn changedtick_and_lines_tick_increment_for_line_replacements() {
        let mut buf = make_buf();
        let changedtick = buf.changedtick();
        let lines_tick = buf.lines_tick();
        buf.set_all_lines(vec!["a".into()]);
        assert!(buf.changedtick() > changedtick);
        assert!(buf.lines_tick() > lines_tick);

        let changedtick = buf.changedtick();
        let lines_tick = buf.lines_tick();
        buf.set_lines(0, 1, vec!["b".into()]);
        assert!(buf.changedtick() > changedtick);
        assert!(buf.lines_tick() > lines_tick);
    }

    #[test]
    fn virtual_text_lifecycle() {
        let mut buf = make_buf();
        buf.set_virtual_text(0, "ghost".into(), None);
        assert_eq!(buf.virtual_text_at(0).len(), 1);
        assert_eq!(buf.virtual_text_at(0)[0].text, "ghost");
        buf.clear_virtual_text(0);
        assert!(buf.virtual_text_at(0).is_empty());
    }

    #[test]
    fn virtual_text_at_walks_every_namespace_in_nsid_order() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["hi".into()]);
        let ns_a = buf.create_namespace("a");
        let ns_b = buf.create_namespace("b");
        buf.set_extmark(ns_a, 0, 0, ExtmarkOpts::virt_text("from-a".into(), None));
        buf.set_extmark(ns_b, 0, 0, ExtmarkOpts::virt_text("from-b".into(), None));
        let vts = buf.virtual_text_at(0);
        assert_eq!(vts.len(), 2);
        assert_eq!(vts[0].text, "from-a");
        assert_eq!(vts[1].text, "from-b");
    }

    #[test]
    fn text_joins_lines() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["hello".into(), "world".into()]);
        assert_eq!(buf.text(), "hello\nworld");
    }

    #[test]
    fn action_at_cell_returns_action_span() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["open me".into()]);
        let action = SpanAction::OpenUrl("https://example.test".into());
        buf.add_highlight_group_with_meta(
            0,
            5,
            7,
            crate::theme::intern("SmeltLink"),
            SpanMeta::action(action.clone()),
        );

        assert_eq!(buf.action_at_cell(0, 5), Some(action));
        assert_eq!(buf.action_at_cell(0, 4), None);
        assert_eq!(buf.action_at_cell(0, 7), None);
    }

    #[test]
    fn add_highlight_round_trips_via_extmark() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["hello world".into()]);
        buf.add_highlight(0, 0, 5, SpanStyle::new().bold());
        let spans = buf.highlights_at(0);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].col_start, 0);
        assert_eq!(spans[0].col_end, 5);
        let resolved = crate::theme::Theme::default().resolve(spans[0].hl);
        assert!(resolved.bold);
    }

    #[test]
    fn set_decoration_round_trips_via_extmark() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                fill_bg: Some(Color::Blue),
                ..LineDecoration::default()
            },
        );
        assert_eq!(buf.decoration_at(0).fill_bg, Some(Color::Blue));
    }

    #[test]
    fn set_decoration_replaces_prior() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                fill_bg: Some(Color::Red),
                ..LineDecoration::default()
            },
        );
        buf.set_decoration(
            0,
            LineDecoration {
                fill_bg: Some(Color::Blue),
                ..LineDecoration::default()
            },
        );
        assert_eq!(buf.decoration_at(0).fill_bg, Some(Color::Blue));
    }

    #[test]
    fn clear_highlights_only_clears_range() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into(), "b".into(), "c".into()]);
        buf.add_highlight(0, 0, 1, SpanStyle::new().bold());
        buf.add_highlight(1, 0, 1, SpanStyle::new().bold());
        buf.add_highlight(2, 0, 1, SpanStyle::new().bold());
        buf.clear_highlights(1, 2);
        assert_eq!(buf.highlights_at(0).len(), 1);
        assert_eq!(buf.highlights_at(1).len(), 0);
        assert_eq!(buf.highlights_at(2).len(), 1);
    }

    #[test]
    fn copy_range_default_is_identity_for_both_outputs() {
        let mut buf = make_buf();
        buf.set_source("hello world".into());
        let out = buf.copy_range(0..5);
        assert_eq!(out.kill_ring.text(), "hello");
        assert_eq!(out.clipboard, "hello");
    }

    #[test]
    fn copy_range_clamps_stale_endpoints_without_panicking() {
        let mut buf = make_buf();
        buf.set_source("abc".into());
        // Endpoints past `source.len()` clamp to len; reversed/empty → default.
        let out = buf.copy_range(100..200);
        assert!(out.is_empty());
        let out = buf.copy_range(0..2);
        assert_eq!(out.kill_ring.text(), "ab");
    }

    #[test]
    fn copy_range_never_splits_grapheme_clusters() {
        for grapheme in ["e\u{301}", "👩\u{200d}💻", "9\u{fe0f}", "🇨🇦"] {
            let mut buf = make_buf();
            buf.set_source(format!("a{grapheme}b"));
            let inside = 1 + grapheme.chars().next().unwrap().len_utf8();

            assert_eq!(
                buf.copy_range(0..inside).kill_ring.text(),
                "a",
                "{grapheme:?}"
            );
            assert_eq!(
                buf.copy_range(inside..buf.source().len()).kill_ring.text(),
                format!("{grapheme}b")
            );
        }
    }

    #[test]
    fn copied_attachments_keep_their_markers_and_show_labels_on_the_clipboard() {
        let image = Attachment::image("photo.png".into(), "data:xx".into());
        let mut buf = make_buf();
        let source = format!("xy{ATTACHMENT_MARKER}z");
        buf.text_mut().install(source.clone(), vec![image.clone()]);

        let out = buf.copy_range(0..source.len());
        assert_eq!(out.kill_ring.text(), source);
        assert_eq!(out.kill_ring.attachments(), std::slice::from_ref(&image));
        assert_eq!(out.clipboard, "xy[photo.png]z");

        let marker = 2..2 + ATTACHMENT_MARKER.len_utf8();
        let out = buf.copy_range(marker);
        assert_eq!(out.kill_ring.attachments(), [image]);
        assert_eq!(out.clipboard, "[photo.png]");
    }

    #[test]
    fn copy_range_dispatches_to_installed_copier() {
        struct UpperCopier;
        impl BufferCopy for UpperCopier {
            fn copy(&self, _buf: &Buffer, src: &str, range: std::ops::Range<usize>) -> CopyOutput {
                let raw = src[range].to_string();
                CopyOutput {
                    clipboard: raw.to_uppercase(),
                    kill_ring: AttachedText::plain(raw),
                }
            }
        }
        let mut buf = make_buf();
        buf.set_source("hello".into());
        buf.set_copier(std::sync::Arc::new(UpperCopier));
        let out = buf.copy_range(0..5);
        assert_eq!(out.kill_ring.text(), "hello");
        assert_eq!(out.clipboard, "HELLO");
    }

    #[test]
    fn sync_clipboard_uses_copier_when_buffer_untouched() {
        struct UpperCopier;
        impl BufferCopy for UpperCopier {
            fn copy(&self, _buf: &Buffer, src: &str, range: std::ops::Range<usize>) -> CopyOutput {
                let raw = src[range].to_string();
                CopyOutput {
                    clipboard: raw.to_uppercase(),
                    kill_ring: AttachedText::plain(raw),
                }
            }
        }
        let mut buf = make_buf();
        buf.set_source("hello".into());
        buf.set_copier(std::sync::Arc::new(UpperCopier));

        let mut clipboard = crate::Clipboard::null();
        clipboard
            .kill_ring
            .set_with_source(AttachedText::plain("hello"), false, 0, 5);
        buf.sync_clipboard_from_kill_ring(&mut clipboard);
        assert_eq!(clipboard.kill_ring.last_clipboard_write(), Some("HELLO"));
    }

    #[test]
    fn sync_clipboard_falls_back_to_kill_ring_when_buffer_mutated() {
        struct UpperCopier;
        impl BufferCopy for UpperCopier {
            fn copy(&self, _buf: &Buffer, src: &str, range: std::ops::Range<usize>) -> CopyOutput {
                let raw = src[range].to_string();
                CopyOutput {
                    clipboard: raw.to_uppercase(),
                    kill_ring: AttachedText::plain(raw),
                }
            }
        }
        let mut buf = make_buf();
        buf.set_source("hello".into());
        buf.set_copier(std::sync::Arc::new(UpperCopier));

        let mut clipboard = crate::Clipboard::null();
        // Simulate vim x on the last char: yank "o" at 4..5 then delete it.
        clipboard
            .kill_ring
            .set_with_source(AttachedText::plain("o"), false, 4, 5);
        // Mutate buffer so the range no longer contains "o".
        buf.set_source("hell".into());
        buf.sync_clipboard_from_kill_ring(&mut clipboard);
        // Should fall back to kill-ring text, not the shifted/wrong buffer text.
        assert_eq!(clipboard.kill_ring.last_clipboard_write(), Some("o"));
    }

    #[test]
    fn sync_clipboard_falls_back_when_range_collapses_after_delete() {
        let mut buf = make_buf();
        buf.set_source("hello".into());

        let mut clipboard = crate::Clipboard::null();
        clipboard
            .kill_ring
            .set_with_source(AttachedText::plain("o"), false, 4, 5);
        // Delete the last character: buffer shrinks so range 4..5 is empty.
        buf.set_source("hell".into());
        buf.sync_clipboard_from_kill_ring(&mut clipboard);
        assert_eq!(clipboard.kill_ring.last_clipboard_write(), Some("o"));
    }

    /// Property test: stale byte offsets surviving an edit must never panic
    /// the public slicing/mutation APIs.
    #[test]
    fn stale_offsets_never_panic_public_slicing() {
        type Mutate = dyn Fn(&mut crate::attached::AttachedTextMut<'_>);
        let scenarios: &[(&str, &Mutate)] = &[
            ("日本語hello", &|t| {
                t.insert(0, '🦀');
            }),
            ("日本語hello", &|t| {
                t.clear();
            }),
            ("a🦀b日c", &|t| {
                let p = t.len();
                t.insert_str(p, "XYZ");
            }),
            ("a🦀b日c", &|t| {
                t.install(String::from("z"), Vec::new());
            }),
        ];

        for (initial, mutate) in scenarios {
            let mut buf = make_buf();
            buf.set_source((*initial).to_string());

            let len = buf.source().len();
            let captured: Vec<usize> = (0..=len + 4).collect();

            // Mutate directly - `set_source` would normalize and hide the issue.
            // Build a transient text wrapper just to apply the mutation through
            // the same in-place path production code uses.
            {
                let mut t = buf.text_mut();
                mutate(&mut t);
            }

            for &a in &captured {
                for &b in &captured {
                    let _ = buf.copy_range(a..b);
                    let _ = crate::text::slice(buf.source(), a..b);

                    let mut s = buf.source().to_string();
                    crate::text::replace_range(&mut s, a..b, "");
                    let mut s = buf.source().to_string();
                    crate::text::replace_range(&mut s, a..b, "X");

                    let mut kr = crate::kill_ring::KillRing::new();
                    kr.kill(AttachedText::plain("seed"));
                    kr.kill(AttachedText::plain("seed2"));
                    kr.set_with_source(AttachedText::plain("payload"), false, a, b);
                    let mut bs = buf.source().to_string();
                    let mut ids = Vec::new();
                    let mut bsmut = crate::attached::AttachedTextMut::new(&mut bs, &mut ids);
                    let _ = kr.yank_pop(&mut bsmut);

                    let mut clone = make_buf();
                    clone.set_source(buf.source().to_string());
                    clone.text_mut().replace_range(a..b, "");
                }
            }
        }
    }

    #[test]
    fn set_all_lines_clears_extmarks() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into(), "b".into()]);
        buf.add_highlight(0, 0, 1, SpanStyle::new().bold());
        buf.set_decoration(
            1,
            LineDecoration {
                fill_bg: Some(Color::Blue),
                ..LineDecoration::default()
            },
        );
        buf.set_all_lines(vec!["x".into()]);
        assert_eq!(buf.highlights_at(0).len(), 0);
        assert_eq!(buf.decoration_at(0).fill_bg, None);
    }

    #[test]
    fn custom_namespace_highlights_surface_alongside_default() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["text".into()]);
        let ns = buf.create_namespace("syntax");
        buf.set_extmark(
            ns,
            0,
            0,
            ExtmarkOpts::highlight(4, SpanStyle::new().fg(Color::Red), SpanMeta::default()),
        );
        assert_eq!(buf.highlights_at(0).len(), 1);
        assert_eq!(buf.extmarks(ns).len(), 1);
        buf.clear_namespace(ns, 0, usize::MAX);
        assert_eq!(buf.extmarks(ns).len(), 0);
        assert_eq!(buf.highlights_at(0).len(), 0);
    }

    #[test]
    fn clear_namespace_only_clears_target() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a".into()]);
        let ns_a = buf.create_namespace("a");
        let ns_b = buf.create_namespace("b");
        buf.set_extmark(
            ns_a,
            0,
            0,
            ExtmarkOpts::highlight(1, SpanStyle::new().bold(), SpanMeta::default()),
        );
        buf.set_extmark(
            ns_b,
            0,
            0,
            ExtmarkOpts::highlight(1, SpanStyle::new().bold(), SpanMeta::default()),
        );
        buf.clear_namespace(ns_a, 0, usize::MAX);
        assert_eq!(buf.extmarks(ns_a).len(), 0);
        assert_eq!(buf.extmarks(ns_b).len(), 1);
    }

    struct StubParser {
        calls: std::sync::Mutex<Vec<(String, u16)>>,
        attach_calls: std::sync::Mutex<u32>,
    }

    impl StubParser {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::Mutex::new(Vec::new()),
                attach_calls: std::sync::Mutex::new(0),
            })
        }

        fn call_log(&self) -> Vec<(String, u16)> {
            self.calls.lock().unwrap().clone()
        }

        fn attach_count(&self) -> u32 {
            *self.attach_calls.lock().unwrap()
        }
    }

    impl BufferParser for StubParser {
        fn parse(&self, buf: &mut Buffer, source: &str, width: u16) {
            self.calls.lock().unwrap().push((source.to_string(), width));
            buf.set_all_lines(vec![format!("{source}@{width}")]);
        }

        fn on_attach(&self, _buf: &mut Buffer) {
            *self.attach_calls.lock().unwrap() += 1;
        }
    }

    #[test]
    fn parser_runs_once_per_source_width() {
        let p = StubParser::new();
        let mut buf = make_buf().attach(p.clone());
        buf.set_source("x".into());
        assert!(buf.ensure_rendered_at(10));
        assert!(!buf.ensure_rendered_at(10));
        assert!(buf.ensure_rendered_at(20));
        buf.set_source("y".into());
        assert!(buf.ensure_rendered_at(20));
        assert_eq!(
            p.call_log(),
            vec![
                ("x".to_string(), 10),
                ("x".to_string(), 20),
                ("y".to_string(), 20),
            ]
        );
        assert_eq!(buf.get_line(0), Some("y@20"));
    }

    #[test]
    fn source_copy_follows_edits_across_renders_and_skipped_notifications() {
        let mut buf = make_buf().attach(StubParser::new());
        buf.set_source("a🦀b".into());
        let mut copy = buf.source().to_owned();
        let tick = buf.source_tick();
        buf.text_mut().replace_range(1..5, "界");
        buf.ensure_rendered_at(20);
        buf.update_source_copy(tick, &mut copy);
        assert_eq!(copy, "a界b");
        let tick = buf.source_tick();
        buf.text_mut().insert(0, 'é');
        buf.text_mut().insert(3, 'λ');
        buf.update_source_copy(tick, &mut copy);
        assert_eq!(copy, "éaλ界b");
    }

    #[test]
    fn source_tick_tracks_text_and_attachments_but_not_rendering() {
        let mut buf = make_buf().attach(StubParser::new());
        let empty_tick = buf.source_tick();
        buf.set_source("abc".into());
        let text_tick = buf.source_tick();
        assert_eq!(buf.text_mut().as_str(), "abc");
        assert_eq!(buf.source_tick(), text_tick);
        assert_ne!(text_tick, empty_tick);
        buf.set_source("abc".into());
        assert_eq!(buf.source_tick(), text_tick);
        assert!(buf.ensure_rendered_at(10));
        assert!(buf.ensure_rendered_at(20));
        let ns = buf.create_namespace("decoration");
        buf.set_extmark(
            ns,
            0,
            0,
            ExtmarkOpts::highlight(1, SpanStyle::new().bold(), SpanMeta::default()),
        );
        assert_eq!(buf.source_tick(), text_tick);
        let image = Attachment::image("7.png".into(), "data:7".into());
        buf.text_mut().insert_marker(1, image.clone());
        let attachment_tick = buf.source_tick();
        assert_ne!(attachment_tick, text_tick);
        assert_eq!(buf.attachments, vec![image]);
        buf.text_mut()
            .replace_range(1..1 + ATTACHMENT_MARKER.len_utf8(), "");
        assert_ne!(buf.source_tick(), attachment_tick);
        assert!(buf.attachments.is_empty());
        assert_eq!(buf.source(), "abc");
        let edit_tick = buf.source_tick();
        let mut source = buf.text_mut();
        source.insert_str(0, "界");
        assert_ne!(buf.source_tick(), edit_tick);
    }

    #[test]
    fn attachment_at_finds_the_marker_starting_at_a_byte() {
        let mut buf = Buffer::new(BufId(1), BufCreateOpts::default());
        buf.text_mut().insert_str(0, "a界b");
        let (seven, nine) = (
            Attachment::image("7.png".into(), "data:7".into()),
            Attachment::image("9.png".into(), "data:9".into()),
        );
        buf.text_mut().insert_marker(1, seven.clone());
        let second = 1 + ATTACHMENT_MARKER.len_utf8() + "界".len();
        buf.text_mut().insert_marker(second, nine.clone());
        assert_eq!(buf.attachment_at(1), Some(&seven));
        assert_eq!(buf.attachment_at(second), Some(&nine));
        assert_eq!(buf.attachment_at(0), None);
        assert_eq!(
            buf.attachment_at(2),
            Some(&seven),
            "mid-marker bytes snap back"
        );
        assert_eq!(buf.attachment_at(buf.source().len()), None);
    }

    #[test]
    fn setting_same_source_does_not_re_parse() {
        let p = StubParser::new();
        let mut buf = make_buf().attach(p.clone());
        buf.set_source("abc".into());
        buf.ensure_rendered_at(10);
        buf.set_source("abc".into());
        assert!(!buf.ensure_rendered_at(10));
        assert_eq!(p.call_log().len(), 1);
    }

    #[test]
    fn attaching_parser_invalidates_render_cache_and_fires_on_attach() {
        let first = StubParser::new();
        let mut buf = make_buf().attach(first.clone());
        assert_eq!(first.attach_count(), 1);
        buf.set_source("s".into());
        buf.ensure_rendered_at(10);
        let second = StubParser::new();
        buf.set_parser(second.clone());
        assert_eq!(second.attach_count(), 1);
        assert!(buf.ensure_rendered_at(10));
        assert_eq!(second.call_log().len(), 1);
    }

    fn identity_rows(starts: &[usize]) -> crate::coords::ProjectionMaps {
        crate::coords::ProjectionMaps::new(
            starts
                .iter()
                .map(|&source_start| crate::coords::RowProjection {
                    source_start,
                    restart: true,
                    expansions: Vec::new(),
                    ..Default::default()
                })
                .collect(),
        )
    }

    #[test]
    fn byte_at_display_pos_clamps_col_to_row_width_under_projection() {
        // A column past the end of row 0 must not run into row 1.
        let mut buf = make_buf();
        buf.set_all_lines(vec!["aaa".into(), "bbb".into()]);
        buf.set_source("aaa\nbbb".into());
        buf.set_projection_maps(identity_rows(&[0, 4]));
        // Click well past EOL on row 0 must land at end of "aaa", not in "bbb".
        assert_eq!(buf.byte_at_display_pos(0, 99), 3);
        // Click within row 0 still resolves normally.
        assert_eq!(buf.byte_at_display_pos(0, 1), 1);
        // Click within row 1.
        assert_eq!(buf.byte_at_display_pos(1, 1), 5);
    }

    #[test]
    fn byte_at_display_byte_pos_treats_columns_as_bytes() {
        let mut buf = make_buf();
        buf.set_all_lines(vec!["alpha ’ beta".into()]);

        assert_eq!(
            buf.byte_at_display_byte_pos(0, "alpha ’ ".len()),
            "alpha ’ ".len()
        );
        assert_eq!(
            buf.byte_at_display_byte_pos(0, "alpha ’".len() - 1),
            "alpha ".len(),
            "mid-codepoint columns snap to a UTF-8 boundary"
        );
    }

    #[test]
    fn projection_cursor_columns_are_terminal_cells() {
        // ProjectionMaps are indexed by display chars, but public cursor and
        // hit-test APIs speak terminal cells. Control bytes and wide chars use
        // the shared terminal-cell width oracle so viewport panning and hit
        // testing match the rendered grid.
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a\0日".into()]);
        buf.set_source("abc".into());
        buf.set_projection_maps(identity_rows(&[0]));

        assert_eq!(buf.display_cursor_pos(2), (0, 2));
        assert_eq!(buf.display_cursor_pos(3), (0, 4));
        assert_eq!(buf.display_byte_pos(3), (0, "a\0日".len()));
        assert_eq!(buf.byte_at_display_pos(0, 1), 1);
        assert_eq!(buf.byte_at_display_pos(0, 4), 3);
    }

    #[test]
    fn projected_cursor_after_control_stays_after_its_joined_glyph() {
        // The source breaks after a control, but its U+FFFD glyph joins the
        // following ZWJ into one display grapheme.
        let mut buf = make_buf();
        buf.set_all_lines(vec!["a\u{FFFD}\u{200d}b".into()]);
        buf.set_source("a\u{2}\u{200d}b".into());
        buf.set_projection_maps(identity_rows(&[0]));

        assert_eq!(buf.display_byte_pos(2), (0, "a\u{FFFD}\u{200d}".len()));
        assert_eq!(buf.display_cursor_pos(2), (0, 2));
        assert_eq!(buf.byte_at_display_pos(0, 2), "a\u{2}\u{200d}".len());
    }
}
