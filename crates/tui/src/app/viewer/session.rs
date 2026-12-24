//! What Lua of this UI may do in the session it shows.

use crate::app::{QueueStage, TuiApp};
use serde_json::Value;
use smelt_control::wire::Operation;
use smelt_control::{Doing, Host, Observer, SessionChange};
use smelt_core::host::{
    ContextWork, LuaSession, PendingReply, SessionInfo, SessionOps, SessionStatus,
};
use smelt_core::lua::{ask::AskRequest, Invocation};
use smelt_harness::session_host::{lua::LuaAccess, SessionFrontend as _};

const ELSEWHERE: &str = "this runs in the session, not in a UI that shows it";

/// Lends the session that `app` shows to Lua.
pub(crate) struct ViewerAccess<'a>(pub(crate) &'a mut TuiApp);

impl ViewerAccess<'_> {
    fn viewer(&self) -> Result<&super::Viewer, String> {
        Ok(self.0.viewer().ok_or(ELSEWHERE)?)
    }
}

impl LuaSession for ViewerAccess<'_> {
    fn session_id(&self) -> String {
        self.0.session_id()
    }

    fn status(&self) -> SessionStatus {
        self.0.session_status()
    }

    fn info(&mut self) -> SessionInfo {
        let shown = self.0.viewer().and_then(|viewer| viewer.info.clone());
        shown.unwrap_or_else(|| LuaAccess(&mut *self.0).info())
    }

    fn call(&mut self, operation: Operation) -> PendingReply {
        match self.viewer() {
            Ok(viewer) => PendingReply::waiting(viewer.session.call(operation)),
            Err(error) => PendingReply::Ready(Err(error.into())),
        }
    }

    fn host(&self) -> Option<Host> {
        let host = self.0.viewer()?.client().host().clone();
        (!host.is_here()).then_some(host)
    }

    fn change(&mut self, change: SessionChange) -> Result<(), String> {
        self.0.change_session(change);
        Ok(())
    }

    fn observe(&self) -> Observer {
        self.0.conversation.runtime.observe()
    }

    fn answer(&mut self, request: &str, answer: Value) -> Result<(), String> {
        self.0.answer_question(request, answer)
    }

    fn call_elsewhere(&mut self, path: String, args: Vec<Value>) -> Result<Doing, String> {
        Ok(self.viewer()?.session.call_function(path, args))
    }

    fn deliver(&mut self, _note: protocol::HistoryNote) -> Result<(), String> {
        Err(ELSEWHERE.into())
    }

    fn queue_command(&mut self, command: Invocation) -> Result<(), String> {
        if self.0.lua.command_in_session(command.name()) {
            self.0.run_in_session(command.line(), QueueStage::Turn);
            return Ok(());
        }
        self.0.lua.shared().queue_command(command)
    }

    fn operations(&mut self) -> &mut dyn SessionOps {
        self.0
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        Err(ELSEWHERE.into())
    }

    fn install_checkpoint(&mut self, _: String, _: String, _: usize, _: Option<u32>) -> bool {
        false
    }

    fn turn_epoch(&self) -> String {
        let status = self.0.viewer().and_then(super::Viewer::status);
        let turn = status.and_then(|status| status.report.activity.turn);
        turn.map(|turn| turn.to_string()).unwrap_or_default()
    }

    fn ask(&mut self, _: Option<String>, _: AskRequest) -> Result<(), String> {
        Err(ELSEWHERE.into())
    }

    fn begin_context_recalculation(&mut self, label: String) -> Box<dyn ContextWork> {
        LuaAccess(&mut *self.0).begin_context_recalculation(label)
    }

    fn set_compaction_preview(&mut self, _: Option<String>) {}
}
