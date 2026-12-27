//! What the harness does with the session and the UI alike.

use crate::app::TuiApp;
use smelt_core::lua::{LuaRuntime, PartRuntime as _};
use smelt_core::part::Part;
use smelt_core::Core;
use smelt_harness::session::Session;
use smelt_lifecycle::Configured;

/// A part whose Lua a test runs.
pub(crate) trait PartLua: Configured {
    /// Runs a snippet with what follows from it.
    fn run_lua(&mut self, snippet: &str) -> Result<(), String> {
        let result = self.eval_lua(snippet);
        self.settle_lua_entry();
        result
    }

    /// The same with the private API.
    fn run_bundled_lua(&mut self, snippet: &str) -> Result<(), String> {
        let lua = self.parts().1.base().lua.clone();
        let result = self.enter(|| {
            let environment = smelt_core::lua::module::bundled_chunk_environment(&lua)?;
            lua.load(snippet).set_environment(environment).exec()
        });
        self.settle_lua_entry();
        result.map_err(|error: mlua::Error| error.to_string())
    }

    fn settle_lua_entry(&mut self) {
        self.pump_lua();
        self.poll_lifecycle();
    }

    fn eval_lua<T: mlua::FromLuaMulti>(&mut self, snippet: &str) -> Result<T, String> {
        let lua = self.parts().1.base().lua.clone();
        self.enter(|| lua.load(snippet).eval().map_err(|error| error.to_string()))
    }

    fn lua_int_global(&self, name: &str) -> Option<i64> {
        self.parts().1.base().lua.globals().get(name).ok()
    }
}

impl<P: Configured> PartLua for P {}

/// The steps of the main loop that both parts take, to take them in turn.
pub(crate) trait TestPart {
    fn core(&self) -> &Core;
    fn core_mut(&mut self) -> &mut Core;
    fn lua(&self) -> &LuaRuntime;
    fn reload_now(&mut self);
    fn schedule_config_reload(&mut self);
    fn transition_pending(&self) -> bool;
    fn transition_can_run(&self) -> bool;
    /// Takes what background work told the main loop. Returns whether there
    /// was anything.
    fn take_wakeups(&mut self) -> bool;
    fn has_queued_lua_work(&self) -> bool;
    fn queues_lua_work(&self) -> bool;
    fn publish_diff_signals(&mut self);
    fn drain_signals_pending(&mut self);
    fn flush_lua_callbacks(&mut self);
    fn pump_lua(&mut self);
    fn drive_lua_tasks(&mut self);
    fn drain_idle_work(&mut self) -> bool;
    fn tick_timers(&mut self);
}

/// Lua work of `part` that can run now. Results from other threads are not
/// ready until their wakeup reaches the main loop.
pub(super) fn lua_work_ready(part: &dyn TestPart) -> bool {
    let shared = part.lua().shared();
    let inbox = shared.task_inbox.lock();
    let tasks = shared.tasks.lock();
    part.core().signals.has_pending()
        || part.queues_lua_work()
        || !inbox.unwrap_or_else(|error| error.into_inner()).is_empty()
        || tasks
            .unwrap_or_else(|error| error.into_inner())
            .has_runnable(part.core().clock.instant_now())
}

macro_rules! test_part {
    ($part:ty, $idle:expr) => {
        impl TestPart for $part {
            fn core(&self) -> &Core {
                &self.core
            }

            fn core_mut(&mut self) -> &mut Core {
                &mut self.core
            }

            fn lua(&self) -> &LuaRuntime {
                &self.lua
            }

            fn reload_now(&mut self) {
                Configured::reload_now(self);
            }

            fn schedule_config_reload(&mut self) {
                Configured::schedule_config_reload(self);
            }

            fn transition_pending(&self) -> bool {
                self.lifecycle.transition().is_some()
            }

            fn transition_can_run(&self) -> bool {
                Configured::transition_can_run(self)
            }

            fn take_wakeups(&mut self) -> bool {
                self.lua.take_wakeups()
            }

            fn has_queued_lua_work(&self) -> bool {
                Part::has_queued_lua_work(self)
            }

            fn queues_lua_work(&self) -> bool {
                Part::queues_lua_work(self)
            }

            fn publish_diff_signals(&mut self) {
                <$part>::publish_diff_signals(self);
            }

            fn drain_signals_pending(&mut self) {
                Part::drain_signals_pending(self);
            }

            fn flush_lua_callbacks(&mut self) {
                Part::flush_lua_callbacks(self);
            }

            fn pump_lua(&mut self) {
                Part::pump_lua(self);
            }

            fn drive_lua_tasks(&mut self) {
                <$part>::drive_lua_tasks(self);
            }

            fn drain_idle_work(&mut self) -> bool {
                $idle(self)
            }

            fn tick_timers(&mut self) {
                Part::tick_timers(self);
            }
        }
    };
}

test_part!(Session, Session::drain_idle_work);
test_part!(TuiApp, TuiApp::drain_idle_work);
