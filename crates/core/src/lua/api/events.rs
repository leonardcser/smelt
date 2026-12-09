//! `smelt.events` - occurrence-oriented subscriptions over event signals. Use
//! this when there is no current value and plugin code only cares that
//! something happened. State signals belong to `smelt.signal` and are rejected
//! here. The host fires the built-in `ready` and `unload` events of a Lua
//! generation synchronously; see `TuiApp::emit_generation_event`.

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
            classification: crate::lua::doc::ApiClassification::Supported,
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

    let m = LuaMod::supported(
        lua,
        smelt,
        "events",
        "Occurrence-oriented subscriptions for events such as `turn_start`, `tool_start`, and `turn_complete`. Events have no current value; handlers receive the payload and the event name. Use `smelt.signal` for state whose current value matters. Passing a state signal name to `smelt.events` raises an error.\n\n\
Two built-in events mark the life of a Lua generation. Every launch, `/reload` and cwd change loads a new generation from your config, and its module bodies subscribe again. Module bodies declare; handlers run effects. Both events run their handlers synchronously at that exact point, so handlers cannot yield, and smelt reports handler errors.\n\n\
`ready` fires after the generation commits, once its runtime state and layout are current. `payload.kind` is `\"launch\"` for the session's first generation, `\"reload\"` after `/reload` or an auto-reload, and `\"cwd\"` after a cwd change. If the config fails at launch, smelt runs only the bundled runtime, so the config's handlers never see the launch `ready` this session, even after a reload with the fix.\n\n\
`unload` fires once when the generation ends. On `/reload` or a cwd change (`payload.kind` is `\"reload\"` or `\"cwd\"`) it fires after the replacement loaded without error, just before it takes over; a replacement that fails to load leaves this generation running and `unload` unfired. At exit (`payload.kind` is `\"exit\"`) it fires after the TUI tears down, on graceful exit paths including handled interrupt and termination signals. `payload.reason` is then `\"quit\"` when the user quit, `\"restart\"` when `smelt.restart()` continues the session in a new process, and `\"terminated\"` when a signal or a lost terminal ended smelt; stdout is cooked so `print` lands in the terminal scrollback, and `smelt.session` still reads the session, e.g. `smelt.session.resume_argv()`. Use `unload` to release what smelt cannot dispose itself, such as processes or files a plugin started. Commands, keymaps, hooks, timers, tasks, subscriptions and Lua-owned windows end with the generation on their own. Window and layout changes an `unload` handler makes do not carry into the replacement, while toasts it raises do. Tasks and timers it starts never run. `smelt.state.persistent` writes it makes are saved, and the replacement reads them from its `ready` handlers on; plain `smelt.state` writes do not reach the next generation.",
        Tier::Host,
    )?;

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "new",
            "Declare an event named `event`. An existing event is left unchanged. `smelt.events.on` and `smelt.events.emit` also declare custom events automatically, so this is only needed when a plugin wants to document its event surface explicitly.",
            &["event"],
            move |_, event: LuaEventName| -> LuaResult<()> {
                super::signal::require_kind(&event.0, SignalKind::Event)?;
                let generation = shared.generation_id();
                crate::host::try_with_core(|core| {
                    core.signals.declare_if_missing_for_generation(
                        event.0,
                        SignalKind::Event,
                        crate::signals::EventStub,
                        generation,
                    );
                });
                Ok(())
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.live_only_fn(
            "emit",
            "Publish `payload` for the custom event named `event`. Custom events are declared automatically on first emit. Only smelt publishes built-in events such as `turn_start` or `tool_end`, so passing a built-in event name raises an error.",
            &["event", "payload"],
            move |lua, (event, payload): (LuaEventName, mlua::Value)| -> LuaResult<()> {
                super::signal::require_kind(&event.0, SignalKind::Event)?;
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
                    super::signal::require_kind(&event.0, SignalKind::Event)?;
                }
                let generation = shared.generation_id();
                let names: Vec<String> = events.0.into_iter().map(|event| event.0).collect();
                crate::host::try_with_core(|core| {
                    for name in &names {
                        core.signals.declare_if_missing_for_generation(
                            name.clone(),
                            SignalKind::Event,
                            crate::signals::EventStub,
                            generation,
                        );
                    }
                });
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                Ok(LuaReg::new(super::signal::subscription(names, handle, generation)))
            },
        )?;
    }

    Ok(())
}
