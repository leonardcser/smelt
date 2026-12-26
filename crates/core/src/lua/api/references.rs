//! `smelt.text.references`. Its rows have the same shape as those of the
//! transcript.
use crate::lua::lua_type::LuaType;
use crate::lua::{doc::Tier, module::LuaMod};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_transcript::content::references::{extract, Format, Reference, Target};

#[derive(Debug, LuaAlias)]
#[lua(
    name = "smelt.text.ReferenceKind",
    mirror = "smelt_transcript::content::references::Kind"
)]
pub enum Kind {
    Path,
    Name,
    Url,
    Email,
    Code,
}

#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.text.ReferenceFormat")]
enum TextFormat {
    Plain,
    Markdown,
}

/// Options of `smelt.text.references`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.text.ReferenceOpts")]
struct TextOptions {
    /// `markdown` also recognizes link destinations and inline identifiers. Defaults to `plain`.
    format: Option<TextFormat>,
    /// Maximum number of results, default 256.
    limit: Option<usize>,
}

/// A row documented as `smelt.text.Reference` in `bootstrap/async.lua`.
struct ReferenceRow(LuaTable);

impl LuaType for ReferenceRow {
    fn lua_type() -> String {
        "smelt.text.Reference".into()
    }
}

impl IntoLua for ReferenceRow {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        self.0.into_lua(lua)
    }
}

/// The fields every reference has.
pub fn row(lua: &Lua, r: Reference) -> LuaResult<LuaTable> {
    let t = lua.create_table_with_capacity(0, 9)?;
    t.raw_set("text", r.text)?;
    t.raw_set("kind", Kind::from(r.target.kind()))?;
    t.raw_set("start_byte", r.range.start)?;
    t.raw_set("end_byte", r.range.end)?;
    t.raw_set("inline_code", r.inline_code)?;
    match r.target {
        Target::Path { path, line, column } => {
            t.raw_set("path", path)?;
            t.raw_set("line", line)?;
            t.raw_set("column", column)?;
        }
        Target::Url {
            host,
            has_query,
            has_fragment,
        } => {
            t.raw_set("host", host)?;
            t.raw_set("has_query", has_query)?;
            t.raw_set("has_fragment", has_fragment)?;
        }
        _ => {}
    }
    Ok(t)
}

pub(super) fn register(lua: &Lua, smelt: &LuaTable) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("text")?, "smelt.text", Tier::Host);
    m.fn_(
        "references",
        "Recognize paths, filenames, domains, HTTP(S) links and email addresses without opening files. URLs with credentials are skipped. Filter `has_query` and `has_fragment` before displaying links in pickers.",
        &["text", "opts"],
        |lua, (text, opts): (String, Option<TextOptions>)| -> LuaResult<Vec<ReferenceRow>> {
            let opts = opts.unwrap_or_default();
            let format = match opts.format {
                None | Some(TextFormat::Plain) => Format::Plain,
                Some(TextFormat::Markdown) => Format::Markdown,
            };
            extract(&text, format, opts.limit.unwrap_or(256))
                .into_iter()
                .map(|reference| row(lua, reference).map(ReferenceRow))
                .collect()
        },
    )
}
