use smelt_core::part::Part;
use std::collections::VecDeque;
use std::time::Duration;

use super::TuiApp;

/// How long a dialog the agent opens ignores keys, so one typed as it appears
/// cannot answer it.
pub(crate) const DIALOG_KEY_GUARD_MS: u64 = 500;

/// A dialog the agent wants to open, held back while the user is busy or
/// answers another one.
pub(crate) enum DeferredDialog {
    Confirm(std::rc::Rc<smelt_core::signals::ConfirmRequested>),
    /// A dialog of a Lua task. `open` resumes the task with its reservation.
    Lua {
        id: u64,
        open: mlua::Function,
    },
}

impl DeferredDialog {
    pub(super) fn reason(&self) -> smelt_control::public_status::PublicReason {
        use smelt_control::public_status::PublicReason;
        match self {
            Self::Confirm(_) => PublicReason::Permission,
            Self::Lua { .. } => PublicReason::Question,
        }
    }
}

#[derive(Default)]
pub(crate) struct DeferredDialogs {
    queue: VecDeque<DeferredDialog>,
    next_lua_id: u64,
}

impl DeferredDialogs {
    pub(crate) fn push_confirm(
        &mut self,
        request: std::rc::Rc<smelt_core::signals::ConfirmRequested>,
    ) {
        self.queue.push_back(DeferredDialog::Confirm(request));
    }

    /// Drops the approval that became settled while it waited.
    pub(crate) fn settle_confirm(&mut self, request: &str) {
        self.queue.retain(
            |dialog| !matches!(dialog, DeferredDialog::Confirm(asked) if asked.request == request),
        );
    }

    /// Queue a Lua dialog and return the id that [`Self::cancel_lua`] takes.
    pub(crate) fn push_lua(&mut self, open: mlua::Function) -> u64 {
        self.next_lua_id += 1;
        let id = self.next_lua_id;
        self.queue.push_back(DeferredDialog::Lua { id, open });
        id
    }

    pub(crate) fn cancel_lua(&mut self, cancelled: u64) {
        self.queue
            .retain(|dialog| !matches!(dialog, DeferredDialog::Lua { id, .. } if *id == cancelled));
    }

    pub(crate) fn pop(&mut self) -> Option<DeferredDialog> {
        self.queue.pop_front()
    }

    /// The dialogs that wait, in the order they open.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &DeferredDialog> {
        self.queue.iter()
    }
}

impl TuiApp {
    pub(crate) fn open_docked_dialog(
        &mut self,
        layout: crate::lua::api::overlay_layout::LayoutNode,
        height: smelt_edit::Constraint,
        min_height: Option<smelt_edit::Constraint>,
        max_height: Option<smelt_edit::Constraint>,
        for_agent: bool,
        resizable: bool,
    ) -> Result<(smelt_edit::ContainerId, smelt_edit::ModalId), String> {
        let mut leaves = Vec::new();
        let tree = crate::lua::ui_ops::build_layout_tree(self, &layout, &mut leaves)?;
        crate::lua::ui_ops::validate_split_mounts(&tree, self.ui.layout_trees(), |_| false)?;
        if leaves.is_empty() {
            return Err("dialog requires at least one window leaf".into());
        }

        let resize = if resizable {
            smelt_edit::ResizeConfig {
                top: true,
                right: false,
                bottom: false,
                left: false,
                corners: false,
            }
        } else {
            smelt_edit::ResizeConfig::none()
        };
        let (id, modal) = self.ui.docked_surface_open(
            tree,
            leaves,
            smelt_edit::DockedSurfaceConfig {
                height,
                min_height,
                max_height,
                resize,
                for_agent,
            },
        );
        self.core.signals.publish_if_changed("docked_dialog", true);
        self.refresh_main_layout();
        self.ui.focus_active_modal();
        Ok((id, modal))
    }

    /// Never displace a user-owned focus scope, including a picker borrowing
    /// another window's input.
    fn user_owns_focus(&self) -> bool {
        let own_modal = self.ui.active_modal().is_some() && !self.modal_is_for_agent();
        let own_overlay = self
            .ui
            .focused_overlay()
            .and_then(|id| self.ui.overlay(id))
            .is_some_and(|overlay| !overlay.for_agent);
        own_modal
            || own_overlay
            || self
                .ui
                .focus()
                .and_then(|win| self.ui.overlay_for_input(win))
                .is_some()
    }

    /// Whether a dialog of the agent must wait: for the user to finish what
    /// they do, or to answer the request the agent already has open.
    fn agent_dialogs_wait(&mut self) -> bool {
        if self.overlays.dialog_is_reserved() || self.modal_is_for_agent() || self.user_owns_focus()
        {
            return true;
        }
        self.with_ui_lua(|lua| lua.defer_dialog()) || self.user_owns_focus()
    }

    /// Whether a new dialog of the agent can open now, ahead of none that wait.
    pub(crate) fn agent_dialog_can_open(&mut self) -> bool {
        self.overlays.deferred_dialogs().iter().next().is_none() && !self.agent_dialogs_wait()
    }

    /// Open the dialogs the agent has waiting, one at a time, once the user is
    /// free for them.
    pub(crate) fn open_deferred_dialogs(&mut self) {
        while self.overlays.deferred_dialogs().iter().next().is_some() && !self.agent_dialogs_wait()
        {
            match self.overlays.deferred_dialogs_mut().pop() {
                Some(DeferredDialog::Confirm(request)) => self.open_approval(request),
                Some(DeferredDialog::Lua { open, .. }) => {
                    let reservation = self.reserve_agent_dialog();
                    if let Err(error) = self.enter(|| open.call::<()>(reservation)) {
                        self.record_lua_error(error.to_string());
                    }
                    // Resume the task now, so its dialog is in the next frame.
                    self.flush_lua_callbacks();
                    self.drive_lua_tasks();
                }
                None => return,
            }
        }
    }

    /// When to look again whether the dialogs that wait can open: the check of
    /// `smelt.dialog.defer` can change its mind without any event.
    pub(crate) fn deferred_dialog_delay(&self) -> Option<Duration> {
        self.overlays
            .deferred_dialogs()
            .iter()
            .next()
            .map(|_| Duration::from_millis(100))
    }

    fn open_approval(&mut self, request: std::rc::Rc<smelt_core::signals::ConfirmRequested>) {
        let name = request.request.clone();
        self.guard_dialog_keys();
        self.core
            .signals
            .set_dyn("confirm_requested", request.clone());
        let previous = self.ui.active_modal_owner();
        let opened = self.with_ui_lua(|lua| lua.fire_confirm_open(request));
        let owner = self
            .ui
            .active_modal_owner()
            .filter(|owner| Some(*owner) != previous);
        if opened && self.modal_is_for_agent() {
            self.overlays.open_approval = owner.map(|owner| (owner, name));
            return;
        }
        // The session goes on waiting for any of its UIs.
        if owner.is_some() {
            self.close_active_modal();
        }
        self.notify_error(
            "a call waits for approval, but `smelt.confirm.open` opened no dialog with `for_agent`"
                .into(),
        );
    }

    /// Hold the agent's place on screen for a Lua request.
    fn reserve_agent_dialog(&mut self) -> crate::lua::api::dialog::LuaDialogReservation {
        self.guard_dialog_keys();
        crate::lua::api::dialog::LuaDialogReservation::new(self.overlays.reserve_dialog())
    }

    /// Ignore keys for a moment as a dialog of the agent takes the keyboard.
    pub(crate) fn guard_dialog_keys(&mut self) {
        self.timers.dialog_key_guard =
            Some(self.core.clock.instant_now() + Duration::from_millis(DIALOG_KEY_GUARD_MS));
    }

    /// Whether the dialog on top opened so recently that keys are ignored.
    pub(crate) fn dialog_keys_guarded(&self) -> bool {
        self.modal_is_for_agent()
            && self
                .timers
                .dialog_key_guard
                .is_some_and(|until| self.core.clock.instant_now() < until)
    }

    pub(crate) fn close_docked_dialog(&mut self, id: smelt_edit::ContainerId) {
        let Some(dialog) = self.ui.docked_surface_remove(id) else {
            return;
        };
        let leaves = self
            .ui
            .modal_leaves(dialog.modal())
            .unwrap_or_default()
            .to_vec();
        self.release_approval(smelt_edit::ModalOwner::Docked(id));
        let released = self.ui.modal_close(dialog.modal());
        self.release_lua_callbacks(released);

        // Remove the dialog subtree before destroying its windows, so the root
        // composer never observes dangling leaves.
        self.refresh_main_layout();
        for leaf in leaves {
            self.prompt.placeholders.clear(leaf);
            let released = self.ui.win_close(leaf);
            self.release_lua_callbacks(released);
        }
        if self.ui.focus().is_none() && !self.ui.focus_active_modal() {
            self.ui.set_focus(self.app_focus.win());
        }
        self.core
            .signals
            .publish_if_changed("docked_dialog", self.ui.active_docked_surface().is_some());
    }

    pub(crate) fn toggle_docked_dialog_expanded(&mut self, id: smelt_edit::ContainerId) {
        if self.ui.docked_surface_toggle_expanded(id) {
            self.refresh_main_layout();
        }
    }

    pub(crate) fn active_docked_dialog(&self) -> Option<smelt_edit::ContainerId> {
        self.ui.active_docked_surface()
    }

    pub(crate) fn has_docked_dialog(&self) -> bool {
        self.ui.active_docked_surface().is_some()
    }

    pub(crate) fn close_active_modal(&mut self) -> bool {
        let Some(owner) = self.ui.active_modal_owner() else {
            return false;
        };
        match owner {
            smelt_edit::ModalOwner::Docked(dialog) => self.close_docked_dialog(dialog),
            smelt_edit::ModalOwner::Overlay(overlay) => self.close_overlay(overlay),
        }
        true
    }

    /// Reserve the agent's place on screen for a Lua request, unless the
    /// request has to wait.
    pub(crate) fn claim_agent_dialog(
        &mut self,
    ) -> Option<crate::lua::api::dialog::LuaDialogReservation> {
        self.agent_dialog_can_open()
            .then(|| self.reserve_agent_dialog())
    }
}
