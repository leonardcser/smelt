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
        "Each notice adds its full body to `smelt.messages`. The optional `source` tags the entry in `/messages` (default `\"lua\"`). Headless prints a line on stderr; ACP forwards warnings and errors to the chat.\n\nThe TUI emits `notice` for every occurrence, even when history folds repeats. Handlers receive `{ kind, source, body, sticky, scope, operation?, session_id? }`. The bundled controller displays a one-line toast. Call `smelt.notify.toasts:remove()` to replace it with your own `smelt.events.on(\"notice\", handler)`. This does not change logging. `smelt.messages.append` only logs.\n\n`notice_invalidated` reports `{ scope, operation?, session_id? }` on workspace or session replacement, session loading (`session_loading`), turn start (`turn`), or recovery of a specific `operation`. Match both operation and session id for persistence errors. `docked_dialog` is a boolean state signal. `input_activity` fires before dispatch of non-Esc keys in the main UI.",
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
