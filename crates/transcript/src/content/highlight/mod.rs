//! Span-emitting renderers shared across the transcript and dialogs.

use std::sync::LazyLock;
use syntect::parsing::SyntaxSet;
use two_face::theme::{EmbeddedLazyThemeSet, EmbeddedThemeName};

pub mod diff;
pub mod inline;
pub(crate) mod sides;
pub(crate) mod source;
pub mod syntax;

/// How the highlight renderers paint the left margin / gutter.
///
/// The set is closed and exhaustive - each variant corresponds to a real consumer:
/// - `InlineLineNumbers` - paint a single ` N ` line-number column as text inside
///   the content area; the host window needs no gutter config. Used by transcript
///   tool blocks (`write_file`, `edit_file`, file/diff previews).
/// - `Stamped` - emits `SourceLine` metadata only; a host window with a
///   `LineNumberGutter` paints the actual column. Used by file-viewer panes
///   (`BufFormat::Code`) where the gutter belongs to the window chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterStyle {
    InlineLineNumbers,
    Stamped,
}

pub(super) static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
pub(super) static THEME_SET: LazyLock<two_face::theme::EmbeddedLazyThemeSet> =
    LazyLock::new(two_face::theme::extra);

/// Eagerly initialize syntect sets to avoid ~30ms deserialization cost on the first render.
pub fn warm_up_syntect() {
    let _perf = smelt_perf::perf::begin("warmup:syntect");
    LazyLock::force(&SYNTAX_SET);
    LazyLock::force(&THEME_SET);
}

/// Every syntax theme bundled by `two-face`, exposed with the exact names
/// accepted by `ThemeSpec.syntax`.
pub fn syntax_theme_names() -> impl Iterator<Item = &'static str> {
    EmbeddedLazyThemeSet::theme_names()
        .iter()
        .map(|theme| theme.as_name())
}

pub fn syntax_theme_name_is_valid(name: &str) -> bool {
    embedded_syntax_theme(name).is_some()
}

fn embedded_syntax_theme(name: &str) -> Option<EmbeddedThemeName> {
    EmbeddedLazyThemeSet::theme_names()
        .iter()
        .copied()
        .find(|theme| theme.as_name() == name)
}

/// Pick the requested syntax theme, falling back to the matching Monokai
/// dark/light palette when the colorscheme omits `syntax`.
pub(crate) fn syntax_theme(theme: &crate::theme::Theme) -> &'static syntect::highlighting::Theme {
    if let Some(name) = theme.syntax_theme() {
        if let Some(theme) = embedded_syntax_theme(name) {
            return &THEME_SET[theme];
        }
    }
    if theme.is_light() {
        &THEME_SET[EmbeddedThemeName::MonokaiExtendedLight]
    } else {
        &THEME_SET[EmbeddedThemeName::MonokaiExtended]
    }
}

pub use diff::{
    build_diff_ir, build_retained_diff_ir, measure_diff_ir, print_diff_ir, DiffIr,
    RetainedFileViewCache, SourceBlock,
};
pub use inline::{
    emit_inline_spans, inline_spans_width, lower_inline_event_lines, measure_markdown_table,
    parse_inline_spans, render_markdown_table, wrap_inline_spans, InlineOptions, InlineSpan,
    InlineStyle,
};
pub use syntax::{
    inline_syntax_spans, lang_to_ext, print_inline_syntax, print_syntax_file, render_code_block,
    render_code_block_range, syntax_ext, InlineSyntaxSpan,
};
