//! Per-tick glue between `TuiApp` and the Lua runtime.

use crate::app::TuiApp;
use crate::keymap::{native_action, NativeAction};
use crate::smelt_edit::{ScopeOwner, WinId};
use smelt_core::lua::keymaps::Frame;

/// Which frames of a [`KeymapChain`] a lookup covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeymapReach {
    All,
    /// The scopes around focus, without global bindings.
    Scoped,
    /// Global bindings alone.
    Global,
}

/// Keymap scopes around focus, innermost first, then the global scope, all
/// looked up in the mode of the focused surface.
pub(crate) struct KeymapChain {
    links: Vec<KeymapLink>,
    mode: &'static str,
}

struct KeymapLink {
    owner: LinkOwner,
    scope: String,
}

/// Who implements the actions of a chain link.
#[derive(Clone, Copy)]
enum LinkOwner {
    /// A window, modal or overlay with Lua actions.
    Lua(ScopeOwner),
    /// A window in a native scope.
    Native(WinId),
    /// Global bindings, which have no actions.
    Global,
}

/// A native scope action a key resolved to. The app runs it after the key
/// dispatch returns.
pub(crate) struct NativeCall {
    pub(crate) win: WinId,
    pub(crate) action: NativeAction,
}

impl KeymapChain {
    /// The mode keys look bindings up in.
    pub(crate) fn mode(&self) -> &'static str {
        self.mode
    }

    /// Names of the scopes around focus, innermost first, without the global one.
    pub(crate) fn scopes(&self) -> Vec<String> {
        self.links
            .iter()
            .filter(|link| !matches!(link.owner, LinkOwner::Global))
            .map(|link| link.scope.clone())
            .collect()
    }

    pub(crate) fn frames(&self) -> Vec<Frame<'_>> {
        self.links
            .iter()
            .map(|link| Frame {
                scope: &link.scope,
                mode: self.mode,
            })
            .collect()
    }

    /// The part of the chain `reach` covers.
    pub(crate) fn reach(mut self, reach: KeymapReach) -> Self {
        if reach != KeymapReach::All {
            self.links.retain(|link| {
                matches!(link.owner, LinkOwner::Global) == (reach == KeymapReach::Global)
            });
        }
        self
    }

    /// What runs action `name` of the scope at `frame`.
    pub(crate) fn action(
        &self,
        frame: usize,
        name: &str,
        shared: &smelt_core::lua::LuaShared,
        native: impl FnOnce(NativeCall),
    ) -> Option<smelt_core::lua::runtime::ScopeActionImpl> {
        use smelt_core::lua::runtime::ScopeActionImpl;
        let link = self.links.get(frame)?;
        let (win, scope) = match link.owner {
            LinkOwner::Lua(owner) => {
                if let Some(handle) =
                    crate::lua::try_with_app(|app| app.ui.scope_action(owner, name)).flatten()
                {
                    return Some(ScopeActionImpl::Lua(handle.0));
                }
                // A child binding can name an inherited action on a different
                // chord. Resolve the action, not the chord, on its own window.
                let ScopeOwner::Win(win) = owner else {
                    return None;
                };
                let base = self
                    .links
                    .iter()
                    .find(|l| matches!(l.owner, LinkOwner::Native(id) if id == win))?;
                if !shared
                    .keymaps
                    .lock()
                    .ok()?
                    .ancestry(&link.scope)
                    .any(|s| s == base.scope)
                {
                    return None;
                }
                (win, &base.scope)
            }
            LinkOwner::Native(win) => (win, &link.scope),
            LinkOwner::Global => return None,
        };
        let action = native_action(scope, name)?;
        native(NativeCall { win, action });
        Some(ScopeActionImpl::Native)
    }
}

impl TuiApp {
    /// The scopes a key looks up bindings in, around focus: the focused
    /// window's own scope, its modal and overlay, the window's native scope,
    /// then global bindings. Native scopes come after the containers, so a
    /// dialog's keys beat the built-in keys of its lists and inputs.
    pub(crate) fn keymap_chain(&self) -> KeymapChain {
        let mut links: Vec<_> = self
            .ui
            .scope_chain()
            .into_iter()
            .map(|(owner, scope)| KeymapLink {
                owner: LinkOwner::Lua(owner),
                scope: scope.to_string(),
            })
            .collect();
        if let Some(win) = self.ui.focus() {
            if let Some(scope) = self.native_scope(win) {
                links.push(KeymapLink {
                    owner: LinkOwner::Native(win),
                    scope: scope.to_string(),
                });
            }
        }
        links.push(KeymapLink {
            owner: LinkOwner::Global,
            scope: String::new(),
        });
        KeymapChain {
            links,
            mode: self.keymap_mode(),
        }
    }

    /// The native scope of `win`: the one it was put in, else `editor` for
    /// a plugin editor, `program` for a program and its output, and `viewer`
    /// for other read-only text.
    fn native_scope(&self, win: WinId) -> Option<&'static str> {
        if let Some(scope) = self.ui.base_scope(win) {
            return Some(scope);
        }
        if self.is_editor(win) {
            return Some("editor");
        }
        if self.program(win).is_some() {
            return Some("program");
        }
        self.ui
            .win(win)
            .is_some_and(|w| w.surface().is_readonly_text())
            .then_some("viewer")
    }

    /// The mode keys dispatch in: Terminal while they go to a program, else
    /// the focused surface's Vim mode, or without Vim, Insert in a text input
    /// and Normal anywhere else.
    fn keymap_mode(&self) -> &'static str {
        use crate::smelt_edit::VimMode;
        if self.focused_program().is_some() {
            return "t";
        }
        match self.focused_vim_mode() {
            Some(VimMode::Insert) => "i",
            Some(VimMode::Normal) => "n",
            Some(VimMode::Visual | VimMode::VisualLine) => "v",
            None => {
                let editable = match self.ui.focused_window() {
                    Some(win) => win.surface().is_editable_text(),
                    None => self.focused_pane() == Some(crate::app::AppFocus::Prompt),
                };
                if editable {
                    "i"
                } else {
                    "n"
                }
            }
        }
    }

    /// Vim mode of the surface the user is currently driving (focused overlay > app pane).
    /// Returns `None` when the focused surface isn't vim-enabled.
    pub(crate) fn focused_vim_mode(&self) -> Option<crate::smelt_edit::VimMode> {
        if let Some(win) = self.ui.focused_window() {
            if win.vim_enabled() {
                return Some(win.vim_mode());
            }
        }
        match self.focused_pane() {
            Some(crate::app::AppFocus::Content) if self.transcript_win().vim_enabled() => {
                Some(self.transcript_win().vim_mode())
            }
            Some(crate::app::AppFocus::Prompt)
                if self.prompt.input.vim_enabled(self.prompt_win()) =>
            {
                Some(self.prompt.input.vim_mode(self.prompt_win()))
            }
            _ => None,
        }
    }

    /// Set the vim mode on whichever pane the user is currently driving. No-op if non-vim.
    pub(crate) fn set_focused_vim_mode(&mut self, mode: crate::smelt_edit::VimMode) {
        if let Some(win_id) = self.ui.focus() {
            if let Some(w) = self.ui.win_mut(win_id) {
                if w.vim_enabled() {
                    w.set_vim_mode(mode);
                    return;
                }
            }
        }
        match self.app_focus {
            crate::app::AppFocus::Content if self.transcript_win().vim_enabled() => {
                self.transcript_win_mut().set_vim_mode(mode);
            }
            crate::app::AppFocus::Prompt => {
                let win = self
                    .ui
                    .win_mut(crate::app::PROMPT_WIN)
                    .expect("prompt window");
                self.prompt.input.set_vim_mode(win, mode);
            }
            _ => {}
        }
    }

    /// Queue `WinEvent::TextChanged` on `PROMPT_WIN` when the prompt buffer changed.
    /// The returned snapshot lets synchronous input dispatch preserve its cursor
    /// across observational callbacks. Lua-originated edits are pumped after the
    /// current Lua entry returns, when re-entering the runtime is safe.
    pub(crate) fn queue_prompt_text_changed_if_dirty(
        &mut self,
    ) -> Option<(std::sync::Arc<String>, usize)> {
        let buf = self
            .ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .expect("prompt buffer");
        let current_text = self.prompt.publish_text_if_changed(buf)?;
        let cursor_before = self.prompt_win().cpos();
        self.ui.fire_win_event(
            crate::app::PROMPT_WIN,
            crate::smelt_edit::WinEvent::TextChanged,
            crate::smelt_edit::Payload::Text {
                content: if current_text.contains(smelt_buffer::attachment::ATTACHMENT_MARKER) {
                    std::sync::Arc::from(smelt_buffer::attachment::visible_text(&current_text))
                } else {
                    std::sync::Arc::clone(&current_text)
                },
            },
            &mut self.lua.ui_callback(),
        );
        Some((current_text, cursor_before))
    }

    /// Fire `WinEvent::TextChanged` on `PROMPT_WIN` when the prompt buffer changed.
    pub(crate) fn emit_prompt_text_changed_if_dirty(&mut self) {
        let Some((current_text, cursor_before)) = self.queue_prompt_text_changed_if_dirty() else {
            return;
        };
        self.flush_lua_callbacks();

        // `text_changed` is observational: filter/completer callbacks can edit
        // the prompt explicitly, but a callback that only moves the cursor must
        // not repark the insertion point after every typed character.
        if self.prompt_win().cpos() != cursor_before
            && self.prompt_buf().source() == current_text.as_ref()
        {
            let pctx = crate::input::prompt_ctx_mut(&mut self.ui);
            pctx.win.set_cpos(smelt_buffer::text::snap_grapheme(
                pctx.buf.source(),
                cursor_before,
            ));
            pctx.win.clear_selection_anchor();
            pctx.win.clamp_anchors_to_source(pctx.buf.source());
        }
    }

    /// Publish `split_resized` for keyed splits whose size changed, so Lua can
    /// persist what the user chose. A drag publishes once, when it ends.
    pub(crate) fn emit_split_resizes(&mut self) {
        if self.ui.active_resize().is_some() {
            return;
        }
        let resized = self.ui.take_resized_splits();
        if resized.is_empty() {
            return;
        }
        for (key, size) in resized {
            self.core.signals.emit_dyn(
                "split_resized",
                std::rc::Rc::new(smelt_core::signals::SplitResized {
                    key,
                    size: crate::lua::api::overlay_layout::split_size_json(size),
                }),
            );
        }
        self.pump_lua();
    }

    pub(crate) fn flush_lua_callbacks(&mut self) {
        let work = self.lua.shared().begin_work();
        self.drain_lua_invocations();
        self.drain_lua_commands();
        self.lua.pump_task_events();
        self.finish_lua_work(&work);
    }

    pub(super) fn finish_lua_work(&self, work: &crate::lua::LuaWorkGuard) {
        if !work.root {
            return;
        }
        // A dropped callback handle keeps its Lua value, and everything the
        // value captures, until the registry slot is expired.
        self.lua.lua().expire_registry_values();
        if self.has_queued_lua_work() {
            let _ = self.lua.wakeup_sender().send(smelt_core::lua::Wakeup::Work);
        }
    }

    /// Whether a budgeted pump left signals, callbacks, commands or task resumes queued.
    pub(crate) fn has_queued_lua_work(&self) -> bool {
        self.core.signals.has_pending()
            || self.ui.has_closed_handlers()
            || self.lua.shared().has_pending_callbacks()
            || self.lua.shared().has_pending_commands()
            || self.lua.core_shared().has_pending_task_events()
    }

    fn drain_lua_commands(&mut self) {
        // Running a command flushes Lua callbacks before returning. A command
        // that queues another command must return to this outer drain instead
        // of recursively starting a fresh drain with a reset work budget.
        if !self.lua.shared().try_begin_command_drain() {
            return;
        }

        let shared = std::sync::Arc::clone(self.lua.shared());
        for _ in 0..crate::lua::LUA_WORK_BATCH {
            if !std::sync::Arc::ptr_eq(&shared, self.lua.shared())
                || !shared.has_pending_commands()
                || !shared.claim_work()
            {
                break;
            }
            let Some(command) = shared.pop_command() else {
                break;
            };
            shared.request_frame();
            match command {
                crate::lua::DeferredCommand::Run(command) => {
                    use smelt_harness::session_host::SessionFrontend;
                    let lua = self.lua();
                    let busy = self.active_run().is_some();
                    self.scope(|| lua.run_deferred_command(command, busy));
                }
                crate::lua::DeferredCommand::Ex(text) => self.run_command_line(
                    &format!(":{text}"),
                    crate::commands::CommandContext::cmdline(),
                ),
                crate::lua::DeferredCommand::SubmitPrompt { text, stage } => {
                    self.submit_prompt(text, stage)
                }
            }
        }
        shared.end_command_drain();
    }

    /// Drive reactive work within one shared callback/time budget. Remaining work
    /// keeps its queue position and wakes the event loop for another pass.
    pub(crate) fn pump_lua(&mut self) {
        if smelt_core::host::host_access_active() {
            return;
        }
        let work = self.lua.shared().begin_work();
        while self.lua.shared().has_work_budget() {
            self.drain_signals_pending();
            self.flush_lua_callbacks();
            if !self.core.signals.has_pending()
                && !self.lua.shared().has_pending_callbacks()
                && !self.lua.shared().has_pending_commands()
                && !self.lua.core_shared().has_pending_task_events()
            {
                break;
            }
        }
        self.finish_lua_work(&work);
    }

    /// Drain invocations queued by `ui.dispatch_event` / `ui.fire_win_event`.
    ///
    /// Prepare each callback before lending the frontend root for its dynamic
    /// extent, so Lua cannot retain host authority after the call returns.
    pub(crate) fn drain_lua_invocations(&mut self) {
        let work = self.lua.shared().begin_work();
        for _ in 0..crate::lua::LUA_WORK_BATCH {
            for handle in self.ui.take_retired_layouts() {
                let lua = self.lua.lua().clone();
                if let Err(error) = crate::lua::scope_app(self, move || {
                    crate::lua::api::overlay_layout::release_layout(&lua, handle)
                }) {
                    self.record_lua_error(format!("layout cleanup: {error}"));
                }
            }
            // A callback may remove windows; their close handlers run next.
            for (win, handle) in self.ui.take_closed_handlers() {
                self.invoke_lua_callback(handle, win, &crate::smelt_edit::Payload::None);
                self.release_lua_callbacks([handle.0]);
            }
            if !self.lua.shared().has_pending_callbacks() || !self.lua.shared().claim_work() {
                break;
            }
            let Some(inv) = self.lua.pop_invocation() else {
                break;
            };
            self.invoke_lua_callback(inv.handle, inv.win, &inv.payload);
        }
        self.finish_lua_work(&work);
    }

    pub(super) fn invoke_lua_callback(
        &mut self,
        handle: crate::smelt_edit::LuaHandle,
        win: crate::smelt_edit::WinId,
        payload: &crate::smelt_edit::Payload,
    ) -> bool {
        let Some((func, payload)) = self.lua.prepare_invocation(handle, win, payload) else {
            return false;
        };
        self.lua.shared().request_frame();
        let lua = self.lua.execution();
        crate::lua::scope_app(self, move || {
            let _perf = smelt_perf::perf::begin("lua:event_cb");
            match func.call::<mlua::Value>(payload) {
                Ok(value) => matches!(value, mlua::Value::Boolean(true)),
                Err(error) => {
                    lua.record_error(format!("callback `{}`: {error}", handle.0));
                    false
                }
            }
        })
    }

    /// Resume Lua tasks that are waiting on a wakeup. A frame painted first
    /// would show the state between two steps of a task, such as no dialog
    /// between a closed dialog and the one the task opens next.
    pub(crate) fn drive_woken_lua_tasks(&mut self) {
        if self.lua.take_wakeups() {
            self.drive_lua_tasks();
        }
    }

    pub(crate) fn drive_lua_tasks(&mut self) {
        self.deliver_window_events();
        let work = self.lua.shared().begin_work();
        self.flush_lua_callbacks();
        let now = self.core.clock.instant_now();
        let lua = self.lua.execution();
        let outs = crate::lua::scope_app(self, move || lua.drive_tasks(now));
        // Drain ops pushed before the coroutine yielded so `OpenLuaDialog` sees created buffers.
        self.flush_lua_callbacks();
        smelt_harness::session_host::tools::apply_task_outputs(self, outs);
        self.flush_lua_callbacks();
        self.finish_lua_work(&work);
    }
}
