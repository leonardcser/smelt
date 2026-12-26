//! `smelt.text` - terminal-cell measurement and pure text formatting.
//! These helpers do not access live UI state.

use crate::lua::doc::{record_class, Tier};
use crate::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use crate::lua::module::LuaMod;
use crate::word_model::{prose_words, Prediction, WordModel};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_buffer::text::diff::{inline_diff, RunKind};
use smelt_buffer::{cell_width, text};
use smelt_transcript::content::width::{pad_left_to_cells, pad_right_to_cells, truncate_to_cells};

fn lossy_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn head_bytes(bytes: &[u8], max_bytes: usize) -> String {
    let s = lossy_utf8(bytes);
    text::grapheme_prefix(&s, max_bytes).to_string()
}

fn tail_bytes(bytes: &[u8], max_bytes: usize) -> String {
    let s = lossy_utf8(bytes);
    text::grapheme_suffix(&s, max_bytes).to_string()
}

/// Side of a text that a cut keeps.
#[derive(Clone, Copy, Debug, Default, LuaAlias)]
#[lua(name = "smelt.text.Keep")]
enum Keep {
    #[default]
    Head,
    Tail,
}

fn lua_string_lossy(s: mlua::LuaString) -> String {
    let bytes = s.as_bytes();
    lossy_utf8(bytes.as_ref())
}

/// Text from Lua with invalid UTF-8 replaced.
#[derive(Debug, Default)]
struct LossyText(String);

impl LuaType for LossyText {
    fn lua_type() -> String {
        "string".into()
    }
}

impl FromLua for LossyText {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        mlua::LuaString::from_lua(value, lua).map(|text| Self(lua_string_lossy(text)))
    }
}

/// Options of `smelt.text.truncate`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.text.TruncateOpts")]
struct TruncateOptions {
    /// Side to keep. Defaults to `head`.
    #[lua(default)]
    keep: Keep,
    /// Text put before a cut `tail`.
    #[lua(default)]
    prefix: LossyText,
    /// Text put after a cut `head`.
    #[lua(default)]
    suffix: LossyText,
}

/// Options of `smelt.text.wrap_prefixed`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.text.WrapOpts")]
struct WrapOpts {
    /// Prefix of the first row.
    #[lua(default)]
    prefix: String,
    /// Prefix of continuation rows. Defaults to spaces as wide as `prefix`.
    cont_prefix: Option<String>,
}

/// Side that padding keeps text on.
#[derive(Clone, Copy, Default, LuaAlias)]
#[lua(name = "smelt.text.Align")]
enum TextAlign {
    #[default]
    Left,
    Right,
    Center,
}

/// Options of `smelt.text.fit`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.text.FitOpts")]
struct FitOpts {
    /// Defaults to `left`.
    align: Option<TextAlign>,
    /// Text put after a cut. Defaults to `…`.
    suffix: Option<String>,
    /// Text that pads. Defaults to a space.
    fill: Option<String>,
    /// Pad short text to the full width. Defaults to true.
    pad: Option<bool>,
}

fn truncate_bytes(bytes: &[u8], max_bytes: usize, opts: &TruncateOptions) -> String {
    let truncated = bytes.len() > max_bytes;
    match opts.keep {
        Keep::Head => {
            let mut out = head_bytes(bytes, max_bytes);
            if truncated {
                out.push_str(&opts.suffix.0);
            }
            out
        }
        Keep::Tail => {
            let mut out = String::new();
            if truncated {
                out.push_str(&opts.prefix.0);
            }
            out.push_str(&tail_bytes(bytes, max_bytes));
            out
        }
    }
}

/// One run of `smelt.text.diff`.
struct LuaDiffRun(mlua::Table);

impl LuaType for LuaDiffRun {
    fn lua_type() -> String {
        record_class(LuaClassDecl {
            name: "smelt.text.DiffRun",
            visibility: crate::lua::doc::visibility_for_type("smelt.text.DiffRun"),
            doc: "A stretch of text both texts share, or that the new one deletes or inserts.",
            fields: vec![
                LuaClassField {
                    name: "op",
                    ty: "\"keep\"|\"delete\"|\"insert\"".into(),
                    optional: false,
                    doc: "Whether the text is kept, deleted from the old text or inserted.",
                },
                LuaClassField {
                    name: "text",
                    ty: "string".into(),
                    optional: false,
                    doc: "The text of the run.",
                },
            ],
        });
        "smelt.text.DiffRun".into()
    }
}

impl IntoLua for LuaDiffRun {
    fn into_lua(self, _: &Lua) -> LuaResult<mlua::Value> {
        Ok(mlua::Value::Table(self.0))
    }
}

pub struct LuaPrediction(pub Prediction);

impl IntoLua for LuaPrediction {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let row = lua.create_table_with_capacity(0, 2)?;
        row.raw_set("suffix", self.0.suffix)?;
        row.raw_set("confidence", self.0.confidence)?;
        Ok(LuaValue::Table(row))
    }
}

struct LuaWordModel(WordModel);

impl LuaType for LuaWordModel {
    fn lua_type() -> String {
        "smelt.text.WordModel".into()
    }
}

impl LuaUserData for LuaWordModel {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("observe", |_, model, text: LuaString| {
            model.0.observe(&text.to_str()?);
            Ok(())
        });
        methods.add_method("complete", |_, model, text: LuaString| {
            Ok(model.0.complete(&text.to_str()?).map(LuaPrediction))
        });
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "text",
        "Terminal-cell measurement and pure text formatting.",
        Tier::Host,
    )?;
    m.fn_(
        "width",
        "Return the visual column count of `s`. Lua's `#s` counts bytes; use this for sizing extmark ranges or computing column offsets so multi-byte and wide characters land correctly.",
        &["s"],
        |_, s: String| Ok(smelt_buffer::cell_width::text_width(s.as_str()) as u64),
    )?;
    m.fn_(
        "trim",
        "Remove leading and trailing whitespace from `s`.",
        &["s"],
        |_, s: mlua::LuaString| Ok(smelt_text::trim_whitespace(&s.to_string_lossy()).to_owned()),
    )?;
    m.fn_(
        "prose_words",
        "Return the prose words recognized by `word_model`, in source order with spelling and duplicates preserved. Strips surrounding punctuation and skips paths, numbers and mixed-case identifiers.",
        &["text"],
        |lua, text: LuaString| -> LuaResult<Vec<LuaString>> {
            let text = text.to_str()?;
            prose_words(&text).map(|word| lua.create_string(word)).collect()
        },
    )?;
    m.fn_(
        "word_model",
        "Create an empty, in-memory word model independent of prompt history. Both methods are synchronous. Feed it short samples of prose, not a dictionary or a whole document.",
        &[],
        |_, ()| Ok(LuaWordModel(WordModel::default())),
    )?;
    m.fn_(
        "frontmatter",
        "Split `---`-delimited YAML frontmatter from a markdown document. Returns `(frontmatter_table, body)`, or `(nil, content)` when no frontmatter is present.",
        &["content"],
        |lua, content: String| -> LuaResult<(mlua::Value, String)> {
            match crate::frontmatter::split(&content) {
                Some((fields, body)) => {
                    Ok((crate::lua::value::from_json(lua, &fields)?, body.to_string()))
                }
                None => Ok((mlua::Value::Nil, content)),
            }
        },
    )?;
    m.fn_(
        "diff",
        "Return the runs that turn `old` into `new`, in reading order, a deletion before the insertion that replaces it. Compares words, then narrows each replaced stretch to the graphemes that differ, so a fixed typo shows as its changed letters. The kept and deleted runs rebuild `old`; the kept and inserted runs rebuild `new`.",
        &["old", "new"],
        |lua, (old, new): (String, String)| -> LuaResult<Vec<LuaDiffRun>> {
            inline_diff(&old, &new)
                .into_iter()
                .map(|run| {
                    let table = lua.create_table()?;
                    let op = match run.kind {
                        RunKind::Keep => "keep",
                        RunKind::Delete => "delete",
                        RunKind::Insert => "insert",
                    };
                    table.set("op", op)?;
                    table.set("text", run.text)?;
                    Ok(LuaDiffRun(table))
                })
                .collect()
        },
    )?;
    m.fn_(
        "line_count",
        "Return the number of lines in `s`. Counts `\\n` separators and adds one if the last line is unterminated; an empty string returns `0`. Matches the line count users see in a renderer that splits on `\\n` without dropping the trailing partial line.",
        &["s"],
        |_, s: String| {
            if s.is_empty() {
                return Ok(0u64);
            }
            let newlines = s.bytes().filter(|b| *b == b'\n').count() as u64;
            let trailing = u64::from(!s.ends_with('\n'));
            Ok(newlines + trailing)
        },
    )?;
    m.fn_(
        "sanitize_utf8",
        "Return `s` as valid UTF-8, replacing malformed byte sequences with the Unicode replacement character. Useful when a Lua string came from raw bytes; prefer `smelt.text.truncate` when shortening text.",
        &["s"],
        |_, s: mlua::LuaString| {
            let bytes = s.as_bytes();
            Ok(lossy_utf8(bytes.as_ref()))
        },
    )?;
    m.fn_(
        "slugify",
        "Lowercase `s`, replace non-alphanumeric runs with `-`, drop empty segments. Same algorithm the title plugin uses for fallback slugs.",
        &["s"],
        |_, s: String| Ok(smelt_buffer::text::slugify(&s)),
    )?;
    m.fn_(
        "truncate",
        "Return a valid UTF-8 string shortened to a byte budget. By default keeps the head: `truncate(s, n)`. `opts` is `{ keep = \"head\"|\"tail\", prefix?, suffix? }`: `suffix` is appended after a truncated head and `prefix` placed before a truncated tail; use `{ keep = \"tail\" }` for recent-message snippets. For display width rather than bytes, use `smelt.text.fit`. Lua string slicing is byte-based and can split Unicode text; this function keeps complete grapheme clusters and also accepts already-invalid Lua byte strings.",
        &["s", "max_bytes", "opts"],
        |_, (s, max_bytes, opts): (mlua::LuaString, usize, Option<TruncateOptions>)| -> LuaResult<String> {
            let bytes = s.as_bytes();
            let opts = opts.unwrap_or_default();
            Ok(truncate_bytes(bytes.as_ref(), max_bytes, &opts))
        },
    )?;
    m.fn_(
        "wrap_prefixed",
        "Wrap `text` into rows with `opts.prefix` on the first row and `opts.cont_prefix` on continuation rows. Prefer word boundaries, omitting the separating space at a wrap; oversized words split only between graphemes. Explicit newlines start continuation rows. Uses terminal-cell width and returns an array of strings. `width = 0` disables width-based breaks, but still splits explicit newlines and preserves empty lines.",
        &["text", "width", "opts"],
        |_,
         (text, width, opts): (String, usize, Option<WrapOpts>)|
         -> LuaResult<Vec<String>> {
            let WrapOpts { prefix, cont_prefix } = opts.unwrap_or_default();
            let cont_prefix =
                cont_prefix.unwrap_or_else(|| " ".repeat(cell_width::text_width(&prefix)));
            Ok(smelt_buffer::wrap::wrap_prefixed(&prefix, &text, &cont_prefix, width))
        },
    )?;
    m.private_fn(
        "tail_cells",
        &["text", "width"],
        |lua, (s, width): (LuaString, usize)| {
            let s = s.to_str()?;
            let mut start = s.len();
            let mut remaining = width;
            for (i, grapheme) in cell_width::grapheme_indices(&s).rev() {
                let Some(left) = remaining.checked_sub(cell_width::text_width(grapheme)) else {
                    break;
                };
                remaining = left;
                start = i;
            }
            lua.create_string(text::slice(&s, start..s.len()))
        },
    )?;
    m.fn_(
        "fit",
        "Fit `s` into `width` display cells: truncate when too long and pad when too short, so the result is exactly `width` cells. Handles multi-byte and wide characters.",
        &["s", "width", "opts"],
        |_, (s, width, opts): (String, usize, Option<FitOpts>)| -> LuaResult<String> {
            let opts = opts.unwrap_or_default();
            let trimmed = truncate_to_cells(&s, width, opts.suffix.as_deref().unwrap_or("…"));
            if opts.pad == Some(false) {
                return Ok(trimmed);
            }
            let fill = opts.fill.unwrap_or_else(|| " ".into());
            // Zero-width fill would never close the gap; reject early.
            let fill_w = cell_width::text_width(fill.as_str());
            if fill_w == 0 {
                return Err(mlua::Error::RuntimeError(
                    "smelt.text.fit: fill must have non-zero display width".into(),
                ));
            }
            let body_width = cell_width::text_width(&trimmed);
            let gap = width.saturating_sub(body_width);
            let out = match opts.align.unwrap_or_default() {
                TextAlign::Right => pad_left_to_cells(&trimmed, &fill, width),
                TextAlign::Center => {
                    let with_left =
                        pad_left_to_cells(&trimmed, &fill, body_width + gap / 2);
                    pad_right_to_cells(&with_left, &fill, width)
                }
                TextAlign::Left => pad_right_to_cells(&trimmed, &fill, width),
            };
            debug_assert_eq!(cell_width::text_width(&out), width);
            Ok(out)
        },
    )?;
    m.fn_(
        "format_duration",
        "Format `ms` milliseconds as a short human-readable duration in whole seconds: `42s`, `3m 12s`, `1h 5m 0s`. Used by the prompt-bar working indicator; useful for any plugin surfacing elapsed time.",
        &["ms"],
        |_, ms: u64| -> LuaResult<String> {
            Ok(crate::utils::format_duration(ms / 1000))
        },
    )?;
    m.fn_(
        "format_tokens",
        "Format a raw token count as `1.2k`, `3.4m`, or the bare integer for values under 1000. Useful for compact statusline / banner displays.",
        &["n"],
        |_, n: u64| -> LuaResult<String> { Ok(protocol::format_tokens(n)) },
    )?;
    m.fn_(
        "format_cost",
        "Format a USD cost with precision that scales to the magnitude: `$0.0042` under one cent, `$0.123` under one dollar, `$1.23` otherwise. Mirrors the format the prompt bar uses for session cost.",
        &["usd"],
        |_, usd: f64| -> LuaResult<String> {
            Ok(if usd < 0.01 {
                format!("${:.4}", usd)
            } else if usd < 1.0 {
                format!("${:.3}", usd)
            } else {
                format!("${:.2}", usd)
            })
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_bytes_keeps_utf8_boundary_at_head() {
        let opts = TruncateOptions::default();
        assert_eq!(truncate_bytes("abc😀x".as_bytes(), 5, &opts), "abc");
        assert_eq!(truncate_bytes("abc😀x".as_bytes(), 7, &opts), "abc😀");
    }

    #[test]
    fn truncate_bytes_can_keep_tail() {
        let opts = TruncateOptions {
            keep: Keep::Tail,
            ..TruncateOptions::default()
        };
        assert_eq!(truncate_bytes("x😀abc".as_bytes(), 6, &opts), "abc");
        assert_eq!(truncate_bytes("x😀abc".as_bytes(), 7, &opts), "😀abc");
    }

    #[test]
    fn truncate_bytes_keeps_grapheme_clusters_atomic() {
        let head = TruncateOptions::default();
        let tail = TruncateOptions {
            keep: Keep::Tail,
            ..TruncateOptions::default()
        };

        assert_eq!(truncate_bytes("e\u{301}x".as_bytes(), 1, &head), "");
        assert_eq!(truncate_bytes("xe\u{301}".as_bytes(), 2, &tail), "");
        assert_eq!(truncate_bytes("👩\u{200d}💻x".as_bytes(), 8, &head), "");
        assert_eq!(truncate_bytes("x🇨🇦".as_bytes(), 4, &tail), "");
    }

    fn text_fixture(lua: &Lua) -> mlua::Table {
        let smelt = lua.create_table().unwrap();
        register(lua, &smelt).unwrap();
        smelt
    }

    #[test]
    fn lua_truncate_accepts_invalid_byte_strings() {
        let lua = Lua::new();
        let smelt = text_fixture(&lua);
        let text: mlua::Table = smelt.get("text").unwrap();
        let truncate: mlua::Function = text.get("truncate").unwrap();
        let invalid = lua.create_string([0xff, b'a']).unwrap();

        let out: String = truncate.call((invalid, 10usize, mlua::Value::Nil)).unwrap();
        assert_eq!(out, "\u{FFFD}a");
    }

    #[test]
    fn lua_truncate_supports_tail_option() {
        let lua = Lua::new();
        let smelt = text_fixture(&lua);
        lua.globals().set("smelt", smelt).unwrap();
        let out: String = lua
            .load("return smelt.text.truncate('x😀abc', 7, { keep = 'tail' })")
            .eval()
            .unwrap();
        assert_eq!(out, "😀abc");
    }

    #[test]
    fn lua_fit_without_padding_only_truncates() {
        let lua = Lua::new();
        let smelt = text_fixture(&lua);
        lua.globals().set("smelt", smelt).unwrap();
        let out: String = lua
            .load("return smelt.text.fit('hello world', 8, { pad = false }) .. '|' .. smelt.text.fit('hi', 8, { pad = false })")
            .eval()
            .unwrap();
        assert_eq!(out, "hello w…|hi");
    }

    #[test]
    fn wrap_prefixed_preserves_graphemes_crossing_prefix_boundaries() {
        for (prefix, text, width, first) in [
            ("e", "\u{301}x", 1, "e\u{301}"),
            ("9", "\u{fe0f}x", 2, "9\u{fe0f}"),
            ("👩", "\u{200d}💻x", 2, "👩\u{200d}💻"),
            ("🇨", "🇦x", 2, "🇨🇦"),
        ] {
            let rows = smelt_buffer::wrap::wrap_prefixed(prefix, text, "", width);
            assert_eq!(rows, vec![first, "x"], "{prefix:?} + {text:?}");
            assert!(
                rows.iter().all(|row| cell_width::text_width(row) <= width),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn lua_fit_is_exact_for_wide_and_boundary_joining_fill() {
        let lua = Lua::new();
        let smelt = text_fixture(&lua);
        let text: mlua::Table = smelt.get("text").unwrap();
        let fit: mlua::Function = text.get("fit").unwrap();

        for (body, fill, align) in [
            ("x", "中", "left"),
            ("9", "\u{fe0f} ", "left"),
            ("💻", "x\u{200d}", "right"),
            ("9", "\u{fe0f} ", "center"),
        ] {
            let opts = lua.create_table().unwrap();
            opts.set("fill", fill).unwrap();
            opts.set("align", align).unwrap();
            let out: String = fit.call((body, 5usize, opts)).unwrap();
            assert_eq!(cell_width::text_width(&out), 5, "{out:?}");
        }
    }

    #[test]
    fn lua_api_accepts_invalid_byte_strings() {
        let lua = Lua::new();
        let smelt = text_fixture(&lua);
        let text: mlua::Table = smelt.get("text").unwrap();
        let sanitize: mlua::Function = text.get("sanitize_utf8").unwrap();
        let invalid = lua.create_string([0xff, b'a']).unwrap();

        let out: String = sanitize.call(invalid).unwrap();
        assert_eq!(out, "\u{FFFD}a");
    }
}
