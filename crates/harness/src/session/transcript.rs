//! How notes join the transcript.

use super::Session;
use smelt_core::Block;

impl Session {
    pub fn apply_pending_history_appends_for_request(&mut self) {
        if self.block_read_only_mutation("update read-only session history") {
            return;
        }
        let appends = self.conversation.pending.take();
        self.apply_history_appends(appends);
    }

    pub(crate) fn apply_history_appends(&mut self, appends: Vec<protocol::HistoryAppend>) {
        for append in protocol::in_arrival_runs(appends, |a| a.item.as_note()) {
            self.apply_history_note(&append);
        }
    }

    pub(super) fn apply_history_note(&mut self, append: &protocol::HistoryAppend) {
        let result = self.apply_history_append_to_history(append);
        self.render_history_note(append, result);
    }

    fn render_history_note(
        &mut self,
        append: &protocol::HistoryAppend,
        result: protocol::HistoryAppendResult,
    ) {
        if let Some(block) = append
            .item
            .as_note()
            .and_then(|note| smelt_core::history_blocks::history_note_to_block(&self.lua, note))
        {
            self.commit_history_append_block(block, append.coalescing_note_kind(), result);
        }
    }

    pub(crate) fn commit_pending_history_append(&mut self, item: &protocol::HistoryItem) {
        let Some(append) = self.conversation.pending.acknowledge(item) else {
            return;
        };
        if append.coalescing_note_kind() == Some(protocol::HistoryNoteKind::ModeChange) {
            if let Some(mode) = append.mode().and_then(protocol::AgentMode::parse) {
                self.conversation.applied_mode = mode;
            }
        }
        let result = if append.coalescing_note_kind().is_some() {
            protocol::HistoryAppendResult::ReplacedLast
        } else {
            protocol::HistoryAppendResult::Pushed
        };
        self.render_history_note(&append, result);
    }

    pub(crate) fn commit_history_append_block(
        &mut self,
        block: Block,
        coalescing_note_kind: Option<protocol::HistoryNoteKind>,
        result: protocol::HistoryAppendResult,
    ) {
        match result {
            protocol::HistoryAppendResult::Unchanged => {}
            protocol::HistoryAppendResult::RemovedLast => {
                self.remove_last_mode_block();
            }
            protocol::HistoryAppendResult::ReplacedLast => {
                if self.rewrite_last_mode_block(block.clone(), coalescing_note_kind) {
                    return;
                }
                self.push_block(block);
            }
            protocol::HistoryAppendResult::Pushed => self.push_block(block),
        }
    }

    fn rewrite_last_mode_block(
        &mut self,
        block: Block,
        coalescing_note_kind: Option<protocol::HistoryNoteKind>,
    ) -> bool {
        if coalescing_note_kind != Some(protocol::HistoryNoteKind::ModeChange) {
            return false;
        }
        let history = self.conversation.records().history();
        let Some(id) = history.last_transcript_block_id() else {
            return false;
        };
        if !matches!(history.block(id), Some(Block::Mode { .. })) {
            return false;
        }
        self.conversation.rewrite_block(id, block);
        true
    }

    fn remove_last_mode_block(&mut self) {
        let history = self.conversation.records().history();
        let Some(id) = history.last_transcript_block_id() else {
            return;
        };
        if matches!(history.block(id), Some(Block::Mode { .. })) {
            self.conversation.remove_transcript_block(id);
        }
    }

    /// Removes the transcript records from `len` on.
    pub fn truncate_transcript_records(&mut self, len: usize) {
        self.conversation.truncate_transcript_records(len);
        self.conversation.clear_stream_tools();
    }

    pub fn push_block(&mut self, block: Block) {
        let appended = self.conversation.append_block(block);
        debug_assert!(appended);
    }
}
