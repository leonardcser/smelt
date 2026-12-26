use super::part::{lua_work_ready, PartLua, TestPart};
use super::*;

fn in_task(snippet: &str) -> String {
    format!(
        "__task_error = nil
         smelt.spawn(function()
             local ok, err = pcall(function() {snippet} end)
             if not ok then __task_error = tostring(err) end
         end)"
    )
}

fn task_result(part: &mut impl PartLua) -> Result<(), String> {
    match part.eval_lua("return __task_error")? {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl TestApp {
    /// Side-channel: invoke the transactional `/reload` pipeline. It loads a
    /// fresh candidate, commits it only after validation, retires the previous
    /// generation, and fires `ready` with `kind = "reload"`. Named
    /// resources keep stable ids while the retired generation's anonymous
    /// resources close.
    pub fn reload_lua(&mut self) {
        for part in self.parts() {
            part.reload_now();
        }
        self.wait_for_workspace();
        self.drain_signals_pending();
        self.sync();
    }

    /// What `/reload` asks for.
    pub fn schedule_lua_reload(&mut self, now: bool) -> bool {
        let new = self.tui.request_reload(now);
        self.sync();
        new
    }

    /// What each part asks for once the config file changed.
    pub(crate) fn schedule_lua_config_reload(&mut self) {
        for part in self.parts() {
            part.schedule_config_reload();
        }
    }

    pub fn drain_idle_work(&mut self) -> bool {
        self.parts()
            .fold(false, |worked, part| part.drain_idle_work() | worked)
    }

    /// Paint a frame, then run the runtime work the main loop does before
    /// it waits again: the standalone quit check, timers, Lua tasks and
    /// window events about that frame.
    pub fn settle_frame(&mut self) {
        self.render_silent();
        self.tui.quit_closed_command();
        self.tick_runtime();
    }

    /// The runtime work of one round of the main loop of each side.
    pub(crate) fn tick_runtime(&mut self) {
        if self.linked.is_some() {
            self.session.tick_runtime();
            self.sync();
        }
        self.tui.tick_runtime();
        self.sync();
    }

    /// Pump Lua wakeups until no signal, callback, command or task resume is
    /// left queued, so spawned callbacks reach their next wait point. Each
    /// pump has a time budget, so how many it takes depends on machine load.
    pub fn settle_lua(&mut self) {
        for _ in 0..1000 {
            self.feed_one(SourceEvent::LuaWakeup);
            if self.parts().all(|part| !part.has_queued_lua_work()) {
                return;
            }
        }
        panic!("Lua work did not settle");
    }

    /// Finish background preparation before observing state, but leave reloads
    /// deferred by an active turn or modal for the next safe point.
    pub fn settle_ready_workspace(&mut self) {
        self.drive_workspace_while(|part| part.transition_can_run());
    }

    /// Runs both parts until `done`.
    #[track_caller]
    pub(crate) fn wait_until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = super::wait_deadline();
        while !done(self) {
            let notice = self.toast().map(|notice| notice.summary);
            super::assert_before(deadline, format_args!("{what}, notice: {notice:?}"));
            self.session.drain_persist_reports();
            while self.step_app_event() {}
            self.drive_lua_tasks();
            self.session.go_on_with_turn();
            self.sync();
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    /// Drive preparation wakeups until a requested workspace transition or reload finishes.
    pub(crate) fn wait_for_workspace(&mut self) {
        self.drive_workspace_while(|part| part.transition_pending());
    }

    fn drive_workspace_while(&mut self, busy: impl Fn(&dyn TestPart) -> bool) {
        let deadline = super::wait_deadline();
        loop {
            for part in self.parts() {
                part.pump_lua();
                part.drive_lua_tasks();
                part.drain_idle_work();
            }
            // The UI follows where the session went.
            self.sync();
            if !self.parts().any(|part| busy(part)) {
                return;
            }
            super::assert_before(deadline, "workspace transition");
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    pub(crate) fn wait_for_project_context(&mut self) {
        let deadline = super::wait_deadline();
        while self.session.project_context_pending() {
            super::assert_before(deadline, "project context preparation");
            self.session.drain_idle_work();
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    /// Advance Lua work one step the way the event loop does: run work that is
    /// ready now, or else wait for the wakeup that background work sends the
    /// main loop, or for an answer of the session. Background results reach Lua
    /// only that way, so work that never wakes the loop stalls here instead of
    /// passing.
    pub(crate) fn advance_lua(&mut self, deadline: std::time::Instant, what: &str) {
        if !self.lua_work_ready() {
            while !self.parts().any(|part| part.take_wakeups()) && !self.sync() {
                super::assert_before(
                    deadline,
                    format_args!("{what}: no wakeup reached the main loop"),
                );
                std::thread::sleep(super::POLL_INTERVAL);
            }
        }
        self.feed_one(SourceEvent::LuaWakeup);
    }

    pub(crate) fn wait_for_tool_result(&mut self, call_id: &str) {
        let deadline = super::wait_deadline();
        while !self.actions.iter().any(|action| {
            matches!(action,
            Action::EngineSend(command) if matches!(command.as_ref(),
                protocol::UiCommand::ToolResult { call_id: completed, .. } if completed == call_id))
        }) {
            self.advance_lua(deadline, &format!("tool {call_id}"));
        }
    }

    /// Wait until the host answers tool evaluation `request_id` and return its answer.
    pub(crate) fn wait_for_tool_evaluation(&mut self, request_id: u64) -> protocol::ToolEvaluation {
        let deadline = super::wait_deadline();
        loop {
            let evaluation = self.actions.iter().find_map(|action| match action {
                Action::EngineSend(command) => match command.as_ref() {
                    protocol::UiCommand::ToolEvaluationResponse {
                        request_id: completed,
                        evaluation,
                    } if *completed == request_id => Some(evaluation.clone()),
                    _ => None,
                },
                _ => None,
            });
            if let Some(evaluation) = evaluation {
                return evaluation;
            }
            self.advance_lua(deadline, &format!("tool evaluation {request_id}"));
        }
    }

    /// Wait for a named window to show its native document with background
    /// enrichment of the viewport done. Tests call this only when asserting
    /// final content or styles, never to time usable content.
    pub fn wait_for_document(&mut self, name: &str, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        self.render_silent();
        loop {
            let win = self
                .ui_probe()
                .named_win(name)
                .expect("native document window");
            let ready = self
                .ui_probe()
                .win(win)
                .unwrap()
                .row_source()
                .is_some_and(|source| !source.is_pending());
            if ready {
                break;
            }
            super::assert_before(deadline, format_args!("{name}: background document work"));
            std::thread::sleep(super::POLL_INTERVAL);
            self.feed_one(SourceEvent::LuaWakeup);
            self.render_silent();
        }
        self.render_silent();
    }

    pub fn lua_transition_pending(&self) -> bool {
        self.session.lifecycle.transition().is_some() || self.tui.lifecycle.transition().is_some()
    }

    pub(crate) fn cwd_change_pending(&self) -> bool {
        self.session.lifecycle.cwd_change().is_some()
    }

    /// Request an auto-reload and wait for it to commit.
    pub(crate) fn reload_lua_config(&mut self) {
        self.schedule_lua_config_reload();
        self.wait_for_workspace();
        self.drain_signals_pending();
    }

    /// Runs `line` as if the user had submitted it at the prompt.
    pub(crate) fn run_prompt_command(&mut self, line: &str) {
        let source = CommandSource::Prompt(QueueStage::Turn);
        self.tui.run_command_line(line, source);
        self.sync();
    }

    /// Pump and drive Lua until nothing is runnable: no queued signals,
    /// callbacks or resumes, no ready task, and no blocking host work such as
    /// a history read in flight. Production spreads this work over budgeted
    /// wakeups, so a single pass leaves it unfinished on a loaded machine.
    /// Tasks parked on engine replies, dialogs or future timers stay parked.
    pub fn drive_lua_tasks(&mut self) {
        let deadline = super::wait_deadline();
        loop {
            for part in self.parts() {
                part.pump_lua();
                part.drive_lua_tasks();
            }
            self.sync();
            if !self.lua_work_runnable() {
                return;
            }
            super::assert_before(deadline, "Lua work to settle");
            if self.has_work_in_flight() {
                self.advance_lua(deadline, "Lua work in flight");
            }
        }
    }

    /// Whether a part does work on another thread. A UI that waits for an answer
    /// of the session does not.
    fn has_work_in_flight(&self) -> bool {
        let session = self.session.lua.shared().work_in_flight();
        let ui = self.tui.lua.shared().work_in_flight();
        session > 0 || ui > self.unanswered_calls()
    }

    fn lua_work_runnable(&mut self) -> bool {
        // In-flight work is read first: a job queues its payload before it ends.
        self.has_work_in_flight()
            || self
                .parts()
                .any(|part| part.has_queued_lua_work() || lua_work_ready(part))
    }

    fn lua_work_ready(&mut self) -> bool {
        self.parts().any(|part| lua_work_ready(part))
    }

    pub(crate) fn drive_lua_tasks_once(&mut self) -> usize {
        let now = self.tui.core.clock.instant_now();
        let lua = self.tui.lua.execution();
        crate::lua::scope_app(&mut self.tui, || lua.drive_tasks(now)).len()
    }

    #[cfg(test)]
    pub(crate) fn try_receive_lua_wakeup(&mut self) -> bool {
        self.tui.lua.take_wakeups()
    }

    pub(crate) fn shutdown_lua(&mut self) -> Vec<String> {
        self.tui.shutdown_lua()
    }

    pub(crate) fn fire_launch_ready(&mut self) {
        self.tui.fire_ready(BringUpKind::Launch);
    }

    #[cfg(test)]
    pub(crate) fn lua_runtime_reconcile_pending(&self) -> bool {
        self.tui.lifecycle.reconcile_pending()
    }

    pub(crate) fn reconcile_committed_lua_runtime(&mut self) -> Result<(), String> {
        self.tui.reconcile_config()
    }

    pub(crate) fn complete_lua_tool(
        &mut self,
        invocation: smelt_core::lua::ToolInvocationContext,
        call_id: String,
        content: String,
        is_error: bool,
        metadata: Option<serde_json::Value>,
    ) {
        self.session.tool_completed(
            invocation,
            call_id,
            protocol::ToolOutcome {
                content,
                is_error,
                metadata,
                ..Default::default()
            },
        );
    }

    /// Run an arbitrary Lua snippet in the UI. Callers that intentionally
    /// probe invalid arguments can use this boolean form after wrapping those
    /// calls in Lua `pcall`.
    pub fn run_lua(&mut self, snippet: &str) -> bool {
        self.run_lua_result(snippet).is_ok()
    }

    /// Runs a snippet with the private API in the session.
    pub(crate) fn run_bundled_lua(&mut self, snippet: &str) -> bool {
        let result = self.session.run_bundled_lua(snippet);
        self.sync();
        result.is_ok()
    }

    /// Run a Lua snippet in the UI and preserve the Lua error for focused
    /// harnesses that require a valid call path to succeed.
    pub fn run_lua_result(&mut self, snippet: &str) -> Result<(), String> {
        let result = self.tui.run_lua(snippet);
        self.sync();
        self.wait_for_writer_startup();
        result
    }

    /// The same in the session.
    pub fn run_session_lua(&mut self, snippet: &str) -> Result<(), String> {
        let result = self.session.run_lua(snippet);
        self.sync();
        self.wait_for_writer_startup();
        result
    }

    /// Run a snippet in the UI and in the session, as both load the same config.
    pub fn run_config_lua(&mut self, snippet: &str) -> Result<(), String> {
        self.run_session_lua(snippet)?;
        self.run_lua_result(snippet)
    }

    /// Run a snippet that waits in a task of the UI, until it ends or parks.
    pub(crate) fn run_lua_task(&mut self, snippet: &str) -> Result<(), String> {
        self.run_lua_result(&in_task(snippet))?;
        self.drive_lua_tasks();
        task_result(&mut self.tui)
    }

    /// The same in the session.
    pub(crate) fn run_session_task(&mut self, snippet: &str) -> Result<(), String> {
        self.run_session_lua(&in_task(snippet))?;
        self.drive_lua_tasks();
        task_result(&mut self.session)
    }

    /// Execute one Lua entry without pumping deferred callbacks or reconciliation.
    pub(crate) fn exec_lua_entry(&mut self, snippet: &str) -> Result<(), String> {
        self.tui.eval_lua(snippet)
    }

    /// Evaluate a Lua expression in the UI.
    pub fn eval_lua<T: mlua::FromLuaMulti>(&mut self, snippet: &str) -> Result<T, String> {
        self.tui.eval_lua(snippet)
    }

    pub(crate) fn lua_int_global(&self, name: &str) -> Option<i64> {
        self.tui.lua_int_global(name)
    }

    pub(crate) fn set_lua_string_global(
        &mut self,
        name: &str,
        value: impl Into<String>,
    ) -> Result<(), mlua::Error> {
        let value = value.into();
        self.session.lua.lua.globals().set(name, value.as_str())?;
        self.tui.lua.lua.globals().set(name, value)
    }

    pub(crate) fn clear_lua_messages(&mut self) {
        self.tui
            .lua
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    #[cfg(test)]
    /// Times a message with `body` arrived, counting repeats folded into one entry.
    pub(crate) fn lua_message_count(&self, body: &str) -> usize {
        self.tui
            .lua
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries()
            .iter()
            .filter(|entry| entry.full == body)
            .map(|entry| entry.count as usize)
            .sum()
    }

    #[cfg(test)]
    pub(crate) fn lua_messages_contain(&self, text: &str) -> bool {
        self.tui
            .lua
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries()
            .iter()
            .any(|entry| entry.full.contains(text))
    }

    pub fn tool_summary(
        &mut self,
        tool_name: &str,
        args: &std::collections::HashMap<String, serde_json::Value>,
    ) -> protocol::StyledLines {
        self.session
            .with_lua(|lua| lua.tool_summary(tool_name, args))
    }

    pub fn mode_note(&mut self, mode: &str) -> String {
        self.session.with_lua(|lua| lua.mode_note(mode))
    }

    /// Re-publish the signal diff + fire queued subscribers. Production
    /// runs this every main-loop tick (`app.rs:1068`); the harness
    /// skips that loop and exposes it here so tests can assert against
    /// the reactive `work_*` / `vim_mode` / `now` signals without driving
    /// a synthetic event.
    pub(crate) fn tick_signals(&mut self) {
        self.sync();
        for part in self.parts() {
            part.publish_diff_signals();
            part.drain_signals_pending();
        }
        self.sync();
    }

    pub(crate) fn drain_signals_pending(&mut self) {
        for part in self.parts() {
            part.drain_signals_pending();
        }
        self.sync();
    }

    pub(crate) fn pump_lua(&mut self) {
        for part in self.parts() {
            part.pump_lua();
        }
        self.sync();
    }

    pub(crate) fn tick_timers(&mut self) {
        for part in self.parts() {
            part.tick_timers();
        }
        self.sync();
    }

    pub(crate) fn clear_timers(&mut self) {
        self.tui.core.timers.clear();
    }

    pub(crate) fn dispatch_ui_window_events(&mut self, include_tick: bool) {
        self.tui.dispatch_ui_window_events(include_tick);
    }

    /// Counts of bound names across the four reload-managed registries:
    /// `(bufs, wins, overlays, paints)`. Failed-reload checks snapshot
    /// these before and after `reload_lua()` and assert equality. Successful
    /// reloads may add declared resources and retire names omitted by the
    /// candidate.
    pub(crate) fn named_resource_counts(&self) -> (usize, usize, usize, usize) {
        let (bufs, wins, overlays) = self.tui.ui.named_counts();
        (bufs, wins, overlays, self.tui.paint_registry.named_count())
    }

    /// Enumerate every Lua function recorded by `LuaMod::fn_` at
    /// registration time. Returned tuples are `(module, name)`, e.g.
    /// `("smelt.buf", "new")`. The same registry powers
    /// `cargo xtask gen-lua-docs`, so any function visible in the
    /// reference docs is also fuzzable - and a freshly-added
    /// `smelt.foo.bar` flows into the fuzz target automatically, with
    /// no manual update to a hand-written `LuaOp` table.
    pub fn lua_doc_snapshot(&self) -> Vec<(&'static str, &'static str)> {
        smelt_core::lua::doc::snapshot()
            .into_iter()
            .map(|m| (m.module, m.name))
            .collect()
    }

    /// Force a full Lua GC, then walk every registered `LuaHandle`
    /// across the shared registries and assert it still resolves in the
    /// mlua registry. A `Value::Nil` after `gc_collect` means a Rust
    /// path dropped the handle's `RegistryKey` (or the key was wrong
    /// from the start) - the Rust→Lua reference is dangling. Used by
    /// `lua_loop` between batches so leaks surface attached to the op
    /// that caused them rather than at scenario teardown.
    pub fn assert_lua_handles_alive(&self) {
        let lua = &self.tui.lua.lua;
        lua.gc_collect().expect("lua gc_collect failed");

        let check = |label: &str, handle: &smelt_core::lua::LuaHandle| {
            let val: mlua::Value = lua
                .registry_value(&handle.key)
                .unwrap_or_else(|e| panic!("FFI-LEDGER: registry_value({label}) failed: {e}"));
            if matches!(val, mlua::Value::Nil) {
                panic!("FFI-LEDGER: dangling handle in {label} (registry value is Nil after gc_collect)");
            }
        };

        let shared = self.tui.lua.shared();
        let core = &shared.core;
        if let Ok(cbs) = core.callbacks.lock() {
            for (id, h) in cbs.iter() {
                check(&format!("callbacks[{id}]"), h);
            }
        }
        if let Ok(asks) = core.ask_callbacks.lock() {
            for (id, callbacks) in asks.iter() {
                if let Some(h) = &callbacks.response {
                    check(&format!("ask_callbacks[{id}].response"), h);
                }
                if let Some(h) = &callbacks.delta {
                    check(&format!("ask_callbacks[{id}].delta"), h);
                }
            }
        }
        if let Ok(cmds) = core.commands.lock() {
            for (name, cmd) in cmds.iter() {
                check(&format!("commands[{name}]"), &cmd.handle);
            }
        }
        for (key, handle) in self.tui.lua.shared().keymaps().handlers() {
            check(&format!("keymaps[{key}]"), handle);
        }
        if let Ok(tools) = core.tools.lock() {
            for (name, t) in tools.iter() {
                check(&format!("tools[{name}].execute"), &t.execute);
                if let Some(h) = &t.preflight {
                    check(&format!("tools[{name}].preflight"), h);
                }
                if let Some(h) = &t.preview {
                    check(&format!("tools[{name}].preview"), h);
                }
                if let Some(h) = &t.preview_output {
                    check(&format!("tools[{name}].preview_output"), h);
                }
            }
        }

        let hooks = &core.hooks;
        let check_reg = |reg_label: &str, reg: &smelt_core::lua::HookRegistry| {
            reg.for_each_entry(|id, h| {
                check(&format!("{reg_label}[{id}]"), h);
            });
        };
        check_reg("hooks.response", &hooks.response);
        check_reg("hooks.context_limit", &hooks.context_limit);
        check_reg("hooks.file_filter", &hooks.file_filter);
    }

    /// Net live `LuaHandle` count, taken from this session's drop-counter
    /// ledger (`created - dropped`). Complements [`assert_lua_handles_alive`]:
    /// that function walks named registries and asserts each handle
    /// resolves; this one counts *every* handle that's ever crossed
    /// `LuaHandle::from_func` regardless of where it ended up stored,
    /// so it catches leaks the named walk can't see (anonymous closures
    /// stashed only in Lua tables, etc.).
    pub fn lua_handles_live(&self) -> u64 {
        self.tui.lua.core_shared().lua_handles_live()
    }

    /// Reload the Lua context once, snapshot the live handle count,
    /// reload again, and assert the count didn't grow. Compares **two
    /// consecutive** reloads (not pre/post a single reload) because
    /// cold-start vs first-reload isn't apples-to-apples - `ready`
    /// fires with `kind = "reload"` only on the second-and-
    /// later bring-ups, so plugins legitimately do extra registration
    /// on the first reload. By reload N the system is in steady state;
    /// any drift between reload N and N+1 means a registry isn't
    /// being cleared.
    ///
    /// Intended for one-shot use at the END of a scenario, after the
    /// scenario's own reload ops have run - calling it inside the
    /// segment loop would inflate the reload count and obscure the
    /// scenario semantics.
    pub fn assert_no_handle_leak_across_reload(&mut self) {
        self.reload_lua();
        self.tui.lua.lua.gc_collect().ok();
        self.tui.lua.lua.gc_collect().ok();
        let baseline = self.tui.lua.core_shared().lua_handles_live();
        self.reload_lua();
        self.tui.lua.lua.gc_collect().ok();
        self.tui.lua.lua.gc_collect().ok();
        let after = self.tui.lua.core_shared().lua_handles_live();
        if after > baseline {
            panic!(
                "FFI-LEDGER: handle leak across reload - count went {baseline} -> {after} on second consecutive reload (steady state should be stable)"
            );
        }
    }

    /// Repeatedly load a candidate that allocates handles and then fails. The
    /// committed generation and named resources must remain unchanged, and
    /// discarding each candidate must return the session handle ledger to its
    /// baseline.
    pub fn assert_no_handle_leak_across_failed_reload(&mut self, init_path: &std::path::Path) {
        let original = std::fs::read(init_path).unwrap_or_default();
        // A failed candidate reports a sticky error in the live generation.
        // Include that renderer in both sides of the resource comparison.
        self.notify_workspace_error_sticky("testing failed reload".into());
        self.settle_lua();
        self.settle_frame();
        let generation = self.tui.core.lua_generation;
        let named_resources = self.named_resource_counts();
        self.tui.lua.lua.gc_collect().ok();
        self.tui.lua.lua.gc_collect().ok();
        let baseline = self.tui.lua.core_shared().lua_handles_live();
        let failing_candidate = r#"
            local buffer = smelt.buf.new({ name = "fuzz.failed.buffer" })
            buffer:set_source("discarded")
            smelt.cmd.register("fuzz.failed", function() end)
            smelt.signal.new("fuzz.failed.signal", 1)
            smelt.signal.on("fuzz.failed.signal", function() end)
            smelt.timer.after(60000, function() end)
            smelt.events.on("ready", function() end)
            error("intentional failed candidate")
        "#;

        for _ in 0..2 {
            std::fs::write(init_path, failing_candidate).expect("write failing Lua candidate");
            self.reload_lua();
            assert_eq!(self.tui.core.lua_generation, generation);
            assert_eq!(self.named_resource_counts(), named_resources);
            let after = self.lua_handles_settling_at(baseline);
            assert!(
                after <= baseline,
                "FFI-LEDGER: handle leak across failed reload - count went {baseline} -> {after}"
            );
            self.assert_lua_handles_alive();
            self.assert_invariants();
        }

        std::fs::write(init_path, original).expect("restore Lua init after failed candidate");
    }

    /// The live handles of the UI once they are back at `baseline`, or if they
    /// stay above it. The session reports a failed reload too, a moment later,
    /// and each notice replaces the window of the one before.
    fn lua_handles_settling_at(&mut self, baseline: u64) -> u64 {
        for _ in 0..20 {
            self.settle_lua();
            self.settle_frame();
            self.tui.lua.lua.gc_collect().ok();
            self.tui.lua.lua.gc_collect().ok();
            if self.lua_handles_live() <= baseline {
                break;
            }
        }
        self.lua_handles_live()
    }

    /// Consume the app and verify that Lua-owned registration userdata did not
    /// retain a strong reference to the VM during teardown.
    pub fn assert_lua_runtime_released(self) {
        let lua = self.tui.lua.lua.weak();
        drop(self);
        assert!(
            lua.try_upgrade().is_none(),
            "Lua registration retained a strong reference to its own runtime"
        );
    }
}
