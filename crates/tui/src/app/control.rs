use super::TuiApp;
use smelt_core::host::SessionOps;
use smelt_harness::control::{Access, Endpoint};
use smelt_harness::session_host::operations::ExitIntent;

impl TuiApp {
    pub(crate) fn session_control(&mut self, enabled: Option<bool>) -> bool {
        if enabled.is_some() {
            self.control_override = enabled;
            self.sync_control();
        }
        let endpoint = self.conversation.runtime.control.as_ref();
        endpoint.is_some_and(Endpoint::controls)
    }

    pub(crate) fn accept_messages(&mut self, accept: bool) {
        self.accepts_messages = accept;
        self.sync_control();
    }

    pub(crate) fn sync_control(&mut self) {
        let settings = &self.core.config.settings;
        let enabled = self.control_override.unwrap_or(settings.control);
        let access = if !self.platform.is_live_session() {
            None
        } else if enabled {
            Some(Access::Control {
                approver: settings.control_approver.clone(),
            })
        } else if self.accepts_messages {
            Some(Access::Messages)
        } else {
            cfg!(unix).then_some(Access::Viewers)
        };
        if let Err(error) = Endpoint::sync(&mut self.conversation.runtime.control, access) {
            self.notify_error(format!("local control: {error}"));
        }
    }

    /// What the user has open here and would lose with the UI.
    pub(super) fn holds(&self) -> Option<&'static str> {
        if self.ui.active_modal().is_some() {
            Some("a dialog is open")
        } else if !self.prompt_is_empty() {
            Some("the prompt has unsent text")
        } else {
            None
        }
    }

    /// Unless the session has to stop now, local quit checks still apply and
    /// nothing the user has open is lost. A restart brings the UIs elsewhere
    /// back with what they hold.
    pub(super) fn exit_for_control(&mut self, intent: ExitIntent) -> Result<(), String> {
        if intent != ExitIntent::StopNow {
            if let Some(reason) = self.reason_to_stay(intent) {
                return Err(reason);
            }
        }
        match intent {
            ExitIntent::Restart => self.request_restart(false)?,
            ExitIntent::StopNow if self.quit_is_pending() => {}
            ExitIntent::Stop | ExitIntent::StopNow => self.request_quit(None),
        }
        Ok(())
    }

    fn reason_to_stay(&mut self, intent: ExitIntent) -> Option<String> {
        let lua = self.lua.execution();
        let continues = matches!(intent, ExitIntent::Restart) && self.engine_state().turn_active;
        if self.quit_is_pending() {
            Some("smelt is already exiting".into())
        } else if !continues && self.prompt_input_is_busy() {
            Some("background work is running".into())
        } else if self.continuation_is_scheduled() {
            Some("a turn is scheduled to continue".into())
        } else if let Some(held) = self.holds() {
            Some(held.into())
        } else if let Some(held) = self
            .conversation
            .runtime
            .viewers
            .holds()
            .filter(|_| matches!(intent, ExitIntent::Stop))
        {
            Some(held.into())
        } else {
            crate::lua::scope_app(self, || smelt_core::lua::with_control(|| lua.quit_reason()))
        }
    }
}
