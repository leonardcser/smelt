//! Running what keys are bound to.

use super::{LuaExecution, LuaShared};
use crate::keymap::Frame;

/// Outcome of dispatching a keymap chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeymapResult {
    /// Handler ran and returned truthy or nothing.
    Consumed,
    /// Handler ran and returned `false`; key falls through.
    PassThrough,
    NoBinding,
}

/// How the scope instance at a frame implements an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeActionImpl {
    /// The Lua callback with this id.
    Lua(u64),
    /// The host runs it after dispatch returns.
    Native,
}

fn call_handler(
    lua: &mlua::Lua,
    handler: mlua::Function,
    frame: Frame<'_>,
    action: Option<&str>,
    chord_ctx: &[(&str, String)],
) -> mlua::Result<KeymapResult> {
    let _perf = smelt_perf::perf::begin("lua:keymap");
    let ctx = lua.create_table()?;
    ctx.set("scope", frame.scope)?;
    ctx.set("mode", frame.mode)?;
    ctx.set("action", action)?;
    for (key, value) in chord_ctx {
        ctx.set(*key, value.as_str())?;
    }
    Ok(match handler.call::<mlua::Value>(ctx)? {
        mlua::Value::Boolean(false) => KeymapResult::PassThrough,
        _ => KeymapResult::Consumed,
    })
}

/// Run `action` of the innermost of `frames` that implements it, with
/// `resolve(frame, name)` as in [`LuaExecution::run_keymap`].
pub(crate) fn run_action(
    lua: &mlua::Lua,
    shared: &LuaShared,
    frames: &[Frame<'_>],
    action: &str,
    chord_ctx: &[(&str, String)],
    resolve: &mut dyn FnMut(usize, &str) -> Option<ScopeActionImpl>,
) -> mlua::Result<KeymapResult> {
    for (index, frame) in frames.iter().enumerate() {
        let result = dispatch_action(lua, shared, *frame, action, chord_ctx, || {
            resolve(index, action)
        })?;
        if result != KeymapResult::NoBinding {
            return Ok(result);
        }
    }
    Ok(KeymapResult::NoBinding)
}

/// Both chord dispatch and `keymap.run` consult the focused scope's handlers
/// before its owner. Snapshot first: a handler may edit its own registration.
fn dispatch_action(
    lua: &mlua::Lua,
    shared: &LuaShared,
    frame: Frame<'_>,
    action: &str,
    chord_ctx: &[(&str, String)],
    resolve: impl FnOnce() -> Option<ScopeActionImpl>,
) -> mlua::Result<KeymapResult> {
    let mut handlers = Vec::new();
    let mut defaults = Vec::new();
    {
        let keymaps = shared.keymaps();
        for handler in keymaps.action_handlers(frame.scope, action) {
            let target = if handler.fallback {
                &mut defaults
            } else {
                &mut handlers
            };
            target.push(lua.registry_value::<mlua::Function>(&handler.handle.key)?);
        }
    }
    let call = |handler| call_handler(lua, handler, frame, Some(action), chord_ctx);
    let run = |handlers: Vec<mlua::Function>| -> mlua::Result<KeymapResult> {
        for handler in handlers {
            if call(handler)? == KeymapResult::Consumed {
                return Ok(KeymapResult::Consumed);
            }
        }
        Ok(KeymapResult::NoBinding)
    };
    if run(handlers)? == KeymapResult::Consumed {
        return Ok(KeymapResult::Consumed);
    }
    match resolve() {
        Some(ScopeActionImpl::Native) => Ok(KeymapResult::Consumed),
        Some(ScopeActionImpl::Lua(id)) => {
            let handler = {
                let callbacks = shared
                    .callbacks
                    .lock()
                    .map_err(|_| mlua::Error::runtime("callback registry poisoned"))?;
                let Some(handle) = callbacks.get(&id) else {
                    return Ok(KeymapResult::NoBinding);
                };
                lua.registry_value(&handle.key)?
            };
            call(handler)
        }
        None => run(defaults),
    }
}

impl LuaExecution {
    /// Run the binding `chord` resolves to in `frames`, innermost first.
    /// An action binding runs what `action(frame, name)` resolves to: the
    /// action of that frame's scope instance. A Lua callback gets a context
    /// table with the binding's `scope` plus `chord_ctx`. A native action is
    /// left to the host, which `action` told about it, and consumes the key.
    /// A callback that returns `false`, or an action the instance does not
    /// implement, passes the key to what its binding overrides, such as the
    /// scope's default for the chord, then to the outer frames.
    pub(crate) fn run_keymap(
        &self,
        frames: &[Frame<'_>],
        chord: &str,
        chord_ctx: &[(&str, String)],
        action: &mut dyn FnMut(usize, &str) -> Option<ScopeActionImpl>,
    ) -> KeymapResult {
        enum Bound {
            Handler(mlua::Function),
            Action(String),
        }
        let mut start = 0;
        let mut passed = false;
        // User bindings that did not take the key, so what they override runs.
        let mut skip = Vec::new();
        while start < frames.len() {
            let (frame, bound, user) = {
                let keymaps = self.shared.keymaps();
                let Some(hit) = keymaps.resolve_without(&frames[start..], chord, &skip) else {
                    break;
                };
                let bound = match (hit.handler, hit.action) {
                    (Some(handle), _) => self
                        .lua
                        .registry_value::<mlua::Function>(&handle.key)
                        .ok()
                        .map(Bound::Handler),
                    (None, Some(name)) => Some(Bound::Action(name.to_string())),
                    (None, None) => None,
                };
                (start + hit.frame, bound, hit.user)
            };
            start = frame + 1;
            // Look the action up after releasing the keymap lock: the host reads UI state.
            let result = match bound {
                Some(Bound::Action(name)) => dispatch_action(
                    &self.lua,
                    &self.shared,
                    frames[frame],
                    &name,
                    chord_ctx,
                    || action(frame, &name),
                ),
                Some(Bound::Handler(func)) => {
                    call_handler(&self.lua, func, frames[frame], None, chord_ctx)
                }
                None => continue,
            };
            match result {
                Ok(KeymapResult::Consumed) => return KeymapResult::Consumed,
                Ok(declined) => {
                    passed |= declined == KeymapResult::PassThrough;
                    if let Some(user) = user {
                        skip.push(user);
                        start = frame;
                    }
                }
                Err(e) => {
                    self.record_error(format!("keymap `{chord}`: {e}"));
                    return KeymapResult::Consumed;
                }
            }
        }
        if passed {
            KeymapResult::PassThrough
        } else {
            KeymapResult::NoBinding
        }
    }

    /// Run `action` as [`run_action`] does, recording its error.
    pub(crate) fn run_action(
        &self,
        frames: &[Frame<'_>],
        action: &str,
        resolve: &mut dyn FnMut(usize, &str) -> Option<ScopeActionImpl>,
    ) -> KeymapResult {
        run_action(&self.lua, &self.shared, frames, action, &[], resolve).unwrap_or_else(|error| {
            self.record_error(format!("action `{action}`: {error}"));
            KeymapResult::Consumed
        })
    }
}
