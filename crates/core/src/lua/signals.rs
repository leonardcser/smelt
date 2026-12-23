//! Running the Lua handlers of signals, the same under every frontend.

use super::LuaRuntime;
use crate::host::{try_with_core, with_core};
use crate::signals::{PendingCallback, PendingFire, SubscriberKind};
use std::rc::Rc;

impl LuaRuntime {
    /// Deliver a lifecycle event at its dispatch boundary without draining unrelated work.
    pub fn emit_event_now(&self, name: &str, payload: Rc<dyn std::any::Any>) -> Vec<String> {
        let Some(fire) =
            try_with_core(|core| core.signals.emit_now(name, payload, core.lua_generation))
                .flatten()
        else {
            return Vec::new();
        };
        fire.callbacks
            .iter()
            .filter_map(|callback| {
                self.call_signal(&fire, callback)
                    .err()
                    .map(|error| format!("event `{name}`: {error}"))
            })
            .collect()
    }

    /// Run queued callbacks within the shared work budget. Return whether more remain.
    pub fn drain_signals(&self) -> bool {
        let pending = || try_with_core(|core| core.signals.has_pending()).unwrap_or(false);
        if !pending() {
            return false;
        }
        let shared = self.shared();
        let _work = shared.begin_work();
        for _ in 0..super::LUA_WORK_BATCH {
            if !pending() || !shared.claim_work() {
                break;
            }
            let Some(fire) = try_with_core(|core| core.signals.pop_pending_callback()).flatten()
            else {
                break;
            };
            shared.request_frame();
            let callback = fire.callbacks.front().expect("one pending callback");
            if let Err(error) = self.call_signal(&fire, callback) {
                self.record_error(format!("cell `{}`: {error}", fire.name));
            }
        }
        pending()
    }

    fn call_signal(&self, fire: &PendingFire, callback: &PendingCallback) -> mlua::Result<()> {
        let lua = &self.lua;
        let (value, prev) = with_core(|core| {
            let project = |v| core.signals.project_to_lua(v, lua);
            (project(&*fire.value), fire.prev.as_deref().map(project))
        })?;
        let SubscriberKind::Lua(handle) = &callback.kind;
        let Ok(func) = lua.registry_value::<mlua::Function>(&handle.key) else {
            return Ok(());
        };
        let name = fire.name.clone();
        let _perf = smelt_perf::perf::begin("lua:cell_cb");
        let invoke = || match prev {
            Some(prev) => func.call::<()>((value, prev, name)),
            None => func.call::<()>((value, name)),
        };
        if callback.controlled {
            super::with_control(invoke)
        } else {
            invoke()
        }
    }
}
