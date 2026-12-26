//! The notes that tell the model of its mode and surroundings.

use super::Session;
use protocol::HistoryAppend;

impl Session {
    pub(crate) fn mode_history_base(&self) -> Result<protocol::AgentMode, String> {
        let len = self.session_history_len();
        let last_is_mode_change = self
            .session_history_range(len.saturating_sub(1)..len)?
            .last()
            .and_then(protocol::HistoryItem::as_note)
            .is_some_and(|note| {
                note.kind() == protocol::HistoryNoteKind::ModeChange && note.mode().is_some()
            });
        let end = if last_is_mode_change {
            len.saturating_sub(1)
        } else {
            len
        };
        self.mode_at_history_boundary(end)
    }

    pub fn mode_at_history_boundary(&self, hist_idx: usize) -> Result<protocol::AgentMode, String> {
        self.conversation
            .open()
            .document()
            .mode_at_history_boundary(hist_idx)
    }

    pub fn current_context_note_text(&self) -> String {
        crate::context_notes::workspace_note(self.lifecycle.workspace.cwd_path(), &self.core)
    }

    fn latest_context_note_text(&self, name: &str) -> Option<&str> {
        if let Some(text) = self.conversation.pending.context(name) {
            return text;
        }
        self.conversation
            .document()
            .history()
            .items()
            .iter()
            .rev()
            .filter_map(protocol::HistoryItem::as_note)
            .find(|note| note.context_name() == Some(name))
            .map(protocol::HistoryNote::text)
    }

    pub fn ensure_current_context_note(&mut self) {
        let text = self.current_context_note_text();
        if self.latest_context_note_text(protocol::DEFAULT_CONTEXT_NOTE_NAME) == Some(text.as_str())
        {
            return;
        }
        self.set_context_note(protocol::DEFAULT_CONTEXT_NOTE_NAME.to_string(), Some(text));
    }

    pub fn set_context_note(&mut self, name: String, text: Option<String>) {
        let append = match text {
            Some(text) => HistoryAppend::context(name, text),
            None => HistoryAppend::clear_context(name),
        };
        let has_visible_history = if self.agent_is_running() {
            true
        } else {
            match self.visible_session_history() {
                Ok(visible) => visible,
                Err(err) => {
                    smelt_perf::perf::record_value("session:history:visible_scan_error", 1);
                    self.notify_session_error_sticky(format!(
                        "failed to read session history: {err}"
                    ));
                    return;
                }
            }
        };
        if has_visible_history {
            let _ = self.queue_history_append(append);
        } else if let Err(err) = self.conversation.queue_history_append(append) {
            smelt_perf::perf::record_value("session:history:append_plan_error", 1);
            self.notify_session_error_sticky(format!("failed to update session context: {err}"));
        }
    }

    pub(crate) fn mode_append_base(&self) -> Result<protocol::AgentMode, String> {
        if self.agent_is_running() {
            Ok(self.conversation.applied_mode.clone())
        } else {
            self.mode_history_base()
        }
    }

    pub(super) fn queue_history_append(
        &mut self,
        append: HistoryAppend,
    ) -> Result<(), &'static str> {
        if self.agent_is_running() {
            if let Err(err) = self.conversation.queue_history_append(append.clone()) {
                smelt_perf::perf::record_value("session:history:append_plan_error", 1);
                self.notify_session_error_sticky(format!("failed to queue session history: {err}"));
                return Err("history append failed");
            }
            self.core
                .engine
                .send(protocol::UiCommand::AppendHistoryItem { append });
        } else if self.has_visible_session_history() {
            self.apply_history_note(&append);
        } else {
            self.conversation.pending.remove(&append);
            return Err("no visible session history");
        }
        Ok(())
    }
}
