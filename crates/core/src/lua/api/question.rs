//! `smelt.question`: questions of the session, as data any UI can show. Its
//! public functions live in the bundled `bootstrap/question.lua` chunk.

use crate::host::{with_core, with_session};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::value;
use crate::questions::Question;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &LuaTable) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "question",
        "Ask the user something from a tool or plugin. A question is a name and plain data, so whichever UI shows the session can open its own dialog for it, on this machine or another. The first answer counts.",
        Tier::Host,
    )?;
    m.private_live_only_fn(
        "__open",
        &["name", "data", "task"],
        |lua, (name, data, task): (String, LuaValue, u64)| -> LuaResult<u64> {
            let data = value::to_json(lua, &data)?;
            with_core(|core| core.questions.open(Question { name, data, task }))
        },
    )?;
    m.private_live_only_fn("__close", &["id"], |_, id: u64| -> LuaResult<bool> {
        with_core(|core| core.questions.take(id).is_some())
    })?;
    m.private_live_only_fn(
        "__answer",
        &["request", "answer"],
        |lua, (request, answer): (String, LuaValue)| -> LuaResult<bool> {
            let answer = value::to_json(lua, &answer)?;
            Ok(with_session(|session| session.answer(&request, answer))?.is_ok())
        },
    )
}
