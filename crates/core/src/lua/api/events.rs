//! `smelt.events` - occurrence-oriented subscriptions over event signals. Use
//! this when there is no current value and plugin code only cares that
//! something happened. State signals belong to `smelt.signal` and are rejected
//! here. The host fires `ready`, `unload` and `prompt_submit` synchronously;
//! see `TuiApp::emit_generation_event`.

use crate::lua::doc::{record_alias, Tier};
use crate::lua::lua_type::{LuaAliasDecl, LuaCallback, LuaType, LuaTypeTuple, OneOrMany};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::LuaHandle;
use crate::lua::LuaShared;
use crate::signals::SignalKind;
use mlua::prelude::*;
use std::sync::Arc;

/// Lua-facing string type for event names.
#[derive(Clone, Debug)]
pub struct LuaEventName(pub String);

impl LuaType for LuaEventName {
    fn lua_type() -> String {
        record_alias(LuaAliasDecl {
            name: "smelt.events.Name",
            doc: "Name of an event. Open alias - plugin-defined event names are accepted alongside the built-in events listed here.",
            visibility: crate::lua::doc::ApiVisibility::Public,
            variants: crate::signals::builtin_event_names(),
            open: true,
        });
        "smelt.events.Name".into()
    }
}

impl LuaTypeTuple for LuaEventName {
    const ARITY: usize = 1;
    fn lua_param_list(param_names: &[&'static str]) -> String {
        let name = param_names.first().copied().unwrap_or("event");
        format!("{}: {}", name, <Self as LuaType>::lua_type())
    }
}

impl FromLua for LuaEventName {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let s: String = FromLua::from_lua(value, lua)?;
        Ok(LuaEventName(s))
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    use std::rc::Rc;

    let m = LuaMod::public(
        lua,
        smelt,
        "events",
        "Run a handler when something happens, such as `turn_start`, `tool_start` or `turn_complete`. It gets the payload and the event name. For state with a current value, use `smelt.signal`.\n\
         \n\
         `prompt_submit` fires when a message is accepted, not for commands or empty input. `kind` is `\"send\"` (now), `\"turn\"` (next turn) or `\"request\"` (steer), `empty` means that no text or attachment is left, and `modal` that a dialog is open.\n\
         \n\
         `ready` and `unload` mark the life of your config. Their handlers cannot yield.\n\
         \n\
         | Event | `payload.kind` | Fires |\n\
         | --- | --- | --- |\n\
         | `ready` | `\"launch\"`, `\"reload\"`, `\"cwd\"` | Once the config runs and the layout is there. After an error at launch, the launch `ready` never comes. |\n\
         | `unload` | `\"reload\"`, `\"cwd\"` | Just before a new config that loaded without error takes over. |\n\
         | `unload` | `\"exit\"` | After the UI closes, so `print` lands in the terminal. `payload.reason` is `\"quit\"`, `\"restart\"`, `\"switch\"` when the terminal goes on with another session, or `\"terminated\"`. |\n\
         \n\
         Use `unload` for what smelt cannot clean up itself, such as files a plugin wrote. Commands, keymaps, hooks, timers, tasks, windows and `smelt.process.spawn` children end on their own. In `unload`, new tasks and timers never run, and only `smelt.state.persistent` is saved.",
        Tier::Host,
    )?;

    {
        let shared = Arc::clone(shared);
        m.live_only_fn(
            "emit",
            "Publish `payload` for the custom event named `event`. Custom events are declared automatically on first emit. Only smelt publishes built-in events such as `turn_start` or `tool_end`, so passing a built-in event name raises an error.",
            &["event", "payload"],
            move |lua, (event, payload): (LuaEventName, mlua::Value)| -> LuaResult<()> {
                super::signal::require_kind(lua, &event.0, SignalKind::Event)?;
                if crate::signals::builtin_event_names().contains(&event.0.as_str()) {
                    return Err(LuaError::RuntimeError(format!(
                        "`{}` is a built-in event that only smelt publishes; emit a custom event such as `my_plugin:event`",
                        event.0
                    )));
                }
                let key = lua.create_registry_value(payload)?;
                let generation = shared.generation_id();
                crate::host::try_with_core(|core| {
                    if core.lua_generation != generation {
                        return;
                    }
                    core.signals.declare_if_missing_for_generation(
                        event.0.clone(),
                        SignalKind::Event,
                        crate::signals::EventStub,
                        generation,
                    );
                    core.signals
                        .emit_dyn(&event.0, Rc::new(crate::signals::LuaSignalValue {
                            key,
                            generation,
                        }));
                });
                Ok(())
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "on",
            "Register `handler(payload, event)` for the event named `event`, or for each event in a list of names: `on({ \"turn_start\", \"turn_end\" }, handler)`. Custom events are declared automatically before subscribing. Returns a `Reg` whose `:remove()` drops every subscription.",
            &["event", "handler"],
            move |lua,
                  (events, handler): (
                OneOrMany<LuaEventName>,
                LuaCallback<(mlua::Value, String), ()>,
            )|
                  -> LuaResult<LuaReg> {
                for event in &events.0 {
                    super::signal::require_kind(lua, &event.0, SignalKind::Event)?;
                }
                let generation = shared.generation_id();
                let names: Vec<String> = events.0.into_iter().map(|event| event.0).collect();
                super::signal::with_signals(lua, |signals| {
                    for name in &names {
                        signals.declare_if_missing_for_generation(
                            name.clone(),
                            SignalKind::Event,
                            crate::signals::EventStub,
                            generation,
                        );
                    }
                });
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                Ok(LuaReg::new(super::signal::subscription(lua, names, handle, generation)))
            },
        )?;
    }

    Ok(())
}
