//! `smelt.keymap` - global and scoped key bindings, keymap scopes and their
//! actions, and the layered help index. Chords and modes are canonicalized at
//! registration; unknown values raise immediately.

use crate::lua::LuaHandle;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::keymaps::{ActionSpec, Binding, DefaultKey, Effective, ScopeSpec, Target};
use smelt_core::lua::lua_type::LuaCallback;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::reg::LuaReg;
use smelt_core::lua::LuaShared;
use std::collections::HashMap;
use std::sync::Arc;

const MODES: &str = "\"n\"|\"i\"|\"v\"|\"\" or \"normal\"|\"insert\"|\"visual\"";

fn default_leader() -> String {
    "\\".to_string()
}

fn current_leader(shared: &Arc<LuaShared>) -> String {
    shared
        .keymap_leader
        .lock()
        .map(|leader| leader.clone())
        .unwrap_or_else(|_| default_leader())
}

fn canonical_chord(shared: &Arc<LuaShared>, api_name: &str, chord: &str) -> LuaResult<String> {
    let leader = current_leader(shared);
    crate::lua::canonicalize_chord_sequence_with_leader(chord, Some(&leader))
        .ok_or_else(|| LuaError::RuntimeError(format!("{api_name}: unknown chord `{chord}`")))
}

fn canonical_mode(api_name: &str, mode: &str) -> LuaResult<String> {
    crate::lua::normalize_mode(mode).ok_or_else(|| {
        LuaError::RuntimeError(format!(
            "{api_name}: unknown mode `{mode}` (expected {MODES})"
        ))
    })
}

fn valid_scope(api_name: &str, scope: &str) -> LuaResult<()> {
    if scope.is_empty() {
        return Err(LuaError::RuntimeError(format!(
            "{api_name}: scope name must not be empty"
        )));
    }
    Ok(())
}

/// Options of `smelt.keymap.set`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.keymap.SetOpts")]
struct SetOpts {
    /// Keymap scope of the binding. Defaults to global.
    scope: Option<String>,
    /// What the binding does, for help.
    description: Option<String>,
}

/// Options of `smelt.keymap.unset` and `smelt.keymap.list`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.keymap.ScopeOpts")]
struct ScopeOpts {
    /// Keymap scope. `unset` defaults to global, `list` to every scope.
    scope: Option<String>,
}

/// Options of `smelt.keymap.on_action`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.keymap.ActionOpts")]
struct ActionOpts {
    /// Run only when the scope's owner has no implementation of the action. Defaults to false.
    fallback: Option<bool>,
}

/// A default key of a scope: `{ mode, chord, action }`.
struct LuaScopeKey(String, String, String);

impl smelt_core::lua::lua_type::LuaType for LuaScopeKey {
    fn lua_type() -> String {
        "{ [1]: string, [2]: string, [3]: string }".into()
    }
}

impl FromLua for LuaScopeKey {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let [mode, chord, action] = <[String; 3]>::from_lua(value, lua)?;
        Ok(Self(mode, chord, action))
    }
}

/// Spec of `smelt.keymap.scope`.
#[derive(LuaOpts)]
#[lua(name = "smelt.keymap.ScopeSpec")]
struct LuaScopeSpec {
    /// What the scope is, for help.
    description: Option<String>,
    /// Declared scope to inherit actions and bindings from. The scope's own defaults and user bindings override inherited ones, and containers in the scope implement the inherited actions too.
    extends: Option<String>,
    /// One-line description of each action, by name.
    #[lua(default)]
    actions: HashMap<String, String>,
    /// Default keys as `{ mode, chord, action }` rows.
    #[lua(default)]
    keys: Vec<LuaScopeKey>,
}

/// A named scope, or `""` for the global scope.
fn scope_or_global(api_name: &str, scope: Option<String>) -> LuaResult<String> {
    match scope {
        Some(scope) => {
            valid_scope(api_name, &scope)?;
            Ok(scope)
        }
        None => Ok(String::new()),
    }
}

fn keymaps_mut<R>(
    shared: &Arc<LuaShared>,
    f: impl FnOnce(&mut smelt_core::lua::keymaps::Keymaps) -> R,
) -> Option<R> {
    shared.keymaps.lock().ok().map(|mut map| f(&mut map))
}

/// The chain of scopes around focus, or only the global scope outside an app.
fn focus_chain() -> Option<crate::app::lua_bridge::KeymapChain> {
    crate::lua::try_with_app(|app| app.keymap_chain())
}

pub(in crate::lua) fn run_action(
    lua: &Lua,
    shared: &LuaShared,
    action: &str,
    context: &[(&str, String)],
) -> LuaResult<bool> {
    let Some(chain) = focus_chain() else {
        return Ok(false);
    };
    let mut native = None;
    let result = smelt_core::lua::keymaps::run_action(
        lua,
        shared,
        &chain.frames(),
        action,
        context,
        &mut |frame, name| chain.action(frame, name, shared, |call| native = Some(call)),
    )?;
    if let Some(call) = native {
        crate::lua::with_app(|app| app.run_native_action_now(call))?;
    }
    Ok(result == smelt_core::lua::runtime::KeymapResult::Consumed)
}

fn row_table(lua: &Lua, scope: &str, row: &Effective<'_>) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    t.set("scope", scope)?;
    t.set("mode", row.mode)?;
    t.set("chord", crate::lua::display_chord_sequence(row.chord))?;
    if let Some(action) = row.action {
        t.set("action", action)?;
    }
    if let Some(desc) = row.description {
        t.set("description", desc)?;
    }
    t.set("source", row.source.name())?;
    Ok(t)
}

/// Parse a `smelt.keymap.scope` spec into actions and default keys.
fn parse_scope_spec(
    shared: &Arc<LuaShared>,
    name: &str,
    spec: LuaScopeSpec,
) -> LuaResult<ScopeSpec> {
    let api = "keymap.scope";
    let mut actions: Vec<ActionSpec> = spec
        .actions
        .into_iter()
        .map(|(name, description)| ActionSpec { name, description })
        .collect();
    let extends = spec.extends;
    let inherited: Vec<String> = extends
        .as_deref()
        .and_then(|parent| keymaps_mut(shared, |map| map.actions(parent)))
        .unwrap_or_default();
    let mut keys = Vec::new();
    for LuaScopeKey(mode, chord, action) in spec.keys {
        if !actions.iter().any(|spec| spec.name == action) && !inherited.contains(&action) {
            return Err(LuaError::RuntimeError(format!(
                "{api}: key `{chord}` of scope `{name}` runs undeclared action `{action}`"
            )));
        }
        keys.push(DefaultKey {
            mode: canonical_mode(api, &mode)?,
            chord: canonical_chord(shared, api, &chord)?,
            action,
        });
    }
    // Actions come in the order of their first default key, the order the
    // owner lists its keys in; actions without one follow by name.
    let rank = |action: &ActionSpec| {
        keys.iter()
            .position(|key| key.action == action.name)
            .unwrap_or(usize::MAX)
    };
    actions.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    Ok(ScopeSpec {
        description: spec.description,
        extends,
        actions,
        keys,
    })
}

/// Validate the whole scope before mounting a view or registering any callbacks.
pub(super) struct ScopeBinding {
    name: String,
    actions: Vec<(String, mlua::Function)>,
}

impl ScopeBinding {
    pub(super) fn parse(name: String, actions: Option<mlua::Table>) -> LuaResult<Self> {
        valid_scope("scope", &name)?;
        let mut functions = Vec::new();
        if let Some(actions) = actions {
            for pair in actions.pairs::<mlua::Value, mlua::Value>() {
                let (mlua::Value::String(action), mlua::Value::Function(func)) = pair? else {
                    return Err(LuaError::RuntimeError(format!(
                        "scope `{name}`: actions map names to functions"
                    )));
                };
                functions.push((action.to_str()?.to_string(), func));
            }
        }
        Ok(Self {
            name,
            actions: functions,
        })
    }

    pub(super) fn install(self, lua: &Lua, owner: crate::smelt_edit::ScopeOwner) -> LuaResult<()> {
        let shared = super::current_shared(lua)?;
        crate::lua::with_app(|app| {
            let mut ids = HashMap::with_capacity(self.actions.len());
            for (action, func) in self.actions {
                ids.insert(
                    action,
                    crate::lua::register_callback_handle(&shared, lua, func)?,
                );
            }
            crate::lua::ui_ops::set_scope(app, owner, self.name, ids);
            Ok(())
        })?
    }
}

pub(crate) fn install_scope(
    lua: &Lua,
    owner: crate::smelt_edit::ScopeOwner,
    name: String,
    actions: Option<mlua::Table>,
) -> LuaResult<()> {
    ScopeBinding::parse(name, actions)?.install(lua, owner)
}

pub(super) fn register(
    lua: &Lua,
    smelt_keymap: &mlua::Table,
    shared: &Arc<LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::own(
        lua,
        smelt_keymap.clone(),
        "smelt.keymap",
        "Key bindings, global or per keymap scope. A scope names a part of the UI, such as `\"diff\"` or `\"resume\"`: windows, dialogs and overlays declare the scope they belong to and implement its actions, and `keymap.scope` declares each scope's actions and default keys. Keys look up the scopes around focus innermost first, then global bindings. User bindings override a scope's defaults whatever the load order. Chords and modes are canonicalized at registration; unknown values raise immediately.",
        Tier::Host,
    );
    {
        let s = shared.clone();
        m.fn_(
            "leader",
            "Return the current `<leader>` expansion used when registering keymaps. Defaults to a single backslash (`\\`).",
            &[],
            move |_, ()| -> LuaResult<String> {
                Ok(crate::lua::display_chord_sequence(&current_leader(&s)))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "set_leader",
            "Set the `<leader>` expansion for subsequent keymap registrations. `leader` must be one canonicalizable key token, e.g. `<space>` or a single backslash (`\\`). Existing keymaps keep the expansion they were registered with.",
            &["leader"],
            move |_, leader: String| -> LuaResult<()> {
                let canonical = crate::lua::canonicalize_leader(&leader).ok_or_else(|| {
                    LuaError::RuntimeError(format!(
                        "keymap.set_leader: unknown leader `{leader}`"
                    ))
                })?;
                if let Ok(mut current) = s.keymap_leader.lock() {
                    *current = canonical;
                }
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        m.fn_(
            "timeout",
            "Expire chords starting with `key` after `ms` milliseconds from the first press. Applies across scopes. Replaces the previous timeout for this key. Without a timeout an unfinished chord waits until completed or cancelled.",
            &["key", "ms"],
            move |_, (key, ms): (String, u32)| -> LuaResult<LuaReg> {
                let key = canonical_chord(&s, "keymap.timeout", &key)?;
                if smelt_core::keymap::chord_tokens(&key).count() != 1 || ms == 0 {
                    return Err(LuaError::external("keymap.timeout expects a single key and a positive duration"));
                }
                let serial = keymaps_mut(&s, |map| map.set_prefix_timeout(key.clone(), ms));
                let shared = s.clone();
                Ok(LuaReg::new(move || {
                    serial.is_some_and(|id| keymaps_mut(&shared, |map| map.remove_prefix_timeout(&key, id)).unwrap_or(false))
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "scope",
            "Declare keymap scope `name`. Containers in the scope implement the actions (`win:scope`, `opts.scope` of overlays and dialogs). Declaring a scope again replaces its actions and defaults; user bindings stay.",
            &["name", "spec"],
            move |_, (name, spec): (String, LuaScopeSpec)| -> LuaResult<()> {
                valid_scope("keymap.scope", &name)?;
                let spec = parse_scope_spec(&s, &name, spec)?;
                keymaps_mut(&s, |map| map.declare(&name, spec))
                    .unwrap_or(Ok(()))
                    .map_err(|error| LuaError::RuntimeError(format!("keymap.scope: {error}")))
            },
        )?;
    }

    {
        let s = shared.clone();
        m.fn_(
            "on_action",
            "Intercept `action` in `scope` for both key presses and `keymap.run`. Handlers run newest first and receive `{ scope, action, mode }`. Only `false` passes control to the next handler or default action. Call `:remove()` to unregister.",
            &["scope", "action", "handler", "opts"],
            move |lua, (scope, action, handler, opts): (String, String, LuaCallback<mlua::Table, Option<bool>>, Option<ActionOpts>)| -> LuaResult<LuaReg> {
                valid_scope("keymap.on_action", &scope)?;
                if action.is_empty() {
                    return Err(LuaError::runtime("keymap.on_action: action must not be empty"));
                }
                let fallback = opts.and_then(|opts| opts.fallback).unwrap_or(false);
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                let serial = keymaps_mut(&s, |map| map.on_action(&scope, &action, handle, fallback))
                    .ok_or_else(|| LuaError::runtime("keymap lock poisoned"))?;
                let shared = s.clone();
                Ok(LuaReg::new(move || {
                    keymaps_mut(&shared, |map| map.remove_action_handler(&scope, serial)).unwrap_or(false)
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "set",
            "Bind `chord` in `mode` to `target`: a function, or with `opts.scope` the name of one of the scope's actions. `mode` is `\"n\"|\"i\"|\"v\"|\"t\"|\"\"` (or the long form `normal`/`insert`/`visual`/`terminal`). Bindings follow the mode of the focused surface: its Vim mode, or without Vim, Insert in a text input and Normal anywhere else. While keys go to a program (see `smelt.program`), the mode is Terminal, which `\"\"` leaves out: the program gets every key that is not bound in `\"t\"`. A function receives a context table with the binding's `scope`; returning `false` passes the key to what the binding overrides, such as the scope's default for the chord, then to the outer scopes. Binding the same `(scope, mode, chord)` again replaces it, and a scoped binding overrides that scope's default. Returns a `Reg` whose `:remove()` drops the binding.",
            &["mode", "chord", "target", "opts"],
            move |lua,
                  (mode, chord, target, opts): (
                String,
                String,
                mlua::Value,
                Option<SetOpts>,
            )|
                  -> LuaResult<LuaReg> {
                let api = "keymap.set";
                let mode = canonical_mode(api, &mode)?;
                let chord = canonical_chord(&s, api, &chord)?;
                let SetOpts { scope, description } = opts.unwrap_or_default();
                let scope = scope_or_global(api, scope)?;
                let target = match target {
                    mlua::Value::Function(func) => Target::Handler(LuaHandle::from_func(lua, func)?),
                    mlua::Value::String(action) if !scope.is_empty() => {
                        Target::Action(action.to_str()?.to_string())
                    }
                    mlua::Value::String(_) => {
                        return Err(LuaError::RuntimeError(format!(
                            "{api}: an action target needs `opts.scope`"
                        )))
                    }
                    other => {
                        return Err(LuaError::RuntimeError(format!(
                            "{api}: target must be a function or an action name, got {}",
                            other.type_name()
                        )))
                    }
                };
                let serial = keymaps_mut(&s, |map| {
                    map.set(&scope, &mode, &chord, Binding { target, description })
                });
                let s_for_reg = s.clone();
                Ok(LuaReg::new(move || {
                    serial.is_some_and(|serial| {
                        keymaps_mut(&s_for_reg, |map| map.remove_set(&scope, &mode, &chord, serial))
                            .unwrap_or(false)
                    })
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "unset",
            "Drop the binding for `chord` in `mode`. With `opts.scope`, also hide that scope's default for the chord until a later `set`. `mode` accepts the same forms as `set`. Returns `true` if a binding was removed or hidden.",
            &["mode", "chord", "opts"],
            move |_, (mode, chord, opts): (String, String, Option<ScopeOpts>)| -> LuaResult<bool> {
                let api = "keymap.unset";
                let mode = canonical_mode(api, &mode)?;
                let chord = canonical_chord(&s, api, &chord)?;
                let scope = scope_or_global(api, opts.unwrap_or_default().scope)?;
                Ok(keymaps_mut(&s, |map| {
                    if scope.is_empty() {
                        return map.remove(&scope, &mode, &chord);
                    }
                    let bound = map
                        .effective(&scope)
                        .iter()
                        .any(|row| row.chord == chord && (row.mode == mode || row.mode.is_empty()));
                    map.set(
                        &scope,
                        &mode,
                        &chord,
                        Binding {
                            target: Target::Disabled,
                            description: None,
                        },
                    );
                    bound
                })
                .unwrap_or(false))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "list",
            "Return effective bindings as `{ scope, mode, chord, action?, description?, source }` rows sorted by scope, mode and chord. `scope` is `\"\"` for global bindings and `source` is `\"default\"` or `\"user\"`. `mode` is the canonical short form and `chord` the display form.",
            &["opts"],
            move |lua, opts: Option<ScopeOpts>| -> LuaResult<mlua::Table> {
                let only = opts.and_then(|opts| opts.scope);
                let out = lua.create_table()?;
                let Ok(map) = s.keymaps.lock() else {
                    return Ok(out);
                };
                let mut scopes: Vec<String> = std::iter::once(String::new())
                    .chain(map.scopes().map(|(name, _)| name.to_string()))
                    .collect();
                scopes.extend(map.user_scopes());
                scopes.sort();
                scopes.dedup();
                let mut index = 0;
                for scope in scopes.iter().filter(|scope| only.as_ref().is_none_or(|only| only == *scope)) {
                    for row in map.effective(scope) {
                        index += 1;
                        out.set(index, row_table(lua, scope, &row)?)?;
                    }
                }
                Ok(out)
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "scopes",
            "Return declared keymap scopes as `{ name, description?, extends?, actions = { { name, description, keys } } }` rows sorted by name. `actions` lists the scope's own actions, in the order of their first default key, then the actions without one by name. `keys` lists the display chords that run the action now, user bindings included.",
            &[],
            move |lua, ()| -> LuaResult<mlua::Table> {
                let out = lua.create_table()?;
                let Ok(map) = s.keymaps.lock() else {
                    return Ok(out);
                };
                for (i, (name, spec)) in map.scopes().enumerate() {
                    let effective = map.effective(name);
                    let row = lua.create_table()?;
                    row.set("name", name)?;
                    row.set("description", spec.description.as_deref())?;
                    row.set("extends", spec.extends.as_deref())?;
                    let actions = lua.create_table()?;
                    for (j, action) in spec.actions.iter().enumerate() {
                        let entry = lua.create_table()?;
                        entry.set("name", action.name.as_str())?;
                        entry.set("description", action.description.as_str())?;
                        let keys = lua.create_table()?;
                        for (k, key) in effective
                            .iter()
                            .filter(|row| row.action == Some(action.name.as_str()))
                            .enumerate()
                        {
                            keys.set(k + 1, crate::lua::display_chord_sequence(key.chord))?;
                        }
                        entry.set("keys", keys)?;
                        actions.set(j + 1, entry)?;
                    }
                    row.set("actions", actions)?;
                    out.set(i + 1, row)?;
                }
                Ok(out)
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "key_for",
            "Return the display chord that runs `action` of `scope` in `mode` (default Normal), preferring user bindings, then the shortest chord. Nil when no key runs it. Use it for hints, so they show the user's keys.",
            &["scope", "action", "mode"],
            move |_, (scope, action, mode): (String, String, Option<String>)| -> LuaResult<Option<String>> {
                let mode = canonical_mode("keymap.key_for", mode.as_deref().unwrap_or("n"))?;
                Ok(s.keymaps.lock().ok().and_then(|map| {
                    map.key_for(&scope, &action, &mode)
                        .map(crate::lua::display_chord_sequence)
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "keys_for",
            "List active keys for `action` in chord order, including inherited bindings. Defaults to Normal mode.",
            &["scope", "action", "mode"],
            move |_, (scope, action, mode): (String, String, Option<String>)| -> LuaResult<Vec<String>> {
                let mode = canonical_mode("keymap.keys_for", mode.as_deref().unwrap_or("n"))?;
                let map = s.keymaps.lock().map_err(|_| LuaError::runtime("keymap lock poisoned"))?;
                Ok(map.keys_for(&scope, &action, &mode)
                    .map(|row| crate::lua::display_chord_sequence(row.chord)).collect())
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "label",
            "Return `chord` as a short hint label, the form footers and tips use: `<C-r>` is `ctrl+r`, `<M-d>` is `alt+d` and `<CR>` is `enter`. Nil input returns nil, so `smelt.keymap.label(smelt.keymap.key_for(...))` is safe for unbound actions.",
            &["chord"],
            move |_, chord: Option<String>| -> LuaResult<Option<String>> {
                let Some(chord) = chord else { return Ok(None) };
                let canonical = canonical_chord(&s, "keymap.label", &chord)?;
                Ok(Some(crate::lua::label_chord_sequence(&canonical)))
            },
        )?;
    }
    m.fn_(
        "mode",
        "Return the mode keys look bindings up in now: `\"n\"`, `\"i\"`, `\"v\"` or `\"t\"`. It is `\"t\"` while keys go to a program, else the Vim mode of the focused surface, or without Vim, `\"i\"` in a text input and `\"n\"` anywhere else.",
        &[],
        |_, ()| -> LuaResult<&'static str> {
            Ok(focus_chain().map_or("n", |chain| chain.mode()))
        },
    )?;
    m.fn_(
        "active",
        "Return the names of the keymap scopes around focus, innermost first.",
        &[],
        |_, ()| -> LuaResult<Vec<String>> {
            Ok(focus_chain()
                .map(|chain| chain.scopes())
                .unwrap_or_default())
        },
    )?;
    {
        let s = shared.clone();
        m.fn_(
            "run",
            "Run `action` of the innermost scope around focus that implements it, as if its key was pressed. Returns `false` when no scope around focus has the action or the action passed.",
            &["action"],
            move |lua, action: String| run_action(lua, &s, &action, &[]),
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "prefixes",
            "Return effective bindings around focus that extend `pending` as `{ mode, chord, suffix, key, description? }` rows, inner scopes shadowing outer ones. `suffix` is the rest of `chord` after `pending` and `key` its first key, the one to press next. `pending` may be empty to list top-level bindings, otherwise it is canonicalized with the current leader. `mode` accepts the same forms as `set` and replaces the focused mode; outside an app, global bindings are listed in Normal mode.",
            &["pending", "mode"],
            move |lua, (pending, mode): (String, Option<String>)| -> LuaResult<mlua::Table> {
                let api = "keymap.prefixes";
                let pending = if pending.is_empty() {
                    String::new()
                } else {
                    canonical_chord(&s, api, &pending)?
                };
                let mode = mode.map(|mode| canonical_mode(api, &mode)).transpose()?;
                let rows = match focus_chain() {
                    Some(chain) => {
                        let mut frames = chain.frames();
                        if let Some(mode) = &mode {
                            for frame in &mut frames {
                                frame.mode = mode;
                            }
                        }
                        s.keymaps
                            .lock()
                            .map(|map| map.prefixes(&frames, &pending))
                            .unwrap_or_default()
                    }
                    None => {
                        let frames = [smelt_core::lua::keymaps::Frame {
                            scope: "",
                            mode: mode.as_deref().unwrap_or("n"),
                        }];
                        s.keymaps
                            .lock()
                            .map(|map| map.prefixes(&frames, &pending))
                            .unwrap_or_default()
                    }
                };
                let out = lua.create_table()?;
                for (i, row) in rows.into_iter().enumerate() {
                    let t = lua.create_table()?;
                    t.set("mode", row.mode)?;
                    t.set("chord", crate::lua::display_chord_sequence(&row.chord))?;
                    t.set("suffix", crate::lua::display_chord_sequence(&row.suffix))?;
                    let key = smelt_core::keymap::chord_tokens(&row.suffix)
                        .next()
                        .unwrap_or_default();
                    t.set("key", crate::lua::display_chord_sequence(key))?;
                    if let Some(desc) = row.description {
                        t.set("description", desc)?;
                    }
                    out.set(i + 1, t)?;
                }
                Ok(out)
            },
        )?;
    }
    Ok(())
}
