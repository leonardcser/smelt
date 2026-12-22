//! Cell measurement for transcript renderers, including hosts without the TUI.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

pub fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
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
    Ok(())
}
