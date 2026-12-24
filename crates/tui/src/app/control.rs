use super::TuiApp;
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
            cfg!(unix).then_some(Access::Windows)
        };
        if let Err(error) = Endpoint::sync(&mut self.conversation.runtime.control, access) {
            self.notify_error(format!("local control: {error}"));
        }
    }

    /// Local quit checks still apply, and nothing the user has open is lost.
    pub(super) fn exit_for_control(&mut self, intent: ExitIntent) -> Result<(), String> {
        let lua = self.lua.execution();
        let reason = if self.quit_is_pending() {
            Some("smelt is already exiting".into())
        } else if self.prompt_input_is_busy() {
            Some("background work is running".into())
        } else if self.continuation_is_scheduled() {
            Some("a turn is scheduled to continue".into())
        } else if self.ui.active_modal().is_some() {
            Some("a dialog is open".into())
        } else if !self.prompt_is_empty() {
            Some("the prompt has unsent text".into())
        } else {
            crate::lua::scope_app(self, || smelt_core::lua::with_control(|| lua.quit_reason()))
        };
        if let Some(reason) = reason {
            return Err(reason);
        }
        match intent {
            ExitIntent::Restart => self.request_restart()?,
            ExitIntent::Stop => self.request_quit(None),
        }
        Ok(())
    }
}
