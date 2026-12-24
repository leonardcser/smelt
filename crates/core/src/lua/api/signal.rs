//! `smelt.signal` - named reactive values. `smelt.signal.get(name)` reads the
//! current value, `smelt.signal.set(name, value)` publishes a new value,
//! `smelt.signal.on(name, handler)` observes changes, and
//! `smelt.signal.new(name, initial)` declares a new signal. `on` returns a
//! `Reg` userdata whose `:remove()` drops the subscription. Named access to an
//! event belongs to `smelt.events` and is rejected here.

use crate::lua::doc::{record_alias, Tier};
use crate::lua::lua_type::{LuaAliasDecl, LuaCallback, LuaType, LuaTypeTuple, OneOrMany};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::LuaHandle;
use crate::lua::LuaShared;
use crate::signals::{SignalKind, Signals};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::sync::Arc;

/// State signals that bundled Lua declares.
const BUNDLED_SIGNALS: [&str; 3] = ["goal", "notification_visible", "prompt_suggestion"];

/// Lua-facing string type for signal names. Renders as
/// `string | "vim_mode" | "mode" | ...` in the generated LuaCATS so
/// plugin authors get autocomplete for the well-known runtime signals while
/// custom names declared via `smelt.signal.new` still type-check.
#[derive(Clone, Debug)]
pub struct LuaSignalName(pub String);

impl LuaType for LuaSignalName {
    fn lua_type() -> String {
        record_alias(LuaAliasDecl {
            name: "smelt.signal.Name",
            doc: "Name of a state signal. Open alias - plugin-defined signals declared via `smelt.signal.new` are accepted alongside the well-known runtime signals listed here.",
            visibility: crate::lua::doc::ApiVisibility::Public,
            variants: {
                let mut names = crate::signals::builtin_state_names();
                names.extend(BUNDLED_SIGNALS);
                names.sort_unstable();
                names
            },
            open: true,
        });
        "smelt.signal.Name".into()
    }
}

impl LuaTypeTuple for LuaSignalName {
    const ARITY: usize = 1;
    fn lua_param_list(param_names: &[&'static str]) -> String {
        let name = param_names.first().copied().unwrap_or("name");
        format!("{}: {}", name, <Self as LuaType>::lua_type())
    }
}

impl FromLua for LuaSignalName {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let s: String = FromLua::from_lua(value, lua)?;
        Ok(LuaSignalName(s))
    }
}

impl IntoLua for LuaSignalName {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        IntoLua::into_lua(self.0, lua)
    }
}

impl std::ops::Deref for LuaSignalName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// Options accepted by `smelt.signal.new`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.signal.NewOpts")]
struct SignalOpts {
    /// Who writes the signal: `session`, for what every UI of the session shares, or `ui` (default).
    home: Option<String>,
}

/// `handler(value, previous, name)` for a state signal.
type SignalHandler = LuaCallback<(mlua::Value, mlua::Value, String), ()>;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    use crate::signals::LuaSignalValue;

    let m = LuaMod::public(
        lua,
        smelt,
        "signal",
        "Named reactive values. `smelt.signal.get(name)` reads the current value, `smelt.signal.set(name, value)` publishes a new value, `smelt.signal.on(name, handler)` observes changes, and `smelt.signal.new(name, initial)` declares a new signal. Occurrences such as `turn_start` are events, not signals: use `smelt.events.on` for them. Handlers of both take the value first and the name last. Passing an event name to `smelt.signal.get`, `set`, `on` or `new` raises an error, and so does using `set` or `on` on a name that was never declared.",
        Tier::Host,
    )?;

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "get",
            "Return the current value of signal `name`, or `nil` when the signal is not declared. While a generation loads, a signal it declared reads as the initial value it declared.",
            &["name"],
            move |lua, name: LuaSignalName| -> LuaResult<mlua::Value> {
                signal_get(lua, &name.0, shared.generation_id())
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.live_only_fn(
            "set",
            "Publish `value` for signal `name`. Unavailable while a generation loads: declare the starting value with `smelt.signal.new` in a module body, and publish from hooks and callbacks.",
            &["name", "value"],
            move |lua, (name, value): (LuaSignalName, mlua::Value)| -> LuaResult<()> {
                require_declared_state(lua, &name.0)?;
                signal_set(lua, &name.0, value, shared.generation_id())
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "on",
            "Register `handler(value, previous, name)` for signal `name`, or for each signal in a list of names: `on({ \"model\", \"mode\" }, handler)`. Returns a `Reg` whose `:remove()` drops every subscription.",
            &["name", "handler"],
            move |lua,
                  (names, handler): (OneOrMany<LuaSignalName>, SignalHandler)|
                  -> LuaResult<LuaReg> {
                for name in &names.0 {
                    require_declared_state(lua, name)?;
                }
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                let names = names.0.into_iter().map(|name| name.0).collect();
                Ok(LuaReg::new(subscription(lua, names, handle, shared.generation_id())))
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        // Source Regs own this shared subscription, not the factory that happens
        // to attach its first source. The last source removes it.
        m.private_fn(
            "on_shared",
            &["name", "handler"],
            move |lua, (name, handler): (LuaSignalName, LuaCallback<(mlua::Value, mlua::Value), ()>)| {
                require_declared_state(lua, &name.0)?;
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                Ok(LuaReg::unscoped(subscription(lua, vec![name.0], handle, shared.generation_id())))
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "new",
            "Declare a signal named `name` with `initial` as its starting value. No-op if the signal already exists. With `opts.home = \"session\"` the session writes it, and every UI that shows the session reads the same value, on any machine. Its values must be plain data, and `smelt.signal.set` raises an error in a UI elsewhere.",
            &["name", "initial", "opts"],
            move |lua, (name, initial, opts): (LuaSignalName, mlua::Value, Option<SignalOpts>)| -> LuaResult<()> {
                require_kind(lua, &name.0, SignalKind::State)?;
                let opts = opts.unwrap_or_default();
                let of_session = crate::lua::options::home_is_session(
                    opts.home.as_deref(),
                    false,
                    "signal.new",
                )?;
                let key = lua.create_registry_value(initial)?;
                let generation = shared.generation_id();
                with_signals(lua, |signals| {
                    let declared = name.0.clone();
                    signals.declare_if_missing_for_generation(
                        name.0,
                        SignalKind::State,
                        LuaSignalValue { key, generation },
                        generation,
                    );
                    if of_session {
                        signals.belongs_to_session(&declared);
                    }
                });
                Ok(())
            },
        )?;
    }

    Ok(())
}

/// During headless startup the VM owns the declarations until Core is built.
pub(super) fn with_signals<T>(lua: &Lua, f: impl FnOnce(&mut Signals) -> T) -> Option<T> {
    if crate::host::host_access_active() {
        crate::host::try_with_core(|core| f(&mut core.signals))
    } else {
        lua.app_data_mut::<Signals>()
            .map(|mut staged| f(&mut staged))
    }
}

/// Subscribe one handler to every name in `names`; the returned undo drops
/// every subscription.
pub(super) fn subscription(
    lua: &Lua,
    names: Vec<String>,
    handle: LuaHandle,
    generation: u64,
) -> impl FnOnce() -> bool + 'static {
    let handler = crate::signals::SubscriberKind::Lua(std::rc::Rc::new(handle));
    let subscribed = with_signals(lua, |signals| {
        names
            .into_iter()
            .filter_map(|name| {
                let id =
                    signals.subscribe_kind_for_generation(&name, handler.clone(), generation)?;
                Some((name, id))
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    let lua = lua.weak();
    move || {
        let Some(lua) = lua.try_upgrade() else {
            return false;
        };
        with_signals(&lua, |signals| {
            subscribed.iter().fold(false, |removed, (name, id)| {
                signals.unsubscribe(name, *id) | removed
            })
        })
        .unwrap_or(false)
    }
}

fn kind_mismatch(name: &str, expected: SignalKind) -> LuaError {
    LuaError::RuntimeError(match expected {
        SignalKind::State => {
            format!("`{name}` is an event; use smelt.events.on / smelt.events.emit")
        }
        SignalKind::Event => {
            format!("`{name}` is a state signal; use smelt.signal.get / set / on")
        }
    })
}

/// Reject a name already declared as the other kind, pointing at the module that owns it.
/// Undeclared names pass: the caller decides what that means.
pub(super) fn require_kind(lua: &Lua, name: &str, expected: SignalKind) -> LuaResult<()> {
    match with_signals(lua, |signals| signals.kind(name)).flatten() {
        Some(actual) if actual != expected => Err(kind_mismatch(name, expected)),
        _ => Ok(()),
    }
}

/// Require `name` to be a declared state signal, so a typo fails loudly instead of leaving a
/// subscription that never fires or a write that is dropped.
fn require_declared_state(lua: &Lua, name: &str) -> LuaResult<()> {
    match with_signals(lua, |signals| signals.kind(name)) {
        Some(None) => Err(LuaError::RuntimeError(format!(
            "signal `{name}` is not declared; create it with smelt.signal.new(name, initial)"
        ))),
        Some(Some(SignalKind::Event)) => Err(kind_mismatch(name, SignalKind::State)),
        _ => Ok(()),
    }
}

fn signal_get(lua: &Lua, name: &str, generation: u64) -> LuaResult<mlua::Value> {
    match with_signals(lua, |signals| signals.get_state_lua(name, lua, generation)) {
        None => Ok(mlua::Value::Nil),
        Some(Ok(value)) => Ok(value),
        Some(Err(_)) => Err(kind_mismatch(name, SignalKind::State)),
    }
}

fn signal_set(lua: &Lua, name: &str, value: mlua::Value, generation: u64) -> LuaResult<()> {
    if with_signals(lua, |signals| signals.is_copy(name)) == Some(true) {
        return Err(LuaError::RuntimeError(format!(
            "signal `{name}` belongs to the session, which runs in another process"
        )));
    }
    let key = lua.create_registry_value(value)?;
    crate::host::try_with_core(|core| {
        if core.lua_generation == generation {
            core.signals.set_dyn(
                name,
                std::rc::Rc::new(crate::signals::LuaSignalValue { key, generation }),
            );
        }
    });
    Ok(())
}
