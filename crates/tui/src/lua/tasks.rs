//! TUI-specific callback queueing methods on `LuaRuntime`.

use super::LuaRuntime;

#[cfg(test)]
use std::sync::atomic::Ordering;

impl LuaRuntime {
    /// Register a Lua callable under a fresh u64 id. Test-only - production uses
    /// [`crate::lua::register_callback_handle`] directly.
    #[cfg(test)]
    pub(super) fn register_callback(&self, func: mlua::Function) -> mlua::Result<u64> {
        let handle = smelt_core::lua::LuaHandle::from_func(&self.lua, func)?;
        let id = self
            .shared
            .session
            .next_callback_id
            .fetch_add(1, Ordering::Relaxed);
        if let Ok(mut cbs) = self.shared.callbacks.lock() {
            cbs.insert(id, handle);
        }
        Ok(id)
    }

    /// Invoke a registered callback with a payload table. Test-only - production uses
    /// the two-phase [`Self::prepare_invocation`] / call split to avoid borrow conflicts.
    #[cfg(test)]
    pub(super) fn invoke_callback(
        &self,
        handle: crate::smelt_edit::LuaHandle,
        win: crate::smelt_edit::WinId,
        payload: &crate::smelt_edit::Payload,
    ) {
        if let Some((func, payload_table)) = self.prepare_invocation(handle, win, payload) {
            if let Err(e) = func.call::<()>(payload_table) {
                self.record_error(format!("callback `{}`: {e}", handle.0));
            }
        }
    }

    fn callback(&self, handle: crate::smelt_edit::LuaHandle) -> Option<mlua::Function> {
        let cbs = self.shared.callbacks.lock().ok()?;
        let handle = cbs.get(&handle.0)?;
        self.lua.registry_value(&handle.key).ok()
    }

    /// Whether `callback` can see the payload of its event.
    pub(crate) fn reads_payload(&self, callback: &crate::smelt_edit::Callback) -> bool {
        match callback {
            crate::smelt_edit::Callback::Rust(_) => true,
            crate::smelt_edit::Callback::Lua(handle) => self
                .callback(*handle)
                .is_some_and(|func| takes_arguments(&func)),
        }
    }

    /// Build the `mlua::Function` and payload table for a queued invocation without calling Lua.
    /// Splitting preparation from the call releases runtime borrows before the Lua body enters
    /// its capability scope. Returns `None` if the handle is dropped or payload construction fails.
    pub(crate) fn prepare_invocation(
        &self,
        handle: crate::smelt_edit::LuaHandle,
        win: crate::smelt_edit::WinId,
        payload: &crate::smelt_edit::Payload,
    ) -> Option<(mlua::Function, mlua::Value)> {
        let func = self.callback(handle)?;
        // Prompt observers that read cursor-local state need no text snapshot.
        if !takes_arguments(&func) {
            return Some((func, mlua::Value::Nil));
        }
        let payload_table = match self.lua.create_table() {
            Ok(t) => t,
            Err(e) => {
                self.record_error(format!("callback payload: {e}"));
                return None;
            }
        };
        if let Err(e) = populate_payload_table(&self.lua, &payload_table, payload) {
            self.record_error(format!("callback payload: {e}"));
            return None;
        }
        if let Err(e) = payload_table.set("leaf", win.0) {
            self.record_error(format!("callback payload: {e}"));
            return None;
        }
        Some((func, mlua::Value::Table(payload_table)))
    }

    /// Queue callbacks while the dispatcher borrows `Ui`. The host drains
    /// them once Lua can safely borrow the UI again.
    pub(crate) fn ui_callback(
        &self,
    ) -> impl FnMut(
        crate::smelt_edit::LuaHandle,
        crate::smelt_edit::WinId,
        &crate::smelt_edit::Payload,
    ) + '_ {
        move |handle, win, payload| {
            if let Ok(mut q) = self.shared.pending_invocations.lock() {
                q.push_back(crate::lua::PendingInvocation {
                    handle,
                    win,
                    payload: payload.clone(),
                });
            }
        }
    }

    /// Take one invocation, leaving the remainder in registration order.
    pub(crate) fn pop_invocation(&self) -> Option<crate::lua::PendingInvocation> {
        self.shared.pending_invocations.lock().ok()?.pop_front()
    }
}

/// A function without parameters cannot inspect its event.
fn takes_arguments(func: &mlua::Function) -> bool {
    let info = func.info();
    info.num_params > 0 || info.is_vararg
}

/// Fill a Lua table with fields derived from `payload`.
fn populate_payload_table(
    lua: &mlua::Lua,
    table: &mlua::Table,
    payload: &crate::smelt_edit::Payload,
) -> mlua::Result<()> {
    match payload {
        crate::smelt_edit::Payload::None => Ok(()),
        crate::smelt_edit::Payload::Key { code, mods } => {
            table.set("code", format!("{code:?}"))?;
            table.set("mods", format!("{mods:?}"))?;
            Ok(())
        }
        crate::smelt_edit::Payload::Paste { content } => table.set("text", content.clone()),
        crate::smelt_edit::Payload::Selection { index } => table.set("index", *index + 1),
        // Keep retained event text visible to Lua's memory accounting.
        crate::smelt_edit::Payload::Text { content } => {
            table.set("text", lua.create_string(content.as_bytes())?)
        }
        crate::smelt_edit::Payload::Mouse {
            x,
            y,
            button,
            ctrl,
            clicks,
            wheel,
            title,
        } => {
            if let Some((dx, dy)) = wheel {
                table.set("dx", *dx)?;
                table.set("dy", *dy)?;
            }
            if let Some(count) = clicks {
                table.set("clicks", *count)?;
            }
            table.set("ctrl", *ctrl)?;
            table.set("x", *x)?;
            table.set("y", *y)?;
            if let Some(title) = title {
                table.set("title", title.as_ref())?;
            }
            if let Some(button) = button {
                table.set(
                    "button",
                    match button {
                        crate::smelt_edit::MouseButton::Left => "left",
                        crate::smelt_edit::MouseButton::Right => "right",
                        crate::smelt_edit::MouseButton::Middle => "middle",
                    },
                )?;
            }
            Ok(())
        }
        crate::smelt_edit::Payload::Scroll { top, follow } => {
            table.set("top", *top + 1)?;
            table.set("follow", *follow)?;
            Ok(())
        }
        crate::smelt_edit::Payload::Cursor { row } => table.set("row", *row + 1),
        crate::smelt_edit::Payload::Rect {
            x,
            y,
            width,
            height,
            content_width,
        } => {
            table.set("x", *x)?;
            table.set("y", *y)?;
            table.set("width", *width)?;
            table.set("height", *height)?;
            table.set("content_width", *content_width)?;
            Ok(())
        }
    }
}
