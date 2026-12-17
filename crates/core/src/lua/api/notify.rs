//! `smelt.notify` - notices for the user. Each call appends the full body to
//! the message log (`smelt.messages`) and lets the frontend show it: the TUI
//! as a one-line toast, headless on stderr, an editor over ACP in the chat.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use crate::messages::{MessageKind, Notice};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "notify",
        "Notices for the user. Each call appends the body to `smelt.messages` and shows a summary: a one-line toast above the prompt in the TUI, a line on stderr headless, and in the chat of an editor that runs smelt over ACP (warnings and errors only). The optional `source` arg tags the entry in `/messages` (defaults to `\"lua\"`).",
        Tier::Host,
    )?;
    for (name, kind, doc) in [
        (
            "error",
            MessageKind::Error,
            "Show an error notice and append the body to the message log. Pass `source` to tag the `/messages` entry (e.g. `\"upgrade\"`); defaults to `\"lua\"`.",
        ),
        (
            "warn",
            MessageKind::Warning,
            "Show a warning notice and append the body to the message log. Pass `source` to tag the `/messages` entry; defaults to `\"lua\"`.",
        ),
        (
            "info",
            MessageKind::Info,
            "Show an informational notice and append the body to the message log. Pass `source` to tag the `/messages` entry; defaults to `\"lua\"`.",
        ),
        (
            "success",
            MessageKind::Success,
            "Show a notice that an action finished, with a success mark, and append the body to the message log. Pass `source` to tag the `/messages` entry; defaults to `\"lua\"`.",
        ),
    ] {
        let shared = Arc::clone(shared);
        m.fn_(
            name,
            doc,
            &["msg", "source"],
            move |_, (body, source): (String, Option<String>)| -> LuaResult<()> {
                shared.notice(Notice {
                    kind,
                    source: source.unwrap_or_else(|| "lua".into()),
                    body,
                });
                Ok(())
            },
        )?;
    }
    Ok(())
}
