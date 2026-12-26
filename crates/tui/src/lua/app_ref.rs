//! Scoped TUI host access for Lua bindings.
//!
//! TUI and Core capabilities use separate scoped slots. The Core slot contains a
//! zero-state bridge that enters the TUI slot only for a synchronous Core
//! callback, so no overlapping mutable frontend and Core borrows are installed.

use crate::app::viewer::ViewerAccess;
use crate::app::TuiApp;
use crate::lua::ui_ops;
use scoped_tls_hkt::scoped_thread_local;
use smelt_control::Action;
use smelt_core::host::{ExitStatus, LuaPart, LuaSession};
use smelt_core::part::Part;

pub(crate) enum DeferredLuaOperation {
    WindowKeymap {
        window: smelt_edit::WinId,
        key: smelt_edit::KeyBind,
        callback_id: u64,
    },
    WindowEvent {
        window: smelt_edit::WinId,
        event: smelt_edit::WinEvent,
        callback_id: u64,
    },
    PaintEvent {
        paint: smelt_edit::layout::PaintId,
        event: smelt_edit::WinEvent,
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
    }
}

impl smelt_core::host::LuaHost for TuiCoreBridge {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut smelt_core::Core)) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| callback(&mut app.core));
        }
    }

    fn with_session(&mut self, callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        let shown = try_with_app(|app| {
            let mut session = ViewerAccess::of(app);
            if let Some(session) = &mut session {
                callback(session);
            }
            session.is_some()
        });
        shown.unwrap_or(false)
    }

    fn with_part(&mut self, callback: &mut dyn FnMut(&mut dyn LuaPart)) -> bool {
        try_with_app(|app| callback(app)).is_some()
    }

    fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| app.show_notice(notice));
        }
    }
}

impl LuaPart for TuiApp {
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
        self.act_in_session("withdraw the restart", Action::WithdrawRestart)
    }

    fn show_session(&mut self, id: String) -> Result<(), String> {
        self.show_saved_session(&id, Some(smelt_control::Afterwards::Finish));
        Ok(())
    }

    fn settings_written(&mut self) {
        self.lifecycle.schedule_reconcile();
    }
}

/// Lend `app` to Lua for the dynamic extent of one Lua entry.
pub(crate) fn scope_app<R>(app: &mut TuiApp, body: impl FnOnce() -> R) -> R {
    #[cfg(any(test, feature = "harness"))]
    let _runtime = smelt_harness::testing::enter_runtime();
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

    #[test]
    fn nested_scope_restores_the_outer_app() {
        let mut outer = crate::app::test_harness::TestApp::builder().build();
        let mut nested = crate::app::test_harness::TestApp::builder().build();
        let (outer_id, nested_id) = (outer.session_id(), nested.session_id());
        outer.tui.core.config.settings.fast_mode = false;
        nested.tui.core.config.settings.fast_mode = true;
        let shown = || with_app(|app| app.session_id().to_owned()).unwrap();

        scope_app(&mut outer.tui, || {
            assert_eq!(shown(), outer_id);
            scope_app(&mut nested.tui, || {
                assert_eq!(shown(), nested_id);
                assert!(
                    smelt_core::host::with_core(|core| core.config.settings.fast_mode).unwrap()
                );
            });
            assert_eq!(shown(), outer_id);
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
            assert!(try_with_app(|_| ()).is_some());
        });
    }
}
