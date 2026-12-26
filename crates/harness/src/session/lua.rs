//! The session's Lua VM: its API, lending it the session, and running what it
//! queued.

use super::Session;
use scoped_tls_hkt::scoped_thread_local;
use smelt_control::wire::Operation;
use smelt_control::Observer;
use smelt_core::busy::BusyToken;
use smelt_core::host::{
    EngineState, ExitStatus, LuaPart, LuaRunningSession, LuaSession, PendingReply, SessionChange,
    SessionHome, SessionInfo, SessionStatus,
};
use smelt_core::lua::ask::AskRequest;
use smelt_core::lua::{
    Invocation, LuaRuntime, PartRuntime, LUA_WORK_BATCH, MAX_PENDING_LUA_COMMANDS,
};
use smelt_core::part::Part;
use smelt_core::SessionCore;
use std::path::Path;
use std::sync::Arc;

/// [`LuaRuntime`] with the API of a session.
pub struct SessionLua(LuaRuntime);

impl SessionLua {
    pub fn new(mut runtime: LuaRuntime) -> Self {
        if runtime.load_error.is_none() {
            let smelt = runtime.lua.globals().get("smelt");
            let registered = smelt
                .and_then(|smelt| super::api::register(&runtime.lua, &smelt, runtime.shared()));
            runtime.load_error = registered.err().map(|error| error.to_string());
        }
        Self(runtime)
    }
}

impl std::ops::Deref for SessionLua {
    type Target = LuaRuntime;

    fn deref(&self) -> &LuaRuntime {
        &self.0
    }
}

impl std::ops::DerefMut for SessionLua {
    fn deref_mut(&mut self) -> &mut LuaRuntime {
        &mut self.0
    }
}

impl PartRuntime for SessionLua {
    fn next_generation(&self, target_cwd: Option<&Path>) -> Self {
        Self::new(self.0.next_generation(target_cwd))
    }
}

scoped_thread_local!(static mut SESSION: for<'a> &'a mut Session);

/// Enters the slot for one synchronous call of the host at a time, so no
/// borrows of the session overlap.
struct Host;

impl smelt_core::host::LuaHost for Host {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut smelt_core::Core)) {
        try_with(|session| callback(&mut session.core));
    }

    fn with_session_core(&mut self, callback: &mut dyn FnMut(&mut SessionCore)) -> bool {
        try_with(|session| callback(&mut session.core)).is_some()
    }

    fn with_session(&mut self, callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        try_with(|session| callback(session)).is_some()
    }

    fn with_part(&mut self, callback: &mut dyn FnMut(&mut dyn LuaPart)) -> bool {
        try_with(|session| callback(session)).is_some()
    }

    fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        try_with(|session| session.show_notice(notice));
    }
}

impl LuaPart for Session {
    fn quit(&mut self, status: Option<ExitStatus>) {
        self.request_quit(status);
    }

    fn detach(&mut self, next: Option<String>) -> Result<(), String> {
        self.request_detach(next)
    }

    fn reload(&mut self, now: bool) -> bool {
        self.request_reload(now)
    }

    fn restart(&mut self, now: bool) -> Result<(), String> {
        self.request_restart(now)
    }

    fn withdraw_restart(&mut self) -> bool {
        self.withdraw_restart()
    }

    fn show_session(&mut self, id: String) -> Result<(), String> {
        self.send_viewers_to(id)
    }

    fn settings_written(&mut self) {
        self.lifecycle.schedule_reconcile();
    }
}

/// Acts on what Lua did, once it returned.
struct AfterLua;

impl Drop for AfterLua {
    fn drop(&mut self) {
        SESSION.with(Session::after_lua);
    }
}

/// Lend `session` to Lua while `body` runs.
pub fn scope<R>(session: &mut Session, body: impl FnOnce() -> R) -> R {
    #[cfg(any(test, feature = "harness"))]
    let _runtime = crate::testing::enter_runtime();
    SESSION.set(session, || {
        smelt_core::host::scope_host(&mut Host, || {
            let _after = AfterLua;
            body()
        })
    })
}

/// Run `callback` on the session lent to Lua. `None` without one, or while it
/// is already borrowed.
pub fn try_with<R>(callback: impl FnOnce(&mut Session) -> R) -> Option<R> {
    SESSION.is_set().then(|| SESSION.with(callback))
}

/// [`try_with`], raising a Lua error without a session.
pub fn with<R>(callback: impl FnOnce(&mut Session) -> R) -> mlua::Result<R> {
    try_with(callback).ok_or_else(|| mlua::Error::runtime("operation requires an agent session"))
}

impl Session {
    pub(super) fn queue_lua_command(&mut self, command: Invocation) -> Result<(), String> {
        if self.commands.len() >= MAX_PENDING_LUA_COMMANDS {
            return Err(format!(
                "deferred Lua command queue is full ({MAX_PENDING_LUA_COMMANDS})"
            ));
        }
        self.commands.push_back(command);
        Ok(())
    }

    pub(super) fn run_queued_lua(&mut self) {
        let work = self.lua.shared().begin_work();
        self.run_queued_commands();
        self.lua.pump_task_events();
        self.finish_lua_work(&work);
    }

    fn run_queued_commands(&mut self) {
        if !self.lua.shared().try_begin_command_drain() {
            return;
        }
        let shared = Arc::clone(self.lua.shared());
        for _ in 0..LUA_WORK_BATCH {
            if !Arc::ptr_eq(&shared, self.lua.shared())
                || self.commands.is_empty()
                || !shared.claim_work()
            {
                break;
            }
            let Some(command) = self.commands.pop_front() else {
                break;
            };
            let busy = self.active_run().is_some();
            self.with_lua(|lua| lua.run_deferred_command(command, busy));
        }
        shared.end_command_drain();
    }

    pub fn drive_lua_tasks(&mut self) {
        let work = self.lua.shared().begin_work();
        self.flush_lua_callbacks();
        let now = self.core.clock.instant_now();
        let outputs = self.with_lua(|lua| lua.drive_tasks(now));
        self.apply_task_outputs(outputs);
        self.flush_lua_callbacks();
        self.finish_lua_work(&work);
    }
}

impl LuaSession for Session {
    fn session_id(&self) -> String {
        self.conversation.id().to_owned()
    }

    fn status(&self) -> SessionStatus {
        self.session_status()
    }

    fn info(&mut self) -> Option<SessionInfo> {
        Some(Session::info(self))
    }

    fn call(&mut self, operation: Operation) -> PendingReply {
        crate::control::call(self, operation)
    }

    fn queue_command(&mut self, command: Invocation) -> Result<(), String> {
        self.queue_lua_command(command)
    }

    fn change(&mut self, change: SessionChange) -> Result<(), String> {
        self.change(change)
    }

    fn engine_state(&self) -> EngineState {
        self.engine_state()
    }

    fn modes(&self) -> smelt_core::modes::Modes {
        self.lua.modes()
    }

    fn cancel_work(&mut self) {
        self.cancel_engine_work();
    }

    fn rewind_to(&mut self, history_index: usize) {
        self.rewind_to_history_index(history_index);
    }

    fn resume_argv(&self) -> Option<Vec<String>> {
        Session::resume_argv(self)
    }

    fn turn_epoch(&self) -> String {
        self.conversation.turns.epoch()
    }

    fn home(&mut self) -> SessionHome<'_> {
        SessionHome::Here(self)
    }
}

impl LuaRunningSession for Session {
    fn observe(&self) -> Observer {
        self.clients.observations.subscribe()
    }

    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String> {
        self.enqueue_delivery(note).map_err(Into::into)
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.model_history_messages()
    }

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        self.install_context_checkpoint(kind, summary, first_live_message_index, tokens_before)
    }

    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String> {
        self.ask(system, request)
    }

    fn begin_context_recalculation(&mut self, label: String) -> BusyToken {
        self.begin_context_recalculation(label)
    }

    fn set_compaction_preview(&mut self, summary: Option<String>) {
        match summary {
            Some(summary) => self.conversation.update_compaction_preview(summary),
            None => self.conversation.clear_compaction_preview(),
        }
    }
}
