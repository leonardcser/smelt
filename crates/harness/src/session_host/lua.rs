//! What Lua may do in the session it runs in, the same under every frontend.
use super::SessionFrontend;
use crate::control;
use smelt_control::wire::Operation;
use smelt_control::Observer;
use smelt_core::host::{
    ContextWork, LuaSession, PendingReply, SessionInfo, SessionOps, SessionStatus,
};
use smelt_core::lua::{ask::AskRequest, Invocation};
use std::cell::Cell;

/// Lends a frontend's session to Lua.
pub struct LuaAccess<'a, F>(pub &'a mut F);

impl<F: SessionFrontend> LuaSession for LuaAccess<'_, F> {
    fn session_id(&self) -> String {
        self.0.session_id()
    }

    fn status(&self) -> SessionStatus {
        self.0.session_status()
    }

    fn info(&mut self) -> SessionInfo {
        super::inspect::info(self.0)
    }

    fn call(&mut self, operation: Operation) -> PendingReply {
        control::call(self.0, operation)
    }

    fn observe(&self) -> Observer {
        self.0.runtime().observe()
    }

    fn answer(&mut self, request: &str, answer: serde_json::Value) -> Result<(), String> {
        super::act::answer(self.0, request, answer)
    }

    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String> {
        self.0.deliver(note)
    }

    fn queue_command(&mut self, command: Invocation) -> Result<(), String> {
        self.0.queue_command(command)
    }

    fn operations(&mut self) -> &mut dyn SessionOps {
        self.0
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.0.open_session().document().model_messages()
    }

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        self.0
            .install_checkpoint(kind, summary, first_live_message_index, tokens_before)
    }

    fn turn_epoch(&self) -> String {
        self.0.runtime().turns.epoch()
    }

    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String> {
        super::ask::send(self.0, system, request)
    }

    fn begin_context_recalculation(&mut self, label: String) -> Box<dyn ContextWork> {
        self.0.begin_context_recalculation(label)
    }

    fn set_compaction_preview(&mut self, summary: Option<String>) {
        self.0.set_compaction_preview(summary);
    }
}

/// Context work nothing shows.
#[derive(Default)]
pub(super) struct UnshownWork {
    ended: Cell<bool>,
}

impl ContextWork for UnshownWork {
    fn alive(&self) -> bool {
        !self.ended.get()
    }

    fn remove(&self) -> bool {
        !self.ended.replace(true)
    }
}
