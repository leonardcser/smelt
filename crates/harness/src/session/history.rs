use super::session_load::{PreparedSessionLoad, StoredTranscript};
use super::Session;
use crate::transcript::ForkPoint;
use smelt_core::history_blocks::{
    build_transcript_from_session, checkpoint_suffix_blocks_match, checkpoint_transcript_markers,
    history_note_to_block, kept_history_items, record_links_match_history_suffix,
    transcript_record_for_checkpoint, user_history_block, CheckpointMarker,
};
use smelt_core::part::Part;
use smelt_core::Block;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::BlockHistory;

use protocol::HistoryItem;

/// Identifies the history a background preparation read. Destructive changes
/// bump the epoch, appends change the length, and compaction moves the
/// checkpoint start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HistoryStamp {
    epoch: u64,
    len: usize,
    checkpoint_start: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryDeltaKind {
    Append,
    Checkpoint,
    Loaded,
    Request,
    Rewound,
    Set,
    SubmitFailed,
}

impl HistoryDeltaKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Checkpoint => "checkpoint",
            Self::Loaded => "loaded",
            Self::Request => "request",
            Self::Rewound => "rewound",
            Self::Set => "set",
            Self::SubmitFailed => "submit_failed",
        }
    }

    const fn invalidates_history_epoch(self) -> bool {
        match self {
            Self::Loaded | Self::Rewound | Self::SubmitFailed => true,
            Self::Append | Self::Checkpoint | Self::Request | Self::Set => false,
        }
    }
}

impl Session {
    pub fn set_history_from(&mut self, first_index: usize, history: Vec<HistoryItem>) {
        if self.block_read_only_mutation("update read-only session history") {
            return;
        }
        let current_len = self.session_history_len();
        if first_index > current_len {
            self.notify_session_error_sticky(format!(
                "invalid canonical history update: start {first_index} exceeds length {current_len}"
            ));
            return;
        }
        self.conversation.finish_summary_parts();
        let applied_items: Vec<HistoryItem> = self
            .conversation
            .pending
            .appends()
            .iter()
            .filter_map(|pending| {
                history
                    .iter()
                    .find(|existing| pending.matches_history_item(existing))
                    .cloned()
            })
            .collect();
        let final_len = first_index.saturating_add(history.len());
        let identity = self.active_context_token_identity();
        let splice = match self.conversation.document_mut().replace_history_from(
            first_index,
            history,
            identity,
        ) {
            Ok(splice) => splice,
            Err(error) => {
                self.notify_session_error_sticky(format!(
                    "failed to update canonical session history: {error}"
                ));
                return;
            }
        };
        let dirty_from = splice.first_changed;
        let history_changed = splice.changed;
        debug_assert_eq!(self.session_history_len(), final_len);

        let rebuild_from = match (
            self.conversation.pending_transcript_history_rebuild_from(),
            history_changed,
        ) {
            (Some(pending), true) => Some(pending.min(dirty_from)),
            (Some(pending), false) => Some(pending),
            (None, true) => Some(dirty_from),
            (None, false) => None,
        };
        if let Some(rebuild_from) = rebuild_from {
            let history_suffix = match self.session_history_range(rebuild_from..final_len) {
                Ok(items) => Some(items),
                Err(err) => {
                    self.notify_session_error_sticky(format!(
                        "failed to read canonical session history: {err}"
                    ));
                    None
                }
            };
            let links_match = history_suffix.is_some_and(|history_suffix| {
                history_suffix.len() == final_len.saturating_sub(rebuild_from)
                    && record_links_match_history_suffix(
                        self.conversation.records().history(),
                        rebuild_from,
                        &history_suffix,
                    )
            });
            if links_match {
                self.conversation.clear_pending_transcript_history_rebuild();
            } else if self.conversation.has_live_transcript_blocks() {
                self.conversation
                    .defer_transcript_history_rebuild_from(rebuild_from);
            } else {
                self.rebuild_transcript_from_history();
            }
        }
        for item in applied_items {
            self.commit_pending_history_append(&item);
        }
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::Set);
    }

    pub fn append_engine_history_items(
        &mut self,
        first_index: usize,
        items: Vec<HistoryItem>,
    ) -> usize {
        if items.is_empty() {
            return 0;
        }
        if self.block_read_only_mutation("append to read-only session history") {
            return 0;
        }

        smelt_perf::perf::record_value("session:history_appended:items", items.len() as u64);
        smelt_perf::perf::record_value("session:history_appended:first_index", first_index as u64);
        let current_len = self.session_history_len();
        if first_index > current_len {
            self.notify_session_error_sticky(format!(
                "invalid canonical history append: start {first_index} exceeds length {current_len}"
            ));
            return 0;
        }

        let overlap_end = first_index.saturating_add(items.len()).min(current_len);
        let existing = match self.session_history_range(first_index..overlap_end) {
            Ok(existing) => existing,
            Err(err) => {
                self.notify_session_error_sticky(format!(
                    "failed to read canonical session history: {err}"
                ));
                return 0;
            }
        };
        self.conversation.finish_summary_parts();
        let common_len = existing
            .iter()
            .zip(&items)
            .take_while(|(existing, appended)| existing == appended)
            .count();

        if common_len == items.len() {
            smelt_perf::perf::record_value("session:history_appended:already_present", 1);
        } else {
            let dirty_from = first_index.saturating_add(common_len);
            if dirty_from < current_len {
                if let Err(error) = self.session_truncate_from(dirty_from) {
                    self.notify_session_error_sticky(format!(
                        "failed to prepare history replacement: {error}"
                    ));
                    return 0;
                }
            }
            for item in items.iter().skip(common_len).cloned() {
                if let Some(block) = user_history_block(&self.lua, &item) {
                    // Keep the canonical item and its rewind boundary in the same mutation.
                    self.commit_request_history_item_to_document(item, Some(block));
                } else if let Some(block) = self.engine_note_block(&item) {
                    self.commit_request_history_item_to_document(item, Some(block));
                } else {
                    self.session_append_history(item);
                }
            }
        }

        for item in &items {
            self.commit_pending_history_append(item);
            self.conversation.pending.release(item);
        }
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::Append);
        items.len() - common_len
    }

    /// The block for a note the engine recorded itself. Notes the app staged
    /// already have theirs.
    fn engine_note_block(&self, item: &HistoryItem) -> Option<Block> {
        let HistoryItem::Note(note) = item else {
            return None;
        };
        let staged = self
            .conversation
            .pending
            .appends()
            .iter()
            .any(|append| append.matches_history_item(item));
        if staged {
            return None;
        }
        history_note_to_block(&self.lua, note)
    }

    pub fn publish_history_delta(&mut self, kind: HistoryDeltaKind) {
        if kind.invalidates_history_epoch() {
            self.bump_epoch("history_epoch");
        }
        let count = self.session_history_len();
        self.sync_job_position(count);
        self.core.signals.emit_dyn(
            "history",
            std::rc::Rc::new(smelt_core::signals::HistoryDelta {
                kind: kind.as_str().into(),
                count,
            }),
        );
    }

    /// Jobs record the history length when they start, so a rewind can stop
    /// those of the removed turns.
    fn sync_job_position(&self, history_len: usize) {
        self.core.jobs.set_position(history_len);
    }

    pub fn session_is_read_only(&self) -> bool {
        self.conversation.open().is_read_only()
    }

    fn read_only_reason(&self) -> String {
        self.conversation.open().read_only_reason()
    }

    /// Whether the session resumes, and may not be written yet.
    pub(super) fn is_opening(&self) -> bool {
        self.conversation.open().writer_is_opening() && self.session_is_read_only()
    }

    pub(crate) fn block_read_only_mutation(&mut self, action: &str) -> bool {
        if self.is_opening() {
            self.notify("session is still opening; try again when it is ready".into());
            return true;
        }
        if self.session_is_read_only() {
            self.notify_error(format!("cannot {action}: {}", self.read_only_reason()));
            true
        } else {
            false
        }
    }

    /// Refuse a new turn, and say why, when the session cannot run one.
    pub(super) fn block_turn_start(&mut self) -> bool {
        self.block_read_only_mutation("submit a turn to this read-only session")
            || self.notify_unavailable_cwd()
    }

    pub fn apply_history_append_to_history(
        &mut self,
        append: &protocol::HistoryAppend,
    ) -> protocol::HistoryAppendResult {
        if self.block_read_only_mutation("append to read-only session history") {
            return protocol::HistoryAppendResult::Unchanged;
        }
        let identity = self.active_context_token_identity();
        let append_result = self
            .conversation
            .document_mut()
            .apply_history_append(append, identity);
        match append_result {
            Ok(result) => result,
            Err(err) => {
                smelt_perf::perf::record_value("session:history:append_plan_error", 1);
                self.notify_session_error_sticky(format!(
                    "failed to update session history: {err}"
                ));
                protocol::HistoryAppendResult::Unchanged
            }
        }
    }

    pub fn sync_session_snapshot(&mut self) {
        if self.conversation.open().is_read_only() {
            return;
        }
        let metadata = self.runtime_session_metadata();
        self.conversation.update_runtime_metadata(metadata);
    }

    fn restore_session_selections(&mut self, loaded: &smelt_session::Session) {
        let selections = self.core.session_selections(loaded);
        if let Some(mode) = selections.mode {
            self.set_mode(mode, false);
        }
        if let Some(key) = selections.model {
            self.restore_session_model(&loaded.id, &key);
        }
        if let Some(effort) = selections.reasoning_effort {
            self.set_reasoning_effort(effort, false)
                .expect("restored reasoning reconciliation cannot fail");
        }
    }

    /// Stable requested key so session restore preserves provider/auth identity,
    /// including a selection that is pending managed-model refresh.
    pub(super) fn restore_session_model(&mut self, session_id: &str, model_key: &str) {
        if let Ok(active) = self.core.resolve_model(model_key) {
            self.apply_resolved_model(active, false);
        } else if smelt_core::managed_model_selection_is_pending(
            &self.core.config.providers,
            &self.core.config.available_models,
            model_key,
        ) {
            let selection = smelt_core::ModelSelectionState {
                requested_key: Some(model_key.to_string()),
                requested_by: smelt_core::ModelSelectionSource::Session,
                active: None,
            };
            let selection_changed = self.core.config.model_selection != selection;
            let context_changed = self.core.config.context_window.is_some();
            if selection_changed || context_changed {
                self.core.config.revision = self.core.config.revision.wrapping_add(1);
            }
            if selection_changed {
                self.core.set_model_selection(selection);
                self.publish_selection_signals();
            }
            if context_changed {
                self.core.config.context_window = None;
            }
        } else {
            self.notify_session_error_sticky_for(
                session_id,
                format!("session model '{model_key}' is no longer available"),
            );
        }
    }

    pub fn set_session_title(
        &mut self,
        title: String,
        slug: String,
        target_history_len: Option<usize>,
    ) {
        if self.block_read_only_mutation("rename read-only session") {
            return;
        }
        let current_history_len = self.session_history_len();
        let snapshot_history_len = target_history_len.unwrap_or(current_history_len);
        if snapshot_history_len > current_history_len {
            smelt_perf::perf::record_value("session:title:future_history_snapshot_rejected", 1);
            return;
        }
        self.conversation
            .set_title(title, slug, snapshot_history_len);
        self.save_session();
    }

    pub(super) fn apply_rewindable_session_state(&mut self, turn_meta: Option<protocol::TurnMeta>) {
        self.core.session_control.reset();
        if let Some(meta) = turn_meta {
            self.working.restore_from_turn_meta(&meta);
        } else {
            self.working.clear();
        }
    }

    /// Save a copy of this session followed by `messages` as a new one, and
    /// stay in this one. The running turn goes on. `done` gets the new
    /// session's id on another thread.
    pub(crate) fn fork_session_aside(
        &mut self,
        messages: Vec<protocol::Message>,
        title: Option<String>,
        done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> Result<(), String> {
        self.save_session();
        let end = ForkPoint::at_end(self.conversation.open().document());
        let history = protocol::history_from_messages(messages);
        let transcript = self.with_lua(|lua| end.transcript_of(lua, &history))?;
        self.conversation.open().fork(
            self.core.env.pid(),
            self.runtime_session_metadata(),
            smelt_session::ForkAddition {
                title,
                history,
                transcript,
            },
            done,
        )
    }

    fn install_loaded_session(&mut self, loaded: smelt_session::Session) {
        self.clients.session_replaced();
        let session_cwd = self.conversation.install_loaded_session(loaded);
        self.restore_session_cwd(session_cwd.as_deref());
        self.notify_unavailable_cwd();
    }

    pub(super) fn notify_writer_startup_failure(
        &mut self,
        cause: &smelt_session::writer::PersistenceCause,
    ) {
        if cause.class == smelt_session::writer::PersistenceFailureClass::Ownership {
            let reason = "this session is already open in another window";
            self.end_unseen(reason);
            self.conversation.mark_read_only(reason.into());
            self.notify_session_info_sticky(format!("opened session read-only: {reason}"));
            let events = self.platform.event_sender();
            if let Err(error) = self.conversation.wait_for_ownership(events) {
                self.conversation.mark_read_only(error.clone());
                self.notify_session_error_sticky(error);
            }
        } else {
            self.conversation.mark_read_only(cause.message.clone());
            self.notify_session_error_sticky(format!(
                "opened session read-only: {}",
                cause.message
            ));
        }
    }

    /// Opens the stored session `prepared`, for a process that just started or
    /// that could only read the session until now.
    pub(super) fn open_loaded(
        &mut self,
        prepared: PreparedSessionLoad,
        writer: Option<smelt_store::SessionWriter>,
    ) {
        let PreparedSessionLoad {
            session: loaded,
            projects,
            transcript,
            history,
            head: store_head,
        } = prepared;
        self.restore_session_selections(&loaded);

        let (transcript, unrecorded) = match transcript {
            StoredTranscript::Records(transcript) => (*transcript, None),
            StoredTranscript::History(session) => (BlockHistory::default(), Some(session)),
        };
        smelt_perf::perf::record_value("session:resume:store_backed", 1);
        self.working
            .open_session(loaded.turn_metas.last().map(|(_, meta)| meta));
        self.install_loaded_session(loaded);
        self.bump_epoch("session_epoch");
        if let Some(warning) = projects.warning() {
            self.notify_error(warning);
        }
        self.core.reset_session_access(projects);
        self.conversation.clear_transcript();
        self.conversation
            .install_loaded_store_session(transcript, history, store_head);
        if let Some(session) = unrecorded {
            let transcript = self.build_transcript(&session);
            self.conversation
                .replace_transcript_from_history(transcript);
        }
        self.conversation.finalize_tools();
        self.conversation.finish_loading();
        if let Err(cause) = self.conversation.open_mut().claim_writer_access(writer) {
            self.notify_writer_startup_failure(&cause);
        }
        self.conversation.restore_waiting();
        self.announce_session();
        self.publish_history_delta(HistoryDeltaKind::Loaded);
        self.discard_stale_engine_events();
    }

    /// Tells Lua which session is open.
    pub(super) fn announce_session(&mut self) {
        let id = self.conversation.id().to_owned();
        self.core
            .signals
            .emit_dyn("session_started", std::rc::Rc::new(id));
    }

    /// The transcript of `session`, with the app lent to the Lua that words
    /// its tool calls.
    pub(super) fn build_transcript(&mut self, session: &smelt_session::Session) -> Transcript {
        self.with_lua(|lua| build_transcript_from_session(lua, session))
    }

    /// Rebuilds the transcript from the whole history. Its records are
    /// written again with the next save.
    pub fn rebuild_transcript_from_history(&mut self) {
        let len = self.session_history_len();
        match self.session_history_range(0..len) {
            Ok(items) if items.len() == len => {
                let mut session = self.conversation.session().clone();
                session.history = items;
                let transcript = self.build_transcript(&session);
                self.conversation
                    .replace_transcript_from_history(transcript);
            }
            Ok(_) => {}
            Err(err) => self.notify_session_error_sticky(format!(
                "failed to read canonical session history: {err}"
            )),
        }
    }

    pub fn session_history_len(&self) -> usize {
        self.conversation.history_len()
    }

    pub(crate) fn session_is_empty(&self) -> bool {
        self.conversation.document().history().is_empty()
    }

    pub fn session_history_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> Result<Vec<HistoryItem>, String> {
        self.conversation.document().history_range(range)
    }

    pub fn session_append_history(&mut self, item: HistoryItem) -> usize {
        self.conversation.append_history_item(item)
    }

    fn commit_request_history_item_to_document(
        &mut self,
        item: HistoryItem,
        block: Option<Block>,
    ) -> usize {
        self.conversation.commit_request_history_item(item, block)
    }

    pub fn session_truncate_from(&mut self, index: usize) -> Result<(), String> {
        self.conversation
            .truncate_history(index, self.active_context_token_identity())?;
        Ok(())
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn session_set_checkpoint(&mut self, checkpoint: Option<smelt_session::ContextCheckpoint>) {
        self.conversation.set_checkpoint(checkpoint);
    }

    // ── History / session ────────────────────────────────────────────────

    pub(crate) fn schedule_session_save(&mut self) {
        self.pending_session_save = true;
        self.save_deferred_session_batch_if_ready();
    }

    pub fn save_deferred_session_batch_if_ready(&mut self) {
        if !self.pending_session_save {
            return;
        }
        if self.input_is_busy() || self.conversation.open().automatic_save_blocked() {
            return;
        }
        self.pending_session_save = false;
        if self.conversation.document().has_uncaptured_work() {
            self.save_session();
        }
    }

    pub(crate) fn retry_blocked_persistence(&mut self) -> bool {
        let metadata = self.runtime_session_metadata();
        match self.conversation.retry_blocked_persistence(metadata) {
            Ok(smelt_session::SaveStatus::Unchanged) => false,
            Ok(smelt_session::SaveStatus::DeferredStartup) => {
                self.pending_session_save = true;
                true
            }
            Ok(_) => true,
            Err(message) => {
                self.notify_save_failure(&message);
                false
            }
        }
    }

    pub fn save_session(&mut self) {
        self.pending_session_save = false;
        self.keep_queue();
        let _perf = smelt_perf::perf::begin("session:save");
        let metadata = self.runtime_session_metadata();
        match self.conversation.save(metadata) {
            Ok(smelt_session::SaveStatus::Unchanged) => {
                smelt_perf::perf::record_value("session:save:skipped_unchanged", 1);
            }
            Ok(smelt_session::SaveStatus::DeferredStartup) => {
                self.pending_session_save = true;
            }
            Ok(smelt_session::SaveStatus::SkippedReadOnly)
            | Ok(smelt_session::SaveStatus::DurableEphemeral)
            | Ok(smelt_session::SaveStatus::Submitted) => {}
            Err(message) => {
                self.notify_save_failure(&message);
            }
        }
    }

    fn keep_queue(&mut self) {
        // What is being submitted left the queue but is not in the history yet.
        if !self.turn_submission_is_pending() {
            self.conversation.keep_queue();
        }
    }

    /// Save a changed queue at once, also during a turn.
    pub(super) fn save_changed_queue(&mut self) {
        if self.conversation.queue_is_kept()
            || self.session_is_empty()
            || self.session_is_read_only()
            || self.turn_submission_is_pending()
            || self.conversation.open().automatic_save_blocked()
        {
            return;
        }
        self.save_session();
    }

    pub(super) fn runtime_session_metadata(&self) -> smelt_session::RuntimeSessionMetadata {
        self.core
            .config
            .session_metadata(self.conversation.session(), smelt_session::now_ms())
    }

    /// Saves the model, mode and reasoning effort that were chosen.
    pub(crate) fn save_choices(&mut self) {
        let metadata = self.runtime_session_metadata();
        self.conversation.update_runtime_metadata(metadata);
        self.schedule_session_save();
    }

    pub fn session_document_has_unflushed_work(&self) -> bool {
        self.conversation.open().has_unflushed_work()
    }

    pub fn shutdown_persist(&mut self) -> Result<(), String> {
        self.save_session();
        if let Some(ending) = self.ending() {
            self.conversation.open_mut().end(&ending);
        }
        let deadline =
            std::time::Instant::now() + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE;
        self.conversation
            .open_mut()
            .close_until(deadline)
            .inspect_err(|error| self.notify_save_failure(error))
    }

    /// Removes the unoriginated block of the record before `record` when it
    /// repeats the block of `record`, and returns the record index where a
    /// checkpoint marker for `record` goes.
    pub(super) fn suppress_duplicate_carried_tail_before(&mut self, record: usize) -> usize {
        let history = self.conversation.records().history();
        let Some(prev_record) = record.checked_sub(1) else {
            return record;
        };
        let (Some(prev_id), Some(next_id)) = (
            history.block_at_record(prev_record),
            history.block_at_record(record),
        ) else {
            return record;
        };
        let duplicate = history.block_origin(prev_id).is_none()
            && match (history.block(prev_id), history.block(next_id)) {
                (Some(prev), Some(next)) => checkpoint_suffix_blocks_match(prev, next),
                _ => false,
            };
        if !duplicate {
            return record;
        }
        self.conversation.remove_transcript_block(prev_id);
        prev_record
    }

    fn refresh_compaction_marker(&mut self) {
        let Some(CheckpointMarker {
            history_index,
            kept,
            summary,
        }) = checkpoint_transcript_markers(self.conversation.session()).next_back()
        else {
            return;
        };
        let kept_items = match self.conversation.document().history_range(kept) {
            Ok(items) => items,
            Err(err) => {
                self.notify_session_error_sticky(format!(
                    "failed to read canonical session history: {err}"
                ));
                return;
            }
        };
        let kept = self.with_lua(|lua| kept_history_items(&kept_items, lua));
        let record = match transcript_record_for_checkpoint(
            self.conversation.records().history(),
            self.conversation.document().history(),
            history_index,
        ) {
            Ok(record) => record,
            Err(err) => {
                self.notify_session_error_sticky(format!(
                    "failed to read canonical session history: {err}"
                ));
                return;
            }
        };
        let record = self.suppress_duplicate_carried_tail_before(record);
        self.conversation.insert_checkpoint_marker(
            record,
            history_index,
            Block::Compacted { summary, kept },
        );
    }

    pub fn install_context_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        let installed = match self.conversation.document_mut().install_context_checkpoint(
            kind,
            summary,
            first_live_message_index,
            tokens_before,
        ) {
            Ok(installed) => installed,
            Err(err) => {
                self.notify_session_error_sticky(format!("failed to install checkpoint: {err}"));
                false
            }
        };
        if !installed {
            self.conversation.clear_compaction_preview();
            self.notify("nothing old enough to compact".to_string());
            return false;
        }
        self.conversation.clear_compaction_preview();
        self.reset_visible_context_tokens();
        self.refresh_compaction_marker();
        self.publish_history_delta(HistoryDeltaKind::Checkpoint);
        self.schedule_session_save();
        true
    }

    pub fn model_history_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.conversation.document().model_messages()
    }

    pub(super) fn history_stamp(&self) -> HistoryStamp {
        HistoryStamp {
            epoch: self
                .core
                .signals
                .get::<u64>("history_epoch")
                .unwrap_or_default(),
            len: self.session_history_len(),
            checkpoint_start: self
                .conversation
                .session()
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.first_live_index),
        }
    }

    pub fn stage_request_history_item(
        &mut self,
        item: HistoryItem,
        block: Option<Block>,
    ) -> smelt_session::history::ModelHistoryRead {
        let _perf = smelt_perf::perf::begin("agent:stage_request_history");
        let history = self.conversation.document().model_history_read();
        self.commit_request_history_item_to_document(item, block);
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::Request);
        history
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_delta_kinds_define_signal_labels_and_epoch_invalidation() {
        let cases = [
            (HistoryDeltaKind::Append, "append", false),
            (HistoryDeltaKind::Checkpoint, "checkpoint", false),
            (HistoryDeltaKind::Loaded, "loaded", true),
            (HistoryDeltaKind::Request, "request", false),
            (HistoryDeltaKind::Rewound, "rewound", true),
            (HistoryDeltaKind::Set, "set", false),
            (HistoryDeltaKind::SubmitFailed, "submit_failed", true),
        ];

        for (kind, label, invalidates_history_epoch) in cases {
            assert_eq!(kind.as_str(), label);
            assert_eq!(
                kind.invalidates_history_epoch(),
                invalidates_history_epoch,
                "unexpected history epoch policy for {label}"
            );
        }
    }
}
