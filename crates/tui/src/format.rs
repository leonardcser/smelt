//! Buffer-parser registry.
//!
//! [`BufFormat`] enumerates every content kind a buffer can display.
//! An attached parser converts `source` into styled lines at a given width.
//! Callers must call `Buffer::ensure_rendered_at` with the content width
//! (after borders, padding, and scrollbar) before sampling for display.

use crate::smelt_edit::{Buffer, BufferParser};
use std::sync::Arc;

use smelt_core::theme::Theme;
use smelt_transcript::content::ansi::{emit_ansi_row, wrap_ansi_with_state, AnsiState};
use smelt_transcript::content::builder::render_into as render_into_buffer;
use smelt_transcript::content::builder::{wrapped_segments, LineBuilder};
use smelt_transcript::content::highlight::{
    build_diff_ir, lang_to_ext, print_diff_ir, print_syntax_file, GutterStyle,
};

/// Content kind a parser-backed buffer renders.
#[derive(Clone, Debug)]
pub(crate) enum BufFormat {
    /// Soft-wrapped plain text. Wrap continuations are marked for copy-friendly round-trips.
    Plain,
    /// Soft-wrapped terminal output whose ANSI SGR escapes become styles.
    Ansi,
    /// CommonMark-ish markdown with syntax-highlighted code blocks.
    Markdown,
    /// Syntax-highlighted source code. `lang` is a syntect language/extension token
    /// (`"bash"`, `"rust"`, `"py"`…). When `diff_base` is `Some`, the buffer renders
    /// as an inline diff between `diff_base` (pre-edit) and `source` (post-edit).
    Code {
        lang: String,
        diff_base: Option<String>,
    },
}

impl BufFormat {
    /// Resolve a mode from a Lua opts table. Recognised shapes:
    /// - `{ mode = "plain" }` / `{ mode = "ansi" }` / `{ mode = "markdown" }` / `{ mode = "md" }`
    /// - `{ mode = "code", lang = "bash", diff_base? }`
    pub(crate) fn from_lua_spec(mode: &str, opts: &mlua::Table) -> Result<Self, String> {
        match mode {
            "plain" => Ok(Self::Plain),
            "ansi" => Ok(Self::Ansi),
            "markdown" | "md" => Ok(Self::Markdown),
            "code" => {
                let lang: String = opts
                    .get("lang")
                    .map_err(|_| "buf.create mode=code requires lang".to_string())?;
                let diff_base: Option<String> = opts.get("diff_base").ok();
                Ok(Self::Code { lang, diff_base })
            }
            other => Err(format!("unknown buffer mode: {other}")),
        }
    }

    /// Wrap into a parser trait object for `Buffer::attach`.
    pub(crate) fn into_parser(self) -> Arc<dyn BufferParser> {
        Arc::new(ModeParser { mode: self })
    }
}

struct ModeParser {
    mode: BufFormat,
}

impl BufferParser for ModeParser {
    fn dependency_key(&self, _source: &str, theme: &Theme) -> u64 {
        theme.revision()
    }

    fn parse(&self, buf: &mut Buffer, source: &str, width: u16) {
        let theme = buf.theme().clone();
        let width = width.max(1);
        match &self.mode {
            BufFormat::Plain => {
                render_into_buffer(buf, width, &theme, |sink| render_plain(sink, source, width));
            }
            BufFormat::Ansi => {
                render_into_buffer(buf, width, &theme, |sink| render_ansi(sink, source, width));
            }
            BufFormat::Markdown => {
                render_into_buffer(buf, width, &theme, |sink| {
                    smelt_view::display_renderers::render_markdown_inner(
                        sink,
                        source,
                        width as usize,
                        false,
                    );
                });
            }
            BufFormat::Code {
                lang,
                diff_base: None,
            } => {
                render_into_buffer(buf, width, &theme, |sink| {
                    print_syntax_file(sink, source, lang);
                });
            }
            BufFormat::Code {
                lang,
                diff_base: Some(old),
            } => {
                render_into_buffer(buf, width, &theme, |sink| {
                    let diff = build_diff_ir(old, source, "", lang_to_ext(lang), old);
                    print_diff_ir(sink, &diff, GutterStyle::Stamped, 0, width, 0..usize::MAX);
                });
            }
        }
    }
}

fn render_plain(out: &mut LineBuilder, source: &str, width: u16) {
    let width = width.max(1) as usize;
    for line in source.lines() {
        emit_wrapped_line(out, line, width, |sink, segment| {
            sink.print(segment);
        });
    }
}

fn render_ansi(out: &mut LineBuilder, source: &str, width: u16) {
    let width = width.max(1) as usize;
    let mut state = AnsiState::default();
    for line in source.lines() {
        let line = line.replace('\t', "    ");
        let (spans, ranges, boundaries) = wrap_ansi_with_state(&line, width, &mut state);
        for (index, &(start, end)) in ranges.iter().enumerate() {
            if index > 0 {
                out.mark_soft_wrap_continuation();
            }
            emit_ansi_row(out, &spans, &boundaries, start, end);
            out.newline();
        }
    }
}

/// Soft-wrap `line` to `width` columns, calling `emit` for each segment.
/// Marks `source_text` on row 0 and `soft_wrapped` on continuations.
fn emit_wrapped_line<F>(out: &mut LineBuilder, line: &str, width: usize, mut emit: F)
where
    F: FnMut(&mut LineBuilder, &str),
{
    let wrapped = crate::smelt_edit::text::wrap_line(line, width);
    for segment in wrapped_segments(&wrapped) {
        segment.emit_with_source(out, line, |out, segment, _| emit(out, segment));
        out.newline();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smelt_edit::BufId;
    use crate::smelt_edit::{BufCreateOpts, Buffer};
    use smelt_core::style::{Color, Style};

    fn new_buf() -> Buffer {
        Buffer::new(BufId(1), BufCreateOpts::default())
    }

    #[test]
    fn plain_mode_soft_wraps_long_lines() {
        let mut buf = new_buf().attach(BufFormat::Plain.into_parser());
        buf.set_source("hello world this is a long line that must wrap".into());
        buf.ensure_rendered_at(10);
        assert!(
            buf.line_count() > 1,
            "expected plain formatter to soft-wrap long line, got {} line(s)",
            buf.line_count()
        );
        assert_eq!(
            buf.decoration_at(0).source_text.as_deref(),
            Some("hello world this is a long line that must wrap")
        );
        assert!(buf.decoration_at(1).soft_wrapped);
    }

    #[test]
    fn ansi_mode_styles_escapes_across_lines_and_wraps() {
        let mut buf = new_buf().attach(BufFormat::Ansi.into_parser());
        buf.set_source("\x1b[31mred\nstill red\x1b[0m plain words here".into());
        buf.ensure_rendered_at(12);
        assert_eq!(buf.get_line(0), Some("red"));
        assert_eq!(buf.get_line(1), Some("still red "));
        assert_eq!(buf.get_line(2), Some("plain words "));
        assert!(buf.decoration_at(2).soft_wrapped);
        assert!(!buf.highlights_at(0).is_empty());
        assert!(!buf.highlights_at(1).is_empty());
        assert!(buf.highlights_at(2).is_empty());
    }

    #[test]
    fn markdown_mode_renders_source() {
        let mut buf = new_buf().attach(BufFormat::Markdown.into_parser());
        buf.set_source("# Heading\n\nbody text".into());
        buf.ensure_rendered_at(40);
        assert!(buf.line_count() >= 2);
        assert_eq!(buf.decoration_at(0).source_text.as_deref(), Some("Heading"));
        assert_eq!(
            buf.decoration_at(0).external_source_text.as_deref(),
            Some("# Heading")
        );
    }

    #[test]
    fn code_diff_shows_the_lines_around_a_change() {
        let mut buf = new_buf().attach(
            BufFormat::Code {
                lang: "txt".into(),
                diff_base: Some("one\ntwo\nthree\nfour\n".into()),
            }
            .into_parser(),
        );
        buf.set_source("one\ntwo\nTHREE\nfour\n".into());
        buf.ensure_rendered_at(40);

        let rows: Vec<&str> = buf.lines().iter().map(|line| line.trim_end()).collect();
        assert_eq!(rows, ["  one", "  two", "- three", "+ THREE", "  four"]);
    }

    #[test]
    fn ensure_rendered_is_idempotent_at_same_width() {
        let mut buf = new_buf().attach(BufFormat::Plain.into_parser());
        buf.set_source("hi".into());
        assert!(buf.ensure_rendered_at(20));
        assert!(!buf.ensure_rendered_at(20));
    }

    #[test]
    fn ensure_rendered_reruns_on_width_change() {
        let mut buf = new_buf().attach(BufFormat::Plain.into_parser());
        buf.set_source("hello world".into());
        buf.ensure_rendered_at(20);
        let narrow_rendered = buf.ensure_rendered_at(5);
        assert!(narrow_rendered);
    }

    #[test]
    fn ensure_rendered_reruns_on_source_change() {
        let mut buf = new_buf().attach(BufFormat::Plain.into_parser());
        buf.set_source("v1".into());
        buf.ensure_rendered_at(40);
        buf.set_source("v2".into());
        assert!(buf.ensure_rendered_at(40));
        assert_eq!(buf.get_line(0), Some("v2"));
    }

    #[test]
    fn markdown_headings_follow_a_theme_change() {
        let mut buf = new_buf().attach(BufFormat::Markdown.into_parser());
        buf.set_source("# Heading".into());
        for color in [Color::Red, Color::Blue] {
            let mut theme = Theme::new();
            theme.set("SmeltHeading", Style::new().fg(color));
            buf.set_theme(Arc::new(theme));
            assert!(buf.ensure_rendered_at(40));
            let heading = buf.highlights_at(0)[0].hl;
            assert_eq!(buf.theme().resolve(heading).fg, Some(color));
        }
    }

    #[test]
    fn no_parser_is_noop() {
        let mut buf = new_buf();
        buf.set_source("ignored without a parser".into());
        assert!(!buf.ensure_rendered_at(40));
    }

    fn parse_mode(mode: &str) -> Result<BufFormat, String> {
        let lua = mlua::Lua::new();
        let tbl = lua.create_table().unwrap();
        BufFormat::from_lua_spec(mode, &tbl)
    }

    #[test]
    fn from_lua_spec_simple_keywords_resolve() {
        assert!(matches!(parse_mode("plain"), Ok(BufFormat::Plain)));
        assert!(matches!(parse_mode("ansi"), Ok(BufFormat::Ansi)));
        assert!(matches!(parse_mode("markdown"), Ok(BufFormat::Markdown)));
        assert!(matches!(parse_mode("md"), Ok(BufFormat::Markdown)));
        assert!(parse_mode("unknown").is_err());
    }

    #[test]
    fn from_lua_spec_code_requires_lang() {
        let lua = mlua::Lua::new();
        let tbl = lua.create_table().unwrap();
        assert!(BufFormat::from_lua_spec("code", &tbl).is_err());
        tbl.set("lang", "rust").unwrap();
        assert!(matches!(
            BufFormat::from_lua_spec("code", &tbl),
            Ok(BufFormat::Code { lang, diff_base: None }) if lang == "rust"
        ));
        tbl.set("diff_base", "old").unwrap();
        assert!(matches!(
            BufFormat::from_lua_spec("code", &tbl),
            Ok(BufFormat::Code { lang, diff_base: Some(base) }) if lang == "rust" && base == "old"
        ));
    }
}
