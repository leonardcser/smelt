use super::*;

impl TestApp {
    /// Side-channel: invoke the transactional `/reload` pipeline. It loads a
    /// fresh candidate, commits it only after validation, retires the previous
    /// generation, and fires `ready` with `kind = "reload"`. Named
    /// resources keep stable ids while the retired generation's anonymous
    /// resources close.
    pub fn reload_lua(&mut self) {
        self.tui.reload_lua();
        self.wait_for_workspace();
    }

    pub fn schedule_lua_reload(&mut self) -> bool {
        self.tui.schedule_lua_reload()
    }

    pub fn drain_idle_work(&mut self) -> bool {
        self.tui.drain_idle_work()
    }

    /// Paint a frame, then run the runtime work the main loop does before
    /// it waits again: the standalone quit check, timers, Lua tasks and
    /// window events about that frame.
    pub fn settle_frame(&mut self) {
        self.render_silent();
        self.tui.quit_closed_standalone();
        self.tui.tick_runtime();
    }

    /// Pump Lua wakeups until no signal, callback, command or task resume is
    /// left queued, so spawned callbacks reach their next wait point. Each
    /// pump has a time budget, so how many it takes depends on machine load.
    pub fn settle_lua(&mut self) {
        for _ in 0..1000 {
            self.feed_one(SourceEvent::LuaWakeup);
            if !self.tui.has_queued_lua_work() {
                return;
            }
        }
        panic!("Lua work did not settle");
    }

    /// Drive preparation wakeups until a requested workspace transition or reload finishes.
    pub fn wait_for_workspace(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.tui.lua_transition_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "workspace transition stalled"
            );
            self.tui.drain_idle_work();
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    pub fn wait_for_project_context(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.tui.project_context_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "project context preparation stalled"
            );
            self.tui.drain_idle_work();
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    /// Advance Lua work one step the way the event loop does: run work that is
    /// ready now, or else wait for the wakeup that background work sends the
    /// main loop. Background results reach Lua only through a wakeup, so work
    /// that never wakes the loop stalls here instead of passing.
    pub(crate) fn advance_lua(&mut self, deadline: std::time::Instant, what: &str) {
        if !self.lua_work_ready() {
            while !self.tui.try_receive_lua_wakeup() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what} stalled: no wakeup reached the main loop"
                );
                std::thread::sleep(super::POLL_INTERVAL);
            }
        }
        self.feed_one(SourceEvent::LuaWakeup);
    }

    pub fn wait_for_tool_result(&mut self, call_id: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !self.actions.iter().any(|action| {
            matches!(action,
            Action::EngineSend(command) if matches!(command.as_ref(),
                protocol::UiCommand::ToolResult { call_id: completed, .. } if completed == call_id))
        }) {
            self.advance_lua(deadline, &format!("tool {call_id}"));
        }
    }

    /// Waits for a Lua task to send an engine ask with response format `format`.
    pub(crate) fn wait_for_engine_ask(&mut self, format: &str) -> u64 {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ask = self.actions.iter().find_map(|action| match action {
                Action::EngineSend(command) => match command.as_ref() {
                    protocol::UiCommand::EngineAsk {
                        id,
                        response_format: Some(response_format),
                        ..
                    } if response_format.name == format => Some(*id),
                    _ => None,
                },
                _ => None,
            });
            if let Some(id) = ask {
                return id;
            }
            self.advance_lua(deadline, &format!("{format} ask"));
        }
    }

    /// Wait until the host answers tool evaluation `request_id` and return its answer.
    pub fn wait_for_tool_evaluation(&mut self, request_id: u64) -> protocol::ToolEvaluation {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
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

    /// Wait for background enrichment of a named native document's current viewport.
    /// Tests call this only when asserting final styles, never to time usable content.
    pub fn wait_for_document(&mut self, name: &str, timeout: Duration) {
        self.render_silent();
        let win = self
            .ui_probe()
            .named_win(name)
            .expect("native document window");
        let source = self
            .ui_probe()
            .win(win)
            .unwrap()
            .row_source()
            .expect("native source")
            .clone();
        let deadline = std::time::Instant::now() + timeout;
        while source.is_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "{name}: background document work stalled"
            );
            std::thread::sleep(super::POLL_INTERVAL);
            self.feed_one(SourceEvent::LuaWakeup);
            self.render_silent();
        }
        self.render_silent();
    }

    pub fn lua_transition_pending(&self) -> bool {
        self.tui.lua_transition_pending()
    }

    pub(crate) fn cwd_change_pending(&self) -> bool {
        self.tui.lua.pending_cwd_change().is_some()
    }

    /// Request an auto-reload and wait for it to commit.
    pub(crate) fn reload_lua_config(&mut self) {
        self.tui.schedule_lua_config_reload();
        self.wait_for_workspace();
    }

    pub(crate) fn apply_lua_command(&mut self, command: &str) {
        self.tui.apply_lua_command(command);
    }

    /// Pump and drive Lua until nothing is runnable: no queued signals,
    /// callbacks or resumes, no ready task, and no blocking host work such as
    /// a history read in flight. Production spreads this work over budgeted
    /// wakeups, so a single pass leaves it unfinished on a loaded machine.
    /// Tasks parked on engine replies, dialogs or future timers stay parked.
    pub fn drive_lua_tasks(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            self.tui.pump_lua();
            self.tui.drive_lua_tasks();
            if !self.lua_work_runnable() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Lua work did not settle"
            );
            if self.tui.lua.shared().has_blocking_work_in_flight() {
                self.advance_lua(deadline, "blocking Lua work");
            }
        }
    }

    fn lua_work_runnable(&self) -> bool {
        self.lua_work_ready() || self.tui.lua.shared().has_blocking_work_in_flight()
    }

    /// Lua work that can run now. Results from other threads are not ready
    /// until their wakeup reaches the main loop.
    fn lua_work_ready(&self) -> bool {
        let now = self.tui.core.clock.instant_now();
        let core = self.tui.lua.core_shared();
        self.tui.core.signals.has_pending()
            || self.tui.lua.shared().has_pending_callbacks()
            || self.tui.lua.shared().has_pending_commands()
            || !core
                .task_inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
            || self
                .tui
                .lua
                .shared()
                .tasks
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .has_runnable(now)
    }

    pub(crate) fn drive_lua_tasks_once(&mut self) -> usize {
        let now = self.tui.core.clock.instant_now();
        let lua = self.tui.lua.execution();
        crate::lua::scope_app(&mut self.tui, || lua.drive_tasks(now)).len()
    }

    #[cfg(test)]
    pub(crate) fn try_receive_lua_wakeup(&mut self) -> bool {
        self.tui.try_receive_lua_wakeup()
    }

    pub(crate) fn shutdown_lua(&mut self) -> (Vec<String>, Option<String>) {
        self.tui.shutdown_lua()
    }

    pub(crate) fn fire_launch_ready(&mut self) {
        self.tui.fire_launch_ready_for_harness();
    }

    #[cfg(test)]
    pub(crate) fn lua_runtime_reconcile_pending(&self) -> bool {
        self.tui.lua_runtime_reconcile_pending()
    }

    pub(crate) fn reconcile_committed_lua_runtime(&mut self) -> Result<(), String> {
        self.tui.reconcile_committed_lua_runtime()
    }

    pub(crate) fn complete_lua_tool(
        &mut self,
        invocation: smelt_core::lua::ToolInvocationContext,
        call_id: String,
        content: String,
        is_error: bool,
        metadata: Option<serde_json::Value>,
    ) {
        self.tui.complete_lua_tool(
            invocation,
            call_id,
            crate::app::agent::LuaToolCompletion {
                content,
                is_error,
                metadata,
                display_content: Vec::new(),
                attachments: Vec::new(),
            },
        );
    }

    /// Make `smelt.time.format` render in UTC so timestamps do not depend on
    /// the host time zone.
    pub fn format_time_in_utc(&mut self) {
        self.run_lua_result(
            "local format = smelt.time.format\n\
             smelt.time.format = function(ms, fmt) return format(ms, fmt, { utc = true }) end",
        )
        .expect("pin time formatting to UTC");
    }

    /// Run an arbitrary Lua snippet while lending it the frontend host. Callers
    /// that intentionally probe invalid arguments can use this boolean form after
    /// wrapping those calls in Lua `pcall`.
    pub fn run_lua(&mut self, snippet: &str) -> bool {
        self.run_lua_result(snippet).is_ok()
    }

    pub(crate) fn run_bundled_lua(&mut self, snippet: &str) -> bool {
        let lua = self.tui.lua.lua().clone();
        let result = crate::lua::scope_app(&mut self.tui, || {
            let environment = smelt_core::lua::module::bundled_chunk_environment(&lua)
                .map_err(|error| error.to_string())?;
            lua.load(snippet)
                .set_environment(environment)
                .exec()
                .map_err(|error| error.to_string())
        });
        self.tui.pump_lua();
        self.tui.try_perform_scheduled_runtime_reconcile();
        self.tui.drain_deferred_layout();
        result.is_ok()
    }

    /// Run a Lua snippet and preserve the Lua error for focused harnesses that
    /// require a valid call path to succeed.
    pub fn run_lua_result(&mut self, snippet: &str) -> Result<(), String> {
        let result = self.exec_lua_entry(snippet);
        self.tui.pump_lua();
        self.tui.try_perform_scheduled_runtime_reconcile();
        self.tui.drain_deferred_layout();
        self.wait_for_writer_startup();
        result
    }

    /// Execute one Lua entry without pumping deferred callbacks or reconciliation.
    pub fn exec_lua_entry(&mut self, snippet: &str) -> Result<(), String> {
        let lua = self.tui.lua.lua().clone();
        crate::lua::scope_app(&mut self.tui, || {
            lua.load(snippet).exec().map_err(|error| error.to_string())
        })
    }

    /// Evaluate a Lua expression while lending it the frontend host.
    pub fn eval_lua<T: mlua::FromLuaMulti>(&mut self, snippet: &str) -> Result<T, String> {
        let lua = self.tui.lua.lua().clone();
        crate::lua::scope_app(&mut self.tui, || {
            lua.load(snippet).eval().map_err(|error| error.to_string())
        })
    }

    pub fn lua_int_global(&self, name: &str) -> Option<i64> {
        self.tui.lua.lua.globals().get(name).ok()
    }

    pub(crate) fn set_lua_string_global(
        &mut self,
        name: &str,
        value: impl Into<String>,
    ) -> Result<(), mlua::Error> {
        self.tui.lua.lua.globals().set(name, value.into())
    }

    pub(crate) fn clear_lua_messages(&mut self) {
        self.tui
            .lua
            .core_shared()
            .session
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
            .session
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
            .session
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
        let lua = self.tui.lua.execution();
        crate::lua::scope_app(&mut self.tui, || lua.tool_summary(tool_name, args))
    }

    pub fn mode_note(&mut self, mode: &str) -> String {
        let lua = self.tui.lua.execution();
        crate::lua::scope_app(&mut self.tui, || lua.mode_note(mode))
    }

    /// Re-publish the signal diff + fire queued subscribers. Production
    /// runs this every main-loop tick (`app.rs:1068`); the harness
    /// skips that loop and exposes it here so tests can assert against
    /// the reactive `work_*` / `vim_mode` / `now` signals without driving
    /// a synthetic event.
    pub fn tick_signals(&mut self) {
        self.tui.publish_diff_signals();
        self.tui.drain_signals_pending();
    }

    pub(crate) fn drain_signals_pending(&mut self) {
        self.tui.drain_signals_pending();
    }

    pub(crate) fn pump_lua(&mut self) {
        self.tui.pump_lua();
    }

    pub(crate) fn tick_timers(&mut self) {
        self.tui.tick_timers();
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
    pub fn named_resource_counts(&self) -> (usize, usize, usize, usize) {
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
        if let Ok(kms) = core.keymaps.lock() {
            for (key, handle) in kms.handlers() {
                check(&format!("keymaps[{key}]"), handle);
            }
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
            reg.for_each_entry(|id, name, h| {
                check(&format!("{reg_label}[{id} name={name:?}]"), h);
            });
        };
        check_reg("hooks.provider_response", &hooks.provider_response);
        check_reg("hooks.context_limit", &hooks.context_limit);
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
            self.tui.lua.lua.gc_collect().ok();
            self.tui.lua.lua.gc_collect().ok();
            assert_eq!(self.tui.core.lua_generation, generation);
            assert_eq!(self.named_resource_counts(), named_resources);
            let after = self.tui.lua.core_shared().lua_handles_live();
            if after > baseline {
                panic!(
                    "FFI-LEDGER: handle leak across failed reload - count went {baseline} -> {after}"
                );
            }
            self.assert_lua_handles_alive();
            self.assert_invariants();
        }

        std::fs::write(init_path, original).expect("restore Lua init after failed candidate");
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
