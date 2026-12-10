//! `smelt.html` - convert HTML to markdown or text, plus the web search
//! tool's DuckDuckGo results parser.

use mlua::prelude::*;

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::options::validate_keys;
use smelt_tools::html;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "html",
        "Convert HTML documents to markdown or plain text.",
        Tier::Host,
    )?;
    m.fn_(
        "convert",
        "Convert the HTML document `source` to `{ title?, content, links }`. `opts.format` is `\"markdown\"` (default) or `\"text\"` for the visible text only. `links` lists the anchor targets, resolved against `opts.base` when given.",
        &["source", "opts"],
        |lua, (source, opts): (String, Option<mlua::Table>)| -> LuaResult<mlua::Table> {
            let (format, base) = match &opts {
                Some(opts) => {
                    validate_keys(opts, &["format", "base"], "smelt.html.convert")?;
                    (
                        opts.get::<Option<String>>("format")?,
                        opts.get::<Option<String>>("base")?,
                    )
                }
                None => (None, None),
            };
            let (title, content, links) = match format.as_deref().unwrap_or("markdown") {
                "markdown" => {
                    let md = html::to_markdown(&source, base.as_deref());
                    (md.title, md.content, md.links)
                }
                "text" => (
                    html::title(&source),
                    html::to_text(&source),
                    html::links(&source, base.as_deref()),
                ),
                other => {
                    return Err(LuaError::external(format!(
                        "smelt.html.convert: unknown format {other:?}"
                    )))
                }
            };
            let out = lua.create_table()?;
            out.set("title", title)?;
            out.set("content", content)?;
            out.set("links", links)?;
            Ok(out)
        },
    )?;

    // For the web_search tool: rows of `{ title, link, description }` from a
    // DuckDuckGo HTML results page.
    m.private_fn(
        "__parse_ddg_results",
        &["source"],
        |lua, source: String| -> LuaResult<mlua::Table> {
            let results = html::parse_ddg_results(&source);
            let out = lua.create_table()?;
            for (i, r) in results.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("title", r.title)?;
                row.set("link", r.link)?;
                row.set("description", r.description)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;

    Ok(())
}
