use std::time::Duration;

use super::{DeferredDialog, SessionControl, TuiApp};
use smelt_harness::session_host::dispatch::Origin;

impl TuiApp {
    pub(crate) fn open_docked_dialog(
        &mut self,
        layout: crate::lua::api::overlay_layout::LayoutNode,
        height: crate::smelt_edit::Constraint,
        min_height: Option<crate::smelt_edit::Constraint>,
        max_height: Option<crate::smelt_edit::Constraint>,
        blocks_agent: bool,
        resizable: bool,
    ) -> Result<(crate::smelt_edit::ContainerId, crate::smelt_edit::ModalId), String> {
        let mut leaves = Vec::new();
        let tree = crate::lua::ui_ops::build_layout_tree(self, &layout, &mut leaves)?;
        crate::lua::ui_ops::validate_split_mounts(&tree, self.ui.layout_trees(), |_| false)?;
        if leaves.is_empty() {
            return Err("dialog requires at least one window leaf".into());
        }

        let resize = if resizable {
            crate::smelt_edit::ResizeConfig {
                top: true,
                right: false,
                bottom: false,
                left: false,
                corners: false,
            }
        } else {
            crate::smelt_edit::ResizeConfig::none()
        };
        let (id, modal) = self.ui.docked_surface_open(
            tree,
            leaves,
            crate::smelt_edit::DockedSurfaceConfig {
                height,
                min_height,
                max_height,
                resize,
                blocks_agent,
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
        let own_modal = self.ui.active_modal().is_some() && !self.modal_blocks_agent();
        let own_overlay = self
            .ui
            .focused_overlay()
            .and_then(|id| self.ui.overlay(id))
            .is_some_and(|overlay| !overlay.blocks_agent);
        own_modal
            || own_overlay
            || self
                .ui
                .focus()
                .and_then(|win| self.ui.overlay_for_input(win))
                .is_some()
    }

    /// Unlike parallel approvals, a new question or a queued dialog waits
    /// for the current agent decision to finish too.
    pub(crate) fn can_focus_question(&mut self) -> bool {
        !self.modal_blocks_agent() && !self.agent_dialogs_wait()
    }

    pub(crate) fn agent_dialogs_wait(&mut self) -> bool {
        if self.user_owns_focus() {
            return true;
        }
        let lua = self.lua.execution();
        crate::lua::scope_app(self, || lua.defer_dialog()) || self.user_owns_focus()
    }

    /// Open the dialogs the agent has waiting, one at a time, once the user is
    /// free for them.
    pub(crate) fn open_deferred_dialogs(&mut self) {
        if !self.conversation.is_active() {
            self.overlays
                .deferred_dialogs_mut()
                .cancel_origin(Origin::Turn);
        }
        while self.overlays.deferred_dialog().is_some() && self.can_focus_question() {
            match self.overlays.deferred_dialogs_mut().pop() {
                Some(DeferredDialog::Confirm { request, origin }) => {
                    let control = SessionControl::NeedsConfirm(request);
                    match origin {
                        Origin::Turn => {
                            self.with_dispatched_turn(|app, turn| {
                                app.dispatch_scoped_control(control, &mut turn.pending, None);
                            })
                            .expect("a deferred approval belongs to the active turn");
                        }
                        Origin::NativeSession => {
                            let mut pending = std::mem::take(&mut self.native_ui.pending);
                            self.dispatch_scoped_control(control, &mut pending, None);
                            self.native_ui.pending = pending;
                        }
                    }
                }
                Some(DeferredDialog::Lua { open, .. }) => {
                    // The task opens its dialog once it resumes.
                    self.guard_dialog_keys();
                    if let Err(error) = crate::lua::scope_app(self, || open.call::<()>(())) {
                        self.record_lua_error(error.to_string());
                    }
                    return;
                }
                None => return,
            }
        }
    }

    /// Ignore keys for a moment as a dialog of the agent takes the keyboard.
    pub(crate) fn guard_dialog_keys(&mut self) {
        self.timers.dialog_key_guard = Some(
            self.core.clock.instant_now() + Duration::from_millis(crate::app::DIALOG_KEY_GUARD_MS),
        );
    }

    /// Whether the dialog on top opened so recently that keys are ignored.
    pub(crate) fn dialog_keys_guarded(&self) -> bool {
        self.modal_blocks_agent()
            && self
                .timers
                .dialog_key_guard
                .is_some_and(|until| self.core.clock.instant_now() < until)
    }

    pub(crate) fn close_docked_dialog(&mut self, id: crate::smelt_edit::ContainerId) {
        let Some(dialog) = self.ui.docked_surface_remove(id) else {
            return;
        };
        let leaves = self
            .ui
            .modal_leaves(dialog.modal())
            .unwrap_or_default()
            .to_vec();
        self.release_approval(crate::smelt_edit::ModalOwner::Docked(id));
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

    pub(crate) fn toggle_docked_dialog_expanded(&mut self, id: crate::smelt_edit::ContainerId) {
        if self.ui.docked_surface_toggle_expanded(id) {
            self.refresh_main_layout();
        }
    }

    pub(crate) fn active_docked_dialog(&self) -> Option<crate::smelt_edit::ContainerId> {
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
            crate::smelt_edit::ModalOwner::Docked(dialog) => self.close_docked_dialog(dialog),
            crate::smelt_edit::ModalOwner::Overlay(overlay) => self.close_overlay(overlay),
        }
        true
    }

    /// Whether the user is free for a dialog of the agent, which then opens
    /// next.
    pub(crate) fn claim_agent_dialog(&mut self) -> bool {
        let free = self.overlays.deferred_dialog().is_none() && self.can_focus_question();
        if free {
            self.guard_dialog_keys();
        }
        free
    }
}
