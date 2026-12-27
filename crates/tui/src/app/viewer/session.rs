//! What Lua of this UI may do in the session it shows.

use super::Viewer;
use crate::app::{QueueStage, TuiApp};
use smelt_control::wire::Operation;
use smelt_control::{Action, SessionChange};
use smelt_core::host::{
    EngineState, LuaSession, PendingReply, SessionElsewhere, SessionHome, SessionInfo,
    SessionStatus,
};
use smelt_core::lua::Invocation;
use smelt_core::modes::Modes;

/// Lends the session that an app shows to Lua.
pub(crate) struct ViewerAccess<'a>(&'a mut TuiApp);

impl<'a> ViewerAccess<'a> {
    pub(crate) fn of(app: &'a mut TuiApp) -> Option<Self> {
        app.shows_session().then_some(Self(app))
    }

    fn viewer(&self) -> &Viewer {
        self.0.viewer().expect("the app shows a session")
    }
}

impl LuaSession for ViewerAccess<'_> {
    fn session_id(&self) -> String {
        self.viewer().session_id().to_owned()
    }

    fn status(&self) -> SessionStatus {
        self.0.session_status()
    }

    fn info(&mut self) -> Option<SessionInfo> {
        self.viewer().known.info.clone()
    }

    fn call(&mut self, operation: Operation) -> PendingReply {
        PendingReply::waiting(self.viewer().line.session.call(operation))
    }

    fn change(&mut self, change: SessionChange) -> Result<(), String> {
        self.0.change_session(change);
        Ok(())
    }

    fn engine_state(&self) -> EngineState {
        self.viewer().engine_state()
    }

    fn modes(&self) -> Modes {
        self.0.lua.modes()
    }

    fn queue_command(&mut self, command: Invocation) -> Result<(), String> {
        if self.0.lua.command_in_session(command.name()) {
            self.0.run_in_session(command.line(), QueueStage::Turn);
            return Ok(());
        }
        self.0.lua.shared().queue_command(command)
    }

    fn cancel_work(&mut self) {
        self.0.cancel_work();
    }

    fn rewind_to(&mut self, history_index: usize) {
        let action = Action::Rewind { history_index };
        self.0.act_in_session("rewind the session", action);
    }

    fn resume_argv(&self) -> Option<Vec<String>> {
        self.0.resume_argv()
    }

    fn turn_epoch(&self) -> String {
        let turn = self
            .viewer()
            .status()
            .and_then(|status| status.report.activity.turn);
        turn.map(|turn| turn.to_string()).unwrap_or_default()
    }

    fn home(&mut self) -> SessionHome<'_> {
        let viewer = self.viewer();
        let host = viewer.client().host();
        SessionHome::Elsewhere(SessionElsewhere {
            line: &viewer.line.session,
            host: (!host.is_here()).then(|| host.clone()),
            cwd: viewer.cwd().map(str::to_owned),
            is_busy: self.0.session_is_busy(),
        })
    }
}
