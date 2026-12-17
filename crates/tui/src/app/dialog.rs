use std::time::Duration;

use super::{
    DeferredDialog, NotificationLifetime, SessionControl, SuspendedNotification,
    SuspendedNotificationLifetime, TuiApp,
};
use smelt_harness::session_host::dispatch::Origin;

/// Rows a dialog that blocks the agent takes on a short terminal before it
/// leaves any to the transcript: enough for a plain approval.
const DECISION_ROWS: u16 = 10;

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
        let first_dialog = self.ui.active_docked_surface().is_none();
        let (id, modal) = self.ui.docked_surface_open(
            tree,
            leaves,
            crate::smelt_edit::DockedSurfaceConfig {
                height,
                min_height,
                max_height,
                resize,
                fit_reserved_rows: crate::app::DOCKED_DIALOG_TRANSCRIPT_ROWS.saturating_add(1),
                // A decision the agent waits for shows before the transcript.
                fit_min_rows: if blocks_agent { DECISION_ROWS } else { 1 },
                blocks_agent,
            },
        );
        if first_dialog {
            self.suspend_notification_for_dialog();
        }
        self.refresh_main_layout();
        self.ui.focus_active_modal();
        Ok((id, modal))
    }

    /// Whether a dialog the agent opens has to wait: the user is typing a
    /// prompt, or reads a view or picker they opened.
    pub(crate) fn agent_dialogs_wait(&self) -> bool {
        let typing = self.typed_within_confirm_defer() && !self.prompt_buf().source().is_empty();
        let own_modal = self.ui.active_modal().is_some() && !self.modal_blocks_agent();
        let own_overlay = self
            .ui
            .focused_overlay()
            .and_then(|id| self.ui.overlay(id))
            .is_some_and(|overlay| !overlay.blocks_agent);
        typing || own_modal || own_overlay || self.overlays.prompt_picker().is_some()
    }

    /// Unlike parallel approvals, a new question or a queued dialog waits
    /// for the current agent decision to finish too.
    pub(crate) fn ready_for_question(&self) -> bool {
        !self.modal_blocks_agent() && !self.agent_dialogs_wait()
    }

    /// Open the dialogs the agent has waiting, one at a time, once the user is
    /// free for them.
    pub(crate) fn open_deferred_dialogs(&mut self) {
        if !self.conversation.is_active() {
            self.overlays
                .deferred_dialogs_mut()
                .cancel_origin(Origin::Turn);
        }
        while self.overlays.deferred_dialog().is_some() && self.ready_for_question() {
            match self.overlays.deferred_dialogs_mut().pop() {
                Some(DeferredDialog::Confirm { request, origin }) => {
                    let control = SessionControl::NeedsConfirm(request);
                    match origin {
                        Origin::Turn => {
                            let end = self
                                .with_dispatched_turn(|app, turn| {
                                    app.dispatch_control(control, turn)
                                })
                                .expect("a deferred approval belongs to the active turn");
                            if let SessionControl::End(end) = end {
                                self.discard_turn(end);
                            }
                        }
                        Origin::NativeSession => self.dispatch_native_control(control),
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
        let released = self.ui.modal_close(dialog.modal());
        self.release_lua_callbacks(released);

        // Remove the dialog subtree before destroying its windows, so the root
        // composer never observes dangling leaves.
        self.refresh_main_layout();
        for leaf in leaves {
            self.prompt.clear_placeholder(leaf);
            let released = self.ui.win_close(leaf);
            self.release_lua_callbacks(released);
        }
        if self.ui.focus().is_none() && !self.ui.focus_active_modal() {
            self.ui.set_focus(self.app_focus.win());
        }
        if self.ui.active_docked_surface().is_none() {
            self.resume_notification_after_dialog();
        }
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

    /// Build the canonical transcript-dialog stage placed by the root composer.
    pub(crate) fn docked_dialog_stage_layout(
        &mut self,
        id: crate::smelt_edit::ContainerId,
    ) -> Option<crate::smelt_edit::LayoutTree> {
        let transcript_height = if self.ui.docked_surface(id)?.expanded() {
            crate::smelt_edit::Constraint::Length(crate::app::DOCKED_DIALOG_TRANSCRIPT_ROWS)
        } else {
            crate::smelt_edit::Constraint::Fill
        };
        let dialog_height = self.ui.docked_surface_height(id)?;
        let dialog = self.ui.docked_surface_layout(id)?;
        Some(crate::smelt_edit::LayoutTree::vbox(vec![
            (
                transcript_height,
                crate::smelt_edit::LayoutTree::leaf(crate::app::TRANSCRIPT_WIN),
            ),
            (dialog_height, dialog),
        ]))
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

    fn suspend_notification_for_dialog(&mut self) {
        let Some(notification) = self.overlays.take_notification() else {
            return;
        };
        let now = self.core.clock.instant_now();
        let lifetime = match notification.lifetime {
            NotificationLifetime::Timed { expires_at } => {
                SuspendedNotificationLifetime::Timed(expires_at.saturating_duration_since(now))
            }
            NotificationLifetime::Sticky => SuspendedNotificationLifetime::Sticky,
        };
        self.close_overlay_leaf(notification.win);
        self.overlays
            .install_suspended_notification(SuspendedNotification {
                lifetime,
                kind: notification.kind,
                summary: notification.summary,
                scope: notification.scope,
            });
    }

    fn resume_notification_after_dialog(&mut self) {
        let Some(notification) = self.overlays.take_suspended_notification() else {
            return;
        };
        let lifetime = match notification.lifetime {
            SuspendedNotificationLifetime::Timed(remaining) => {
                if remaining == Duration::ZERO {
                    return;
                }
                NotificationLifetime::Timed {
                    expires_at: self.core.clock.instant_now() + remaining,
                }
            }
            SuspendedNotificationLifetime::Sticky => NotificationLifetime::Sticky,
        };
        self.open_notification(
            notification.kind,
            &notification.summary,
            lifetime,
            notification.scope,
        );
    }
}
