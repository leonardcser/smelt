//! What a session and a UI have in common: each is a [`Core`] with Lua
//! generations of its own, and each reports to its user.

use crate::lua::runtime::LuaExecution;
use crate::lua::{LuaController, LuaWorkGuard, PartRuntime, Wakeup};
use crate::messages::{MessageKind, Notice};
use crate::signals::{
    GenerationEvent, NoticeEvent, NoticeInvalidation, NotificationOperation, NotificationScope,
};
use crate::Core;
use std::any::Any;
use std::rc::Rc;

/// The source of what smelt itself tells the user.
const SMELT: &str = "smelt";

pub trait Part {
    type Runtime: PartRuntime;

    fn parts(&self) -> (&Core, &LuaController<Self::Runtime>);

    fn parts_mut(&mut self) -> (&mut Core, &mut LuaController<Self::Runtime>);

    /// Lends this part to Lua while `body` runs.
    fn enter<R>(&mut self, body: impl FnOnce() -> R) -> R;

    /// Runs what Lua queued besides signals, within one budget.
    fn flush_lua_callbacks(&mut self);

    /// Whether [`Self::flush_lua_callbacks`] has something to run, besides
    /// what every VM queues.
    fn queues_lua_work(&self) -> bool {
        false
    }

    /// Tells Lua what it has to know before a timer or task runs.
    fn before_lua(&mut self) {}

    /// Runs `body` with the VM, lending it this part.
    fn with_lua<R>(&mut self, body: impl FnOnce(&LuaExecution) -> R) -> R {
        let lua = self.parts().1.base().execution();
        self.enter(|| body(&lua))
    }

    /// Shows a notice, which the log holds already.
    fn emit_notice(&mut self, notice: NoticeEvent) {
        let signals = &mut self.parts_mut().0.signals;
        signals.emit_dyn("notice", Rc::new(notice));
    }

    /// Logs the notice before it is shown.
    fn record_scoped_notice(&mut self, notice: Notice, sticky: bool, scope: NotificationScope) {
        self.parts().1.base().shared().log_notice(&notice);
        self.emit_notice(NoticeEvent {
            notice,
            sticky,
            scope,
        });
    }

    fn record_notice(&mut self, kind: MessageKind, source: String, body: String) {
        let notice = Notice { kind, source, body };
        self.record_scoped_notice(notice, false, NotificationScope::Transient);
    }

    /// Shows a notice that the log already holds.
    fn show_notice(&mut self, notice: Notice) {
        self.emit_notice(NoticeEvent {
            notice,
            sticky: false,
            scope: NotificationScope::Transient,
        });
    }

    fn notify(&mut self, message: String) {
        self.record_notice(MessageKind::Info, SMELT.into(), message);
    }

    fn notify_warn(&mut self, message: String) {
        self.record_notice(MessageKind::Warning, SMELT.into(), message);
    }

    fn notify_error(&mut self, message: String) {
        self.record_notice(MessageKind::Error, SMELT.into(), message);
    }

    /// An error that stays until `scope` is over.
    fn notify_error_sticky(&mut self, scope: NotificationScope, message: String) {
        let notice = Notice {
            kind: MessageKind::Error,
            source: SMELT.into(),
            body: message,
        };
        self.record_scoped_notice(notice, true, scope);
    }

    fn notify_workspace_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Workspace, message);
    }

    fn notify_operation_error_sticky(&mut self, operation: NotificationOperation, message: String) {
        self.notify_error_sticky(NotificationScope::Operation(operation), message);
    }

    fn invalidate_notices(&mut self, event: NoticeInvalidation) {
        let signals = &mut self.parts_mut().0.signals;
        signals.emit_dyn("notice_invalidated", Rc::new(event));
    }

    fn dismiss_operation_notification(&mut self, operation: NotificationOperation) {
        self.invalidate_notices(NoticeInvalidation::Operation(operation));
    }

    /// Changes the signal `name`, which counts what outdated something.
    fn bump_epoch(&mut self, name: &str) {
        let signals = &mut self.parts_mut().0.signals;
        let next = signals.get::<u64>(name).unwrap_or_default().wrapping_add(1);
        signals.set_dyn(name, Rc::new(next));
    }

    /// Fires due timer callbacks. Recurring entries arm again, one-shots go.
    fn tick_timers(&mut self) {
        let (core, lua) = self.parts_mut();
        let due = core.timers.drain_due(&lua.base().lua);
        if due.is_empty() {
            return;
        }
        self.before_lua();
        self.parts().1.base().shared().request_frame();
        self.with_lua(|lua| {
            for func in due {
                let _perf = smelt_perf::perf::begin("lua:timer");
                if let Err(error) = func.call::<()>(()) {
                    lua.record_error(format!("timer: {error}"));
                }
            }
        });
    }

    /// Drains pending signal notifications and invokes subscribers.
    fn drain_signals_pending(&mut self) {
        let work = self.parts().1.base().shared().begin_work();
        if self.parts().0.signals.has_pending() {
            self.with_lua(|lua| lua.drain_signals());
        }
        self.finish_lua_work(&work);
    }

    /// Whether a budgeted pump left signals, commands or task resumes queued.
    fn has_queued_lua_work(&self) -> bool {
        let (core, lua) = self.parts();
        core.signals.has_pending()
            || lua.base().shared().has_pending_task_events()
            || self.queues_lua_work()
    }

    /// Drives reactive work within one shared callback and time budget. What
    /// remains keeps its queue position and wakes the event loop for another
    /// pass.
    fn pump_lua(&mut self) {
        if crate::host::host_access_active() {
            return;
        }
        let work = self.parts().1.base().shared().begin_work();
        while self.parts().1.base().shared().has_work_budget() {
            self.drain_signals_pending();
            self.flush_lua_callbacks();
            if !self.has_queued_lua_work() {
                break;
            }
        }
        self.finish_lua_work(&work);
    }

    fn finish_lua_work(&self, work: &LuaWorkGuard) {
        if !work.root {
            return;
        }
        // A dropped callback handle keeps its Lua value, and everything the
        // value captures, until the registry slot is expired.
        let lua = self.parts().1;
        lua.base().lua.expire_registry_values();
        if self.has_queued_lua_work() {
            let _ = lua.wakeup_sender().send(Wakeup::Work);
        }
    }

    fn record_lua_error(&mut self, message: String) {
        self.with_lua(|lua| lua.record_error(message));
    }

    /// Runs the committed generation's handlers of the built-in event `name`
    /// now, in subscription order, each with a fresh payload table. Returns
    /// one message per failed handler.
    fn emit_generation_event(&mut self, name: &str, payload: impl Any) -> Vec<String> {
        self.with_lua(|lua| lua.emit_event_now(name, Rc::new(payload)))
    }

    /// Ends the committed generation at process exit: its `unload` event fires,
    /// then its child processes are killed. Returns the handler errors.
    fn end_lua(&mut self, reason: &'static str) -> Vec<String> {
        let event = GenerationEvent {
            kind: "exit",
            reason: Some(reason),
        };
        let errors = self.emit_generation_event("unload", event);
        self.parts().1.base().shared().kill_children();
        errors
    }
}
