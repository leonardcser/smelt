//! What tests of a session see and do that no caller needs.

use super::agent::{CommandTurnStart, TurnStart};
use super::commands::{Exec, ExecEvent};
use super::custom_commands::CustomCommand;
use super::queue::{InputSource, QueuedInput};
use super::rewind::{PreparedRewind, RewindPreparation, RewindStage, RewindTurn};
use super::{CommandScope, Event, Session};
use protocol::{feed::Ended, HistoryItem};
use smelt_buffer::attached::AttachedText;
use smelt_kernel::queue::QueueStage;
use smelt_transcript::transcript_model::Block;

impl Session {
    pub fn take_event(&mut self) -> Option<Event> {
        self.platform.try_recv_event()
    }

    pub fn rewind_is_pending(&self) -> bool {
        self.pending_rewind.is_some()
    }

    pub fn public_status_path(&self) -> Option<&std::path::Path> {
        self.platform.public_status_path()
    }

    pub fn enable_context_window_refresh(&mut self) {
        self.platform.install_http_client(smelt_llm::http_client());
    }

    /// Tells the followers that the session ends. Returns what they hear.
    pub fn end_feed(&mut self) -> Ended {
        let ended = self.ended();
        self.clients.feed.end(ended.clone());
        ended
    }

    /// Goes on with a held turn, or with what is queued.
    pub fn go_on_with_turn(&mut self) {
        self.go_on_with_held_turn();
        self.start_next_queued_input_if_idle();
    }

    pub fn system_prompt(&self) -> String {
        self.system_prompt_sections().join()
    }

    /// Submits `text` as the user does at an idle prompt.
    pub fn begin_agent_turn(&mut self, text: &str) -> TurnStart {
        let sent_at_ms = self.now_ms();
        let content = protocol::Content::text(text);
        self.begin_agent_turn_from(text, content, sent_at_ms, InputSource::Prompt(None))
    }

    pub fn begin_custom_command_turn(&mut self, command: CustomCommand) -> TurnStart {
        let (display, evaluated, scope) = command.into_turn_parts();
        self.begin_command_turn(display, evaluated, scope, CommandTurnStart::Fresh)
    }

    pub fn begin_command_turn(
        &mut self,
        display: String,
        evaluated: String,
        scope: CommandScope,
        start: CommandTurnStart,
    ) -> TurnStart {
        let sent_at_ms = self.now_ms();
        self.begin_command_request_turn(display, evaluated, scope, start, sent_at_ms)
    }

    /// Shows a shell escape without a process that runs it.
    pub fn begin_exec(&mut self, command: &str) {
        self.conversation.start_exec(command.to_owned());
        self.publish_input_submit(format!("!{command}"));
    }

    /// Starts a turn that tells the model about `note`.
    pub fn start_delivery(&mut self, note: protocol::HistoryNote) -> bool {
        self.start_queued_input(QueueStage::Turn, QueuedInput::Delivery(note))
            .is_ok()
    }

    /// Selects the model that a saved session names.
    pub fn restore_model(&mut self, key: &str) {
        let session_id = self.conversation.id().to_owned();
        self.restore_session_model(&session_id, key);
    }

    pub fn drop_carried_duplicate_before(&mut self, record: usize) -> usize {
        self.suppress_duplicate_carried_tail_before(record)
    }

    /// Holds the next read for a rewind until the returned sender is dropped.
    pub fn hold_next_rewind_read(&mut self) -> std::sync::mpsc::Sender<()> {
        self.rewind_work.hold_next().1
    }

    pub fn rewind_is_settling(&self) -> bool {
        let pending = self.pending_rewind.as_ref();
        pending.is_some_and(|pending| matches!(pending.stage, RewindStage::Settling(_)))
    }

    /// Reads what a rewind to a message that only the store has needs.
    pub fn read_stored_rewind(&self, history_index: usize) -> PreparedRewind {
        match self.prepare_rewind(history_index).unwrap() {
            RewindPreparation::Stored(request) => request.prepare(&|| false).unwrap(),
            RewindPreparation::Ready(_) => panic!("the message is in memory"),
        }
    }

    pub fn apply_stored_rewind(&mut self, prepared: PreparedRewind) -> AttachedText {
        self.apply_prepared_rewind(prepared)
    }

    pub fn exec_is_running(&self) -> bool {
        self.exec.is_some()
    }

    pub async fn next_exec_event(&mut self) -> Option<ExecEvent> {
        Exec::next(&mut self.exec).await
    }

    pub fn take_exec_event(&mut self, event: ExecEvent) {
        self.handle_exec_event(event);
    }

    pub fn cancel_exec(&self) {
        if let Some(exec) = &self.exec {
            exec.cancel();
        }
    }

    pub fn status_reason(
        &self,
    ) -> (
        smelt_control::public_status::PublicState,
        Option<smelt_control::public_status::PublicReason>,
    ) {
        self.public_status_state_reason()
    }

    /// Keeps what the session reports to the public status from now on.
    pub fn record_status_updates(&mut self) {
        self.platform.status_updates = Some(Vec::new());
    }

    pub fn status_updates(&self) -> &[smelt_control::public_status::StatusReport] {
        self.platform.status_updates.as_deref().unwrap_or_default()
    }

    pub fn context_window_status(&self) -> super::status::ControllerRevisionStatus {
        self.context_window.status()
    }

    /// Holds the preparation of the next turn's input until the returned sender
    /// is dropped. The receiver hears once it waits.
    pub fn hold_turn_input(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.conversation.starting.hold_next_input()
    }

    pub fn applied_reasoning_effort(&self) -> &protocol::ReasoningEffort {
        &self.conversation.applied_reasoning_effort
    }

    /// Saves every change and waits until it is durable.
    pub fn save_session_and_flush(&mut self) {
        self.save_session_and_flush_with_timeout(
            smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
        );
    }

    pub fn save_session_and_flush_with_timeout(&mut self, timeout: std::time::Duration) {
        self.save_session();
        if self.conversation.open().has_saver() {
            let _ = self.flush_persist_until(std::time::Instant::now() + timeout);
        }
    }

    /// Waits until every submitted save is durable.
    pub fn flush_persist(&mut self) -> smelt_session::writer::PersistenceFlushOutcome {
        self.flush_persist_until(
            std::time::Instant::now() + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
        )
    }

    pub(crate) fn flush_persist_until(
        &mut self,
        deadline: std::time::Instant,
    ) -> smelt_session::writer::PersistenceFlushOutcome {
        let outcome = self.conversation.open_mut().flush_until(deadline);
        // Failures reach the user through the persistence report.
        self.drain_persist_reports();
        if outcome == smelt_session::writer::PersistenceFlushOutcome::Deadline {
            self.notify_save_failure("session save did not finish in time");
        }
        outcome
    }

    /// The history the model sees: the checkpoint summary, then the history since it.
    pub fn model_history_source(&self) -> Result<protocol::ModelHistorySource, String> {
        self.conversation.document().model_history_read().read()
    }

    pub fn model_history(&self) -> Vec<HistoryItem> {
        self.model_history_source()
            .expect("read model history")
            .items
    }

    pub fn commit_request_history_item(
        &mut self,
        item: HistoryItem,
        block: Option<Block>,
    ) -> protocol::ModelHistorySource {
        let history = self.stage_request_history_item(item, block);
        let history = history.read().expect("prepare fixture request history");
        self.save_session_and_flush();
        history
    }

    pub fn show_user_message(&mut self, input: &str) {
        self.push_block(Block::user_message(
            &protocol::Content::text(input),
            None,
            None,
            false,
            None,
        ));
    }

    pub fn queued_texts(&self) -> Vec<String> {
        self.queue()
            .pending()
            .map(|(_, input)| input.display())
            .collect()
    }

    pub fn rewind_turns(&self) -> Result<Vec<RewindTurn>, String> {
        let mut turns = Vec::new();
        let mut before = None;
        loop {
            let page = self.rewind_page_request(before).read()?;
            turns.splice(0..0, page.turns);
            match page.next_before {
                Some(cursor) => before = Some(cursor),
                None => return Ok(turns),
            }
        }
    }

    pub fn record_visible_token_usage(&mut self, usage: protocol::TokenUsage) {
        self.record_context(usage.clone());
        self.publish_visible_token_usage(usage);
    }
}
