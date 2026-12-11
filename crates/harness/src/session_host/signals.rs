//! Running the Lua handlers of signals, the same under every frontend.

use std::sync::Arc;

use smelt_core::signals::{PendingCallback, PendingFire, SubscriberKind};

use super::SessionFrontend;

/// Runs the Lua handlers of the signals that fired, within one work budget.
/// Returns whether some are left for the next pass.
pub fn drain<F: SessionFrontend>(frontend: &mut F) -> bool {
    if !frontend.core().signals.has_pending() {
        return false;
    }
    let lua = frontend.lua();
    let shared = Arc::clone(lua.shared());
    let _work = shared.begin_work();
    for _ in 0..smelt_core::lua::LUA_WORK_BATCH {
        if !frontend.core().signals.has_pending() || !shared.claim_work() {
            break;
        }
        let Some(fire) = frontend.core().signals.pop_pending_callback() else {
            break;
        };
        shared.request_frame();
        let callback = fire.callbacks.front().expect("one pending callback");
        if let Err(error) = call(frontend, &fire, callback) {
            frontend.scope(|| lua.record_error(format!("cell `{}`: {error}", fire.name)));
        }
    }
    frontend.core().signals.has_pending()
}

/// Calls one subscriber of `fire` in the current Lua generation. State
/// handlers get `(value, previous, name)`, event handlers `(payload, name)`.
pub fn call<F: SessionFrontend>(
    frontend: &mut F,
    fire: &PendingFire,
    callback: &PendingCallback,
) -> mlua::Result<()> {
    let execution = frontend.lua();
    let lua = &execution.lua;
    let signals = &frontend.core().signals;
    let value = signals.project_to_lua(&*fire.value, lua);
    let prev = fire
        .prev
        .as_deref()
        .map(|prev| signals.project_to_lua(prev, lua));
    let SubscriberKind::Lua(handle) = &callback.kind;
    let Ok(func) = lua.registry_value::<mlua::Function>(&handle.key) else {
        return Ok(());
    };
    let name = fire.name.clone();
    frontend.scope(move || {
        let _perf = smelt_perf::perf::begin("lua:cell_cb");
        match prev {
            Some(prev) => func.call::<()>((value, prev, name)),
            None => func.call::<()>((value, name)),
        }
    })
}
