//! `smelt.html` - convert HTML to markdown or text, plus the web search
//! tool's DuckDuckGo results parser.

use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use smelt_tools::html;

/// Output of `smelt.html.convert`. `text` is the visible text only.
#[derive(Clone, Copy, Default, LuaAlias)]
#[lua(name = "smelt.html.Format")]
enum HtmlFormat {
    #[default]
    Markdown,
    Text,
}

/// Options of `smelt.html.convert`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.html.ConvertOpts")]
struct ConvertOpts {
    /// Defaults to `markdown`.
    format: Option<HtmlFormat>,
    /// URL that links resolve against.
    base: Option<String>,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "html",
        "Convert HTML documents to markdown or plain text.",
        Tier::Host,
    )?;
    m.fn_(
        "convert",
        "Convert the HTML document `source` to `{ title?, content, links }`. `links` lists the anchor targets.",
        &["source", "opts"],
        |lua, (source, opts): (String, Option<ConvertOpts>)| -> LuaResult<mlua::Table> {
            let ConvertOpts { format, base } = opts.unwrap_or_default();
            let base = base.as_deref();
            let (title, content, links) = match format.unwrap_or_default() {
                HtmlFormat::Markdown => {
                    let md = html::to_markdown(&source, base);
                    (md.title, md.content, md.links)
                }
                HtmlFormat::Text => (
                    html::title(&source),
                    html::to_text(&source),
                    html::links(&source, base),
                ),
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
