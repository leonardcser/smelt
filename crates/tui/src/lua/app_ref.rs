//! Scoped TUI host access for Lua bindings.
//!
//! TUI and Core capabilities use separate scoped slots. The Core slot contains a
//! zero-state bridge that enters the TUI slot only for a synchronous Core
//! callback, so no overlapping mutable frontend and Core borrows are installed.

use crate::app::TuiApp;
use crate::lua::ui_ops;
use scoped_tls_hkt::scoped_thread_local;
use smelt_harness::session_host::{operations, schedule};

pub(crate) enum DeferredLuaOperation {
    WindowKeymap {
        window: crate::smelt_edit::WinId,
        key: crate::smelt_edit::KeyBind,
        callback_id: u64,
    },
    WindowEvent {
        window: crate::smelt_edit::WinId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    },
    PaintEvent {
        paint: crate::smelt_edit::layout::PaintId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    },
}

thread_local! {
    static DEFERRED_LUA_OPERATIONS: std::cell::RefCell<Vec<DeferredLuaOperation>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn defer_registered_lua_operation(
    shared: &std::sync::Arc<crate::lua::LuaShared>,
    callback_id: u64,
    operation: DeferredLuaOperation,
) -> bool {
    let registered = shared
        .callbacks
        .lock()
        .is_ok_and(|callbacks| callbacks.contains_key(&callback_id));
    if registered {
        DEFERRED_LUA_OPERATIONS.with(|operations| operations.borrow_mut().push(operation));
    }
    registered
}

impl smelt_core::host::LuaSession for TuiApp {
    fn session_id(&self) -> String {
        self.conversation.session().id.clone()
    }

    fn status(&self) -> smelt_core::host::SessionStatus {
        self.session_status()
    }

    fn submit(&mut self, text: String, reply: smelt_core::host::TurnReply) -> Result<(), String> {
        if !self.agent_session() {
            return Err("no agent session is running".into());
        }
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        schedule::submit(
            self,
            schedule::Literal {
                text,
                sent_at_ms,
                reply: Some(reply),
            },
        )
    }

    fn ask_private(&mut self, text: String, done: smelt_core::host::QuestionReply) {
        operations::ask(self, text, done);
    }

    fn queue_command(&mut self, command: smelt_core::lua::Invocation) -> Result<(), String> {
        self.lua.shared().queue_command(command)
    }

    fn operations(&mut self) -> &mut dyn smelt_core::host::SessionOps {
        self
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

    fn turn_epoch(&self) -> String {
        self.conversation.runtime.turns.epoch()
    }

    fn ask(
        &mut self,
        system: Option<String>,
        request: smelt_core::lua::ask::AskRequest,
    ) -> Result<(), String> {
        smelt_harness::session_host::ask::send(self, system, request)
    }

    fn begin_context_recalculation(
        &mut self,
        label: String,
    ) -> Box<dyn smelt_core::host::ContextWork> {
        Box::new(self.begin_context_recalculation(label))
    }

    fn set_compaction_preview(&mut self, summary: Option<String>) {
        match summary {
            Some(summary) => self.update_compaction_preview(summary),
            None => self.clear_compaction_preview(),
        }
    }
}

fn drain_deferred_lua_operations(app: &mut TuiApp) {
    let operations =
        DEFERRED_LUA_OPERATIONS.with(|operations| std::mem::take(&mut *operations.borrow_mut()));
    for operation in operations {
        match operation {
            DeferredLuaOperation::WindowKeymap {
                window,
                key,
                callback_id,
            } => {
                ui_ops::clear_window_keymap(app, window, key, callback_id);
            }
            DeferredLuaOperation::WindowEvent {
                window,
                event,
                callback_id,
            } => {
                ui_ops::clear_window_event(app, window, event, callback_id);
            }
            DeferredLuaOperation::PaintEvent {
                paint,
                event,
                callback_id,
            } => {
                ui_ops::clear_paint_event(app, paint, event, callback_id);
            }
        }
    }
}

scoped_thread_local!(static mut TUI_APP: for<'a> &'a mut TuiApp);

struct TuiCoreBridge;

struct DeferredLuaDrain;

impl Drop for DeferredLuaDrain {
    fn drop(&mut self) {
        TUI_APP.with(drain_deferred_lua_operations);
        TUI_APP.with(crate::app::host_dispatch::drain_deferred_host_replies);
    }
}

impl smelt_core::host::LuaHost for TuiCoreBridge {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut smelt_core::Core)) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| callback(&mut app.core));
        }
    }

    fn with_session(
        &mut self,
        callback: &mut dyn FnMut(&mut dyn smelt_core::host::LuaSession),
    ) -> bool {
        try_with_app(|app| callback(app)).is_some()
    }

    fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| app.show_notice(notice));
        }
    }
}

#[cfg(any(test, feature = "harness"))]
fn harness_async_runtime() -> &'static tokio::runtime::Handle {
    static HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
    HANDLE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("smelt-harness-async".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build harness async runtime");
                tx.send(runtime.handle().clone())
                    .expect("publish harness async runtime");
                runtime.block_on(std::future::pending::<()>());
            })
            .expect("start harness async runtime");
        rx.recv().expect("receive harness async runtime")
    })
}

/// Lend `app` to Lua for the dynamic extent of one Lua entry.
pub(crate) fn scope_app<R>(app: &mut TuiApp, body: impl FnOnce() -> R) -> R {
    #[cfg(any(test, feature = "harness"))]
    let _runtime = tokio::runtime::Handle::try_current()
        .is_err()
        .then(|| harness_async_runtime().enter());
    TUI_APP.set(app, || {
        let mut core = TuiCoreBridge;
        smelt_core::host::scope_host(&mut core, || {
            let drain = DeferredLuaDrain;
            let output = body();
            drop(drain);
            output
        })
    })
}

pub(crate) fn ui_host_available() -> bool {
    TUI_APP.is_set()
}

/// Run `callback` on the app lent to Lua. `None` without one, or while it is
/// already borrowed: declarations and userdata methods can run outside a scope,
/// so this checks here rather than assuming a registration gate ran first.
pub(crate) fn try_with_app<R>(callback: impl FnOnce(&mut TuiApp) -> R) -> Option<R> {
    TUI_APP.is_set().then(|| {
        TUI_APP.with(|app| {
            drain_deferred_lua_operations(app);
            callback(app)
        })
    })
}

/// [`try_with_app`], raising a Lua error without an app.
pub(crate) fn with_app<R>(callback: impl FnOnce(&mut TuiApp) -> R) -> mlua::Result<R> {
    try_with_app(callback)
        .ok_or_else(|| mlua::Error::runtime("operation requires an active terminal UI"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_core::host::LuaSession as _;

    #[test]
    fn nested_scope_restores_the_outer_app() {
        let mut outer = crate::app::test_harness::TestApp::builder().build();
        let mut nested = crate::app::test_harness::TestApp::builder().build();
        outer.tui.conversation.document_mut().session_mut().id = "outer".into();
        outer.tui.core.config.settings.fast_mode = false;
        nested.tui.conversation.document_mut().session_mut().id = "nested".into();
        nested.tui.core.config.settings.fast_mode = true;

        scope_app(&mut outer.tui, || {
            assert_eq!(with_app(|app| app.session_id()).unwrap(), "outer");
            scope_app(&mut nested.tui, || {
                assert_eq!(with_app(|app| app.session_id()).unwrap(), "nested");
                assert!(
                    smelt_core::host::with_core(|core| core.config.settings.fast_mode).unwrap()
                );
            });
            assert_eq!(with_app(|app| app.session_id()).unwrap(), "outer");
            assert!(!smelt_core::host::with_core(|core| core.config.settings.fast_mode).unwrap());
        });
        assert!(try_with_app(|_| ()).is_none());
    }

    #[test]
    fn capability_borrow_cannot_alias_itself() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        scope_app(&mut app.tui, || {
            with_app(|app| {
                assert!(!app.session_id().is_empty());
                assert!(try_with_app(|_| ()).is_none());
                assert!(smelt_core::host::try_with_core(|_| ()).is_none());
            })
            .unwrap();
            assert!(try_with_app(|app| app.session_id()).is_some());
        });
    }
}
