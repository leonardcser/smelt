use crate::app::session_load::{PreparedSessionLoad, StoredTranscript};
use crate::app::transcript::LoadedTranscript;
use crate::app::transcript_mutation::ForkPoint;
use crate::app::transcript_rebuild::{
    build_transcript_from_session, checkpoint_suffix_blocks_match, checkpoint_transcript_markers,
    history_note_to_block, kept_history_items, record_links_match_history_suffix,
    transcript_record_for_checkpoint, user_history_block, CheckpointMarker,
};
use crate::app::TuiApp;
use smelt_core::Block;
use smelt_transcript::content::transcript::Transcript;

use protocol::{AgentMode, HistoryItem};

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
pub(crate) enum HistoryDeltaKind {
    Append,
    Checkpoint,
    Cleared,
    Forked,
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
            Self::Cleared => "cleared",
            Self::Forked => "forked",
            Self::Loaded => "loaded",
            Self::Request => "request",
            Self::Rewound => "rewound",
            Self::Set => "set",
            Self::SubmitFailed => "submit_failed",
        }
    }

    const fn invalidates_history_epoch(self) -> bool {
        match self {
            Self::Cleared | Self::Forked | Self::Loaded | Self::Rewound | Self::SubmitFailed => {
                true
            }
            Self::Append | Self::Checkpoint | Self::Request | Self::Set => false,
        }
    }
}

/// The whole saved session, for assertions about what reached the store.
#[cfg(test)]
pub(crate) fn load_saved_session(
    sessions: &smelt_session::SessionStorage,
    id: &str,
) -> Option<smelt_session::Session> {
    sessions.load_full(id).ok()
}

impl TuiApp {
    pub(crate) fn set_history_from(&mut self, first_index: usize, history: Vec<HistoryItem>) {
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
        self.conversation.finish_stream_reveal();
        let applied_items: Vec<HistoryItem> = self
            .conversation
            .runtime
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
                        self.conversation.transcript().history(),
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

    pub(crate) fn append_engine_history_items(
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

        smelt_perf::perf::record_value("tui:history_appended:items", items.len() as u64);
        smelt_perf::perf::record_value("tui:history_appended:first_index", first_index as u64);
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
        self.conversation.finish_stream_reveal();
        let common_len = existing
            .iter()
            .zip(&items)
            .take_while(|(existing, appended)| existing == appended)
            .count();

        if common_len == items.len() {
            smelt_perf::perf::record_value("tui:history_appended:already_present", 1);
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
            self.conversation.runtime.pending.release(item);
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
            .runtime
            .pending
            .appends()
            .iter()
            .any(|append| append.matches_history_item(item));
        if staged {
            return None;
        }
        history_note_to_block(&self.lua, note)
    }

    pub(crate) fn publish_history_delta(&mut self, kind: HistoryDeltaKind) {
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

    pub(crate) fn session_is_read_only(&self) -> bool {
        self.conversation.open().is_read_only()
    }

    fn read_only_reason(&self) -> String {
        self.conversation.open().read_only_reason()
    }

    pub(crate) fn block_read_only_mutation(&mut self, action: &str) -> bool {
        if self.conversation.open().writer_is_opening() && self.session_is_read_only() {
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

    pub(crate) fn apply_history_append_to_history(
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

    pub(crate) fn sync_session_snapshot(&mut self) {
        if self.conversation.open().is_read_only() {
            self.publish_shared_session_state();
            return;
        }
        let metadata = self.runtime_session_metadata();
        self.conversation.update_runtime_metadata(metadata);
        self.publish_shared_session_state();
    }

    /// Stable requested key so session restore preserves provider/auth identity,
    /// including a selection that is pending managed-model refresh.
    fn restore_session_model(&mut self, session_id: &str, model_key: &str) {
        let resolved_key =
            smelt_core::config::resolve_model_ref(&self.core.config.available_models, model_key)
                .ok()
                .map(|resolved| resolved.key.clone());
        if let Some(key) = resolved_key {
            self.apply_model(&key, false);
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
                self.core
                    .config
                    .set_model_selection(selection, &self.core.startup_overrides);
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

    pub(crate) fn set_session_title(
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

    pub(super) fn quiesce_session_bound_work(&mut self) {
        self.cancel_pending_rewind();
        self.cancel_live_search(false);
        self.abandon_turn();
        self.cancel_native_session();
        self.lua.cancel_session_tasks();
    }

    /// Stops the work bound to this session. Refused while a load is taking
    /// over the writer.
    fn stop_session_bound_work(&mut self) -> bool {
        let handoff = self.session_load.has_handoff();
        self.cancel_pending_session_load();
        if handoff {
            self.notify_error(
                "session writer handoff is still in progress; retry after it finishes".into(),
            );
            return false;
        }
        self.quiesce_session_bound_work();
        true
    }

    fn begin_session_replacement(&mut self) -> bool {
        if !self.stop_session_bound_work() {
            return false;
        }
        self.save_session();
        let deadline =
            std::time::Instant::now() + smelt_session::writer::INTERACTIVE_PERSISTENCE_DEADLINE;
        if !self.close_session_persistence_until(deadline) {
            return false;
        }
        self.finish_session_replacement();
        true
    }

    pub(super) fn finish_session_replacement(&mut self) {
        self.core.session_control.reset();
        self.abandon_pending_turn_submission();
        self.invalidate_notices(super::NoticeInvalidation::Session);
        self.stop_shell_jobs();
    }

    /// Fork this session and switch to the copy once it is saved. Stops the
    /// running turn first, so the copy holds its partial answer.
    pub(crate) fn fork_session(&mut self) {
        if let Err(error) = self.conversation.open().check_fork() {
            self.notify_error(error);
            return;
        }
        if !self.stop_session_bound_work() {
            return;
        }
        let done = self.expect_session_fork();
        match self.fork_session_aside(Vec::new(), None, done) {
            Ok(()) => self.notify("forking session...".into()),
            Err(error) => {
                self.cancel_pending_session_load();
                self.notify_session_error_sticky(format!("failed to fork session: {error}"));
            }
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
        let lua = self.lua.execution();
        let history = protocol::history_from_messages(messages);
        let transcript = crate::lua::scope_app(self, || end.transcript_of(&lua, &history))?;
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

    pub(crate) fn reset_session(&mut self) {
        let _perf = smelt_perf::perf::begin("app:reset_session");
        // Reset is a hard session boundary: cancel in-flight engine work and all
        // Lua tasks before clearing state so stale events and child processes
        // don't restore old data into the new session.
        if !self.conversation.is_active() {
            smelt_harness::session::TurnControl::Cancel.apply(self);
        }
        if !self.begin_session_replacement() {
            return;
        }
        self.core.reset_session_access();
        self.prompt.clear_queue();
        self.working.clear();
        if let Some(w) = self.ui.win_mut(crate::app::PROMPT_WIN) {
            w.pin_scroll(0);
            w.viewport = None;
        }
        self.clear_transcript();
        self.app_focus = crate::app::AppFocus::Prompt;
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt.input.clear(&mut pctx);
        let old_id = self
            .conversation
            .reset(self.core.env.pid(), self.core.env.cwd());
        self.workspace.unavailable_session_cwd = None;
        self.bump_epoch("session_epoch");
        self.core
            .signals
            .emit_dyn("session_ended", std::rc::Rc::new(old_id));
        self.core.signals.emit_dyn(
            "session_started",
            std::rc::Rc::new(self.conversation.session().id.clone()),
        );
        self.publish_history_delta(HistoryDeltaKind::Cleared);
        // Drain stale events so old Messages snapshots don't restore history into the fresh session.
        while self.core.engine.try_recv().is_ok() {}
    }

    fn install_loaded_session(&mut self, loaded: smelt_session::Session) {
        let session_cwd = self.conversation.install_loaded_session(loaded);
        if self.restore_session_cwd(session_cwd.as_deref())
            == crate::app::cwd::SessionCwdRestore::Unavailable
        {
            self.notify_unavailable_cwd();
        }
    }

    pub(super) fn claim_writer_access_for_current_session(&mut self) {
        if let Err(cause) = self.conversation.open_mut().claim_writer_access(None) {
            self.notify_writer_startup_failure(&cause);
        }
    }

    pub(super) fn notify_writer_startup_failure(
        &mut self,
        cause: &smelt_session::writer::PersistenceCause,
    ) {
        if cause.class == smelt_session::writer::PersistenceFailureClass::Ownership {
            let reason = "this session is already open in another window";
            self.conversation.mark_read_only(reason.into());
            self.record_scoped_notice(
                smelt_core::messages::MessageKind::Info,
                "smelt".into(),
                format!("opened session read-only: {reason}"),
                true,
                crate::app::NotificationScope::Session(self.conversation.session().id.clone()),
            );
            if let Err(error) = self.conversation.wait_for_ownership(
                self.last_width,
                super::transcript::record_tail_target_rows(self.last_height),
                self.platform.app_event_sender(),
            ) {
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

    /// Saves and closes the current session, then adopts `prepared`. False
    /// when the current session could not close in time.
    pub(super) fn replace_session(
        &mut self,
        prepared: PreparedSessionLoad,
        writer: Option<smelt_store::SessionWriter>,
    ) -> bool {
        if !self.begin_session_replacement() {
            return false;
        }
        self.adopt_session(prepared, writer);
        true
    }

    /// Makes `prepared` the open session. The previous one is saved and closed.
    pub(super) fn adopt_session(
        &mut self,
        prepared: PreparedSessionLoad,
        writer: Option<smelt_store::SessionWriter>,
    ) {
        debug_assert!(
            !self.conversation.open().has_saver(),
            "source writer must be released before adoption"
        );
        let PreparedSessionLoad {
            session: loaded,
            transcript,
            history,
            head: store_head,
            ..
        } = prepared;
        let old_id = self.conversation.session().id.clone();
        let preserve_prompt = old_id == loaded.id && self.session_is_read_only();

        if self.core.startup_overrides.mode.is_none() {
            if let Some(mode) = loaded.mode.as_deref().and_then(AgentMode::parse) {
                self.set_mode(mode, false);
            }
        }
        if !self.core.startup_overrides.fixes_model_selection() {
            if let Some(ref model_key) = loaded.model {
                self.restore_session_model(&loaded.id, model_key);
            }
        }
        if self.core.startup_overrides.reasoning_effort.is_none() {
            if let Some(effort) = loaded.reasoning_effort.clone() {
                self.set_reasoning_effort(effort, false)
                    .expect("restored reasoning reconciliation cannot fail");
            }
        }

        let (transcript, unrecorded) = match transcript {
            StoredTranscript::Records(transcript) => (*transcript, None),
            StoredTranscript::History(session) => {
                (LoadedTranscript::full(Transcript::new()), Some(session))
            }
        };
        let record_window_len = transcript
            .record_window
            .as_ref()
            .map_or(0, |window| window.records.len());
        smelt_perf::perf::record_value("session:resume:store_backed", 1);
        smelt_perf::perf::record_value(
            "transcript:record_window:active_records",
            record_window_len as u64,
        );
        self.install_loaded_session(loaded);
        self.bump_epoch("session_epoch");
        self.core.reset_session_access();
        if !preserve_prompt {
            self.prompt.clear_queue();
            let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
            self.prompt.input.clear(&mut pctx);
        }
        self.clear_transcript();
        self.conversation
            .install_loaded_store_session(transcript, history, store_head);
        if let Some(session) = unrecorded {
            let transcript = self.build_transcript(&session);
            self.conversation
                .replace_transcript_from_history(transcript);
        }
        if let Err(cause) = self.conversation.open_mut().claim_writer_access(writer) {
            self.notify_writer_startup_failure(&cause);
        }
        self.publish_shared_session_state();
        self.core
            .signals
            .emit_dyn("session_ended", std::rc::Rc::new(old_id));
        self.core.signals.emit_dyn(
            "session_started",
            std::rc::Rc::new(self.conversation.session().id.clone()),
        );
        self.publish_history_delta(HistoryDeltaKind::Loaded);
        while self.core.engine.try_recv().is_ok() {}
    }

    /// The transcript of `session`, with the app lent to the Lua that words
    /// its tool calls.
    pub(super) fn build_transcript(&mut self, session: &smelt_session::Session) -> Transcript {
        let lua = self.lua.execution();
        crate::lua::scope_app(self, || build_transcript_from_session(&lua, session))
    }

    /// Rebuilds the transcript from the whole history. Its records are
    /// written again with the next save.
    pub(crate) fn rebuild_transcript_from_history(&mut self) {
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

    pub(crate) fn session_history_len(&self) -> usize {
        self.conversation.history_len()
    }

    pub(crate) fn session_is_empty(&self) -> bool {
        self.conversation.document().history().is_empty()
    }

    pub(crate) fn session_history_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> Result<Vec<HistoryItem>, String> {
        self.conversation.document().history_range(range)
    }

    pub(crate) fn session_append_history(&mut self, item: HistoryItem) -> usize {
        self.conversation.append_history_item(item)
    }

    fn commit_request_history_item_to_document(
        &mut self,
        item: HistoryItem,
        block: Option<Block>,
    ) -> usize {
        self.conversation.commit_request_history_item(item, block)
    }

    pub(crate) fn session_truncate_from(&mut self, index: usize) -> Result<(), String> {
        self.conversation
            .truncate_history(index, self.active_context_token_identity())?;
        Ok(())
    }

    pub(crate) fn session_set_checkpoint(
        &mut self,
        checkpoint: Option<smelt_session::ContextCheckpoint>,
    ) {
        self.conversation.set_checkpoint(checkpoint);
    }

    // ── History / session ────────────────────────────────────────────────

    pub(crate) fn schedule_session_save(&mut self) {
        self.pending_session_save = true;
        self.save_deferred_session_batch_if_ready();
    }

    pub(crate) fn save_deferred_session_batch_if_ready(&mut self) {
        if !self.pending_session_save {
            return;
        }
        if self.prompt_input_is_busy() || self.conversation.open().automatic_save_blocked() {
            return;
        }
        self.pending_session_save = false;
        if self.session_document_has_unflushed_work() {
            self.save_session();
        }
    }

    pub(crate) fn retry_blocked_persistence(&mut self) -> bool {
        let metadata = self.runtime_session_metadata();
        match self.conversation.retry_blocked_persistence(metadata) {
            Ok(smelt_session::SaveStatus::Unchanged) => false,
            Ok(smelt_session::SaveStatus::DeferredStartup) => {
                self.pending_session_save = true;
                self.request_urgent_render();
                true
            }
            Ok(_) => true,
            Err(message) => {
                self.notify_session_save_failure(&self.conversation.session().id.clone(), &message);
                false
            }
        }
    }

    pub(crate) fn save_session(&mut self) {
        self.pending_session_save = false;
        let _perf = smelt_perf::perf::begin("session:save");
        let metadata = self.runtime_session_metadata();
        match self.conversation.save(metadata) {
            Ok(smelt_session::SaveStatus::Unchanged) => {
                smelt_perf::perf::record_value("session:save:skipped_unchanged", 1);
            }
            Ok(smelt_session::SaveStatus::DeferredStartup) => {
                self.pending_session_save = true;
                self.request_urgent_render();
            }
            Ok(smelt_session::SaveStatus::SkippedReadOnly)
            | Ok(smelt_session::SaveStatus::DurableEphemeral)
            | Ok(smelt_session::SaveStatus::Submitted) => {}
            Err(message) => {
                self.notify_session_save_failure(&self.conversation.session().id.clone(), &message);
            }
        }
    }

    fn runtime_session_metadata(&self) -> smelt_session::RuntimeSessionMetadata {
        self.core
            .config
            .session_metadata(self.conversation.session(), smelt_session::now_ms())
    }

    pub(crate) fn update_session_persist_metadata(&mut self) {
        let metadata = self.runtime_session_metadata();
        self.conversation.update_runtime_metadata(metadata);
    }

    pub(crate) fn session_document_has_unflushed_work(&self) -> bool {
        self.conversation.open().has_unflushed_work()
    }

    /// Saves every change and waits until it is durable.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn save_session_and_flush(&mut self) {
        self.save_session_and_flush_with_timeout(
            smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
        );
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn save_session_and_flush_with_timeout(&mut self, timeout: std::time::Duration) {
        self.save_session();
        if self.conversation.open().has_saver() {
            let _ = self.flush_persist_until(std::time::Instant::now() + timeout);
        }
    }

    /// Waits until every submitted save is durable.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn flush_persist(&mut self) -> smelt_session::writer::PersistenceFlushOutcome {
        self.flush_persist_until(
            std::time::Instant::now() + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
        )
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn flush_persist_until(
        &mut self,
        deadline: std::time::Instant,
    ) -> smelt_session::writer::PersistenceFlushOutcome {
        let outcome = self.conversation.open_mut().flush_until(deadline);
        // Failures reach the user through the persistence report.
        self.drain_persist_reports();
        if outcome == smelt_session::writer::PersistenceFlushOutcome::Deadline {
            self.notify_session_save_failure(
                &self.conversation.session().id.clone(),
                "session save did not finish in time",
            );
        }
        outcome
    }

    fn close_session_persistence_until(&mut self, deadline: std::time::Instant) -> bool {
        let session_id = self.conversation.session().id.clone();
        match self.conversation.open_mut().close_until(deadline) {
            Ok(()) => true,
            Err(message) => {
                self.notify_session_save_failure(&session_id, &message);
                self.restore_session_writer();
                false
            }
        }
    }

    /// Gives a session that stays open a writer again after a refused close
    /// stopped its old one.
    pub(super) fn restore_session_writer(&mut self) {
        if !self.conversation.open().has_saver() && !self.conversation.open().is_read_only() {
            self.claim_writer_access_for_current_session();
        }
    }

    pub(crate) fn shutdown_persist(&mut self) -> Result<(), String> {
        self.save_session();
        let deadline =
            std::time::Instant::now() + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE;
        if self.close_session_persistence_until(deadline) {
            Ok(())
        } else {
            Err("session persistence did not close at the current generation".into())
        }
    }

    /// Removes the unoriginated block of the record before `record` when it
    /// repeats the block of `record`, and returns the record index where a
    /// checkpoint marker for `record` goes.
    fn suppress_duplicate_carried_tail_before(&mut self, record: usize) -> usize {
        let history = self.conversation.transcript().history();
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
        let lua = self.lua.execution();
        let kept = crate::lua::scope_app(self, || kept_history_items(&kept_items, &lua));
        let record = match transcript_record_for_checkpoint(
            self.conversation.transcript().history(),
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

    pub(crate) fn install_context_checkpoint(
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
            self.clear_compaction_preview();
            self.notify("nothing old enough to compact".to_string());
            return false;
        }
        self.session_set_checkpoint(self.conversation.session().checkpoint.clone());
        let follow_tail = self.transcript_win().is_following_tail();
        self.clear_compaction_preview();
        self.reset_visible_context_tokens();
        self.refresh_compaction_marker();
        self.publish_history_delta(HistoryDeltaKind::Checkpoint);
        self.schedule_session_save();
        if follow_tail {
            self.transcript_win_mut().follow_tail();
        }
        true
    }

    /// The history the model sees: the checkpoint summary, then the history since it.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn model_history_source(&self) -> Result<protocol::ModelHistorySource, String> {
        self.conversation.document().model_history_read().read()
    }

    pub(crate) fn model_history_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.conversation.document().model_messages()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn model_history(&self) -> Vec<HistoryItem> {
        self.model_history_source()
            .expect("read model history")
            .items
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

    pub(crate) fn stage_request_history_item(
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

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn commit_request_history_item(
        &mut self,
        item: HistoryItem,
        block: Option<Block>,
    ) -> protocol::ModelHistorySource {
        let history = self.stage_request_history_item(item, block);
        let history = history.read().expect("prepare fixture request history");
        self.save_session_and_flush();
        history
    }

    #[cfg(test)]
    pub(crate) fn show_user_message(&mut self, input: &str) {
        self.push_block(Block::user_message(
            &protocol::Content::text(input),
            None,
            None,
            false,
            None,
        ));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use protocol::Content;
    use smelt_session::ContextCheckpoint;

    #[test]
    fn history_delta_kinds_define_signal_labels_and_epoch_invalidation() {
        let cases = [
            (HistoryDeltaKind::Append, "append", false),
            (HistoryDeltaKind::Checkpoint, "checkpoint", false),
            (HistoryDeltaKind::Cleared, "cleared", true),
            (HistoryDeltaKind::Forked, "forked", true),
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

    pub(crate) fn session_reader(
        app: &crate::app::test_harness::TestApp,
        session_id: &str,
    ) -> smelt_store::SessionReader {
        app.tui
            .core
            .sessions
            .reader(session_id)
            .expect("open stored session")
    }

    pub(crate) fn stored_history(
        reader: &smelt_store::SessionReader,
    ) -> Vec<protocol::HistoryItem> {
        let state = reader.state().expect("read session state");
        reader
            .history_range(0, state.head.history_len.get())
            .expect("read canonical history")
    }

    pub(crate) fn stored_transcript(
        reader: &smelt_store::SessionReader,
    ) -> Vec<smelt_store::StoredTranscriptBlock> {
        let state = reader.state().expect("read session state");
        reader
            .transcript_range(0, state.head.transcript_record_count.get())
            .expect("read canonical transcript")
    }

    #[test]
    fn missing_session_model_key_is_retained_as_pending_selection() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .core
            .config
            .providers
            .push(smelt_core::config::ProviderConfig {
                name: Some("managed".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            });
        let revision = app.tui.core.config.revision;
        app.tui.core.config.context_window = Some(128_000);

        let session_id = app.session_id();
        app.tui
            .restore_session_model(&session_id, "managed/future-model");

        assert_eq!(
            app.tui.core.config.model_selection.requested_key.as_deref(),
            Some("managed/future-model")
        );
        assert_eq!(
            app.tui.core.config.model_selection.requested_by,
            smelt_core::ModelSelectionSource::Session
        );
        assert!(app.tui.core.config.active_model().is_none());
        assert_eq!(app.tui.core.config.context_window, None);
        assert_eq!(app.tui.core.config.revision, revision.wrapping_add(1));
        assert!(app.run_lua(
            r#"
                assert(smelt.signal.get("model") == nil)
                local status = smelt.model.status()
                assert(status.requested == "managed/future-model")
                assert(status.availability == "pending")
                local levels = smelt.reasoning.cycle_list()
                assert(#levels == 1)
                assert(levels[1] == "off")
            "#,
        ));
    }

    #[test]
    fn missing_static_session_model_keeps_the_current_fallback() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let previous = app.tui.core.config.model_selection.clone();
        let revision = app.tui.core.config.revision;

        let session_id = app.session_id();
        app.tui.restore_session_model(&session_id, "removed/model");

        assert_eq!(app.tui.core.config.model_selection, previous);
        assert_eq!(app.tui.core.config.revision, revision);
        assert!(app.toast().is_some_and(|notification| {
            notification.scope == "session" && notification.session_id == Some(session_id)
        }));
    }

    fn perf_value_max(label: &str) -> u64 {
        smelt_perf::perf::snapshot()
            .values
            .into_iter()
            .find(|row| row.label == label)
            .map(|row| row.max)
            .unwrap_or(0)
    }

    pub(crate) fn assert_perf_value_absent(label: &str) {
        let value = perf_value_max(label);
        assert_eq!(value, 0, "{label} recorded {value}, expected no samples");
    }

    fn assert_no_full_store_reads() {
        let snapshot = smelt_perf::perf::snapshot();
        for label in [
            "session:load_full",
            "session:full_materialized",
            "transcript:build_from_session:history_items",
        ] {
            let samples = snapshot
                .durations
                .iter()
                .filter(|row| row.label == label)
                .map(|row| row.count)
                .chain(
                    snapshot
                        .values
                        .iter()
                        .filter(|row| row.label == label)
                        .map(|row| row.count),
                )
                .sum::<usize>();
            assert_eq!(samples, 0, "{label} recorded {samples} samples");
        }
    }

    pub(crate) fn large_saved_session_app(history_len: usize) -> crate::app::test_harness::TestApp {
        saved_session_app(history_len, false)
    }

    /// A saved session whose whole history precedes a compaction checkpoint, so
    /// a resume keeps none of it in memory.
    pub(crate) fn compacted_saved_session_app(
        history_len: usize,
    ) -> crate::app::test_harness::TestApp {
        saved_session_app(history_len, true)
    }

    fn numbered_history(len: usize) -> Vec<HistoryItem> {
        (0..len)
            .map(|idx| {
                if idx.is_multiple_of(2) {
                    user(&format!("old user {idx}"))
                } else {
                    assistant(&format!("old assistant {idx}"))
                }
            })
            .collect()
    }

    /// A saved session that this process wrote itself, so its whole history
    /// is still in memory.
    fn in_memory_session_app(history: Vec<HistoryItem>) -> crate::app::test_harness::TestApp {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        for item in history {
            app.session_append_history(item);
        }
        app.show_history();
        app.tui.save_session_and_flush();
        app
    }

    fn saved_session_app(history_len: usize, compacted: bool) -> crate::app::test_harness::TestApp {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.first_user_message = Some("old user 0".into());
        session.history = numbered_history(history_len);
        if compacted {
            session.checkpoint = Some(ContextCheckpoint {
                kind: "compaction".to_string(),
                summary: "summary of old history".into(),
                first_live_index: history_len,
                ..Default::default()
            });
        }

        let target_id = session.id.clone();
        app.load_session(session);
        let close_deadline_notice = app.toast().is_some_and(|notice| {
            notice.summary.contains("deadline") || notice.summary.contains("before session close")
        });
        assert_eq!(
            app.tui.conversation.session().id,
            target_id,
            "large fixture was not adopted, close_deadline_notice={close_deadline_notice}"
        );
        app
    }

    pub(crate) fn user(text: &str) -> HistoryItem {
        HistoryItem::user(Content::text(text))
    }

    pub(crate) fn assistant(text: &str) -> HistoryItem {
        HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(Content::text(text)),
            None,
            Vec::new(),
        ))
    }

    #[test]
    fn session_load_replaces_the_transcript() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.show_user_message("stale visible block");
        // Keep fixture persistence outside the interactive close deadline.
        app.save_session_and_flush();

        let mut session = app.new_session();
        session.history = vec![user("loaded user"), assistant("loaded assistant")];
        let target_id = session.id.clone();

        app.load_session(session);
        let close_deadline_notice = app.toast().is_some_and(|notice| {
            notice.summary.contains("deadline") || notice.summary.contains("before session close")
        });
        assert_eq!(
            app.tui.conversation.session().id,
            target_id,
            "session was not adopted, close_deadline_notice={close_deadline_notice}"
        );

        let history = app.tui.conversation.transcript().history();
        let visible_text = history
            .window()
            .iter()
            .filter_map(|id| match history.block(*id) {
                Some(Block::User { text, .. }) => Some(text.clone()),
                Some(Block::Text { content }) => Some(content.snapshot()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(visible_text, vec!["loaded user", "loaded assistant"]);
    }

    #[test]
    fn session_load_close_deadline_preserves_source_and_allows_retry() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        let source_id = app.session_id();
        let clock_before = protocol::clock::unix_time_ms(app.tui.core.clock.as_ref());
        let release = app.pause_persistence();
        app.tui.show_user_message("stale visible block");
        let mut session = app.new_session();
        session.history = vec![user("loaded user"), assistant("loaded assistant")];
        let target_id = session.id.clone();

        app.store_session(&session);
        assert!(!app.tui.load_session_by_id(&target_id));
        let retained_id = app.session_id();
        let retained_text = app.render_to_frame().text();
        let close_deadline_notice = app
            .toast()
            .is_some_and(|notice| notice.summary.contains("did not finish in time"));
        let unflushed = app.session_document_has_unflushed_work();
        release.send(()).unwrap();
        assert_eq!(retained_id, source_id);
        assert!(retained_text.contains("stale visible block"));
        assert!(!retained_text.contains("loaded user"));
        assert!(close_deadline_notice);
        assert!(unflushed);
        assert_eq!(
            protocol::clock::unix_time_ms(app.tui.core.clock.as_ref()),
            clock_before
        );
        assert!(matches!(
            app.flush_persist(),
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ));

        assert!(app.load_session_by_id(&target_id));
        assert_eq!(app.tui.conversation.session().id, target_id);
        let loaded_text = app.render_to_frame().text();
        assert!(loaded_text.contains("loaded user"));
        assert!(loaded_text.contains("loaded assistant"));
        assert!(!loaded_text.contains("stale visible block"));
        assert_eq!(
            protocol::clock::unix_time_ms(app.tui.core.clock.as_ref()),
            clock_before
        );
    }

    #[test]
    fn session_load_saves_the_source_before_adopting_the_target() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("first source message");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let release = app.pause_persistence();
        app.tui.show_user_message("last source message");
        let mut target = app.new_session();
        target.history = vec![user("replacement user")];
        let target_id = target.id.clone();
        app.store_session(&target);

        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            release.send(()).unwrap();
        });
        assert!(app.tui.load_session_by_id(&target_id));
        release_thread.join().unwrap();

        assert_eq!(app.session_snapshot().id, target_id);
        assert!(app
            .render_unsettled_silent()
            .text()
            .contains("replacement user"));
        let source = stored_transcript(&session_reader(&app, &source_id));
        assert!(source
            .iter()
            .any(|record| record.preview_text().contains("last source message")));
        app.assert_invariants();
    }

    #[test]
    fn saving_replaces_stored_history_of_the_same_length() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut initial = app.new_session();
        initial.history = vec![user("initial user"), assistant("initial assistant")];
        let id = initial.id.clone();
        app.load_session(initial);

        app.tui
            .session_truncate_from(0)
            .expect("drop the stored history");
        app.session_append_history(user("replacement user"));
        app.session_append_history(assistant("replacement assistant"));
        app.tui.save_session_and_flush();

        let reader = session_reader(&app, &id);
        let history = stored_history(&reader);
        assert_eq!(
            history,
            vec![user("replacement user"), assistant("replacement assistant")]
        );
    }

    fn is_compaction_summary_item(item: &HistoryItem) -> bool {
        matches!(
            item,
            HistoryItem::User { content, .. }
                if matches!(
                    protocol::classify_user_history_content(content),
                    protocol::UserHistoryContent::CompactionSummary { .. }
                )
        )
    }

    async fn add_background_process(app: &mut crate::app::test_harness::TestApp) -> String {
        app.tui
            .core
            .jobs
            .spawn_background(
                "sleep 30",
                &smelt_tools::process::ShellSpec::default(),
                &app.tui.core.env.cwd(),
                std::time::Instant::now(),
            )
            .await
            .expect("spawn background job")
    }

    #[test]
    fn display_only_request_append_preserves_persisted_history_prefix() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.first_user_message = Some("old user".into());
        session.history = vec![user("old user"), assistant("old assistant")];

        app.load_session(session);
        let id = app.session_id();

        let source = app.commit_request_history_item(
            user("new user"),
            Some(Block::User {
                text: "new user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );

        assert_eq!(source.items.len(), 2, "the context precedes the new item");
        assert_eq!(app.tui.conversation.document().history_len(), 3);
        assert!(
            app.toast().is_none(),
            "display-only append should persist without error: {:?}",
            app.toast()
        );

        let reader = session_reader(&app, &id);
        let rows = stored_history(&reader);
        assert_eq!(
            rows,
            vec![
                user("old user"),
                assistant("old assistant"),
                user("new user")
            ]
        );
        let records = stored_transcript(&reader);
        assert!(records.iter().any(|record| record.history_idx == Some(2)));
    }

    #[test]
    fn normal_request_append_preserves_persisted_history_prefix() {
        let mut app = in_memory_session_app(vec![user("old user"), assistant("old assistant")]);
        app.tui
            .shutdown_persist()
            .expect("persist and close loaded fixture actor");

        let id = app.session_id();
        let source = app.commit_request_history_item(
            user("new user"),
            Some(Block::User {
                text: "new user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );

        assert_eq!(source.items.len(), 2, "the context precedes the new item");
        assert_eq!(app.tui.session_history_len(), 3);

        let reader = session_reader(&app, &id);
        let rows = stored_history(&reader);
        assert_eq!(
            rows,
            vec![
                user("old user"),
                assistant("old assistant"),
                user("new user")
            ]
        );
        let records = stored_transcript(&reader);
        assert!(records.iter().any(|record| record.history_idx == Some(2)));
    }

    #[test]
    fn normal_request_append_persists_one_canonical_item() {
        const OLD_HISTORY_LEN: usize = 256;
        let mut app = in_memory_session_app(numbered_history(OLD_HISTORY_LEN));
        let id = app.session_id();

        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let source = app.commit_request_history_item(
            user("new user"),
            Some(Block::User {
                text: "new user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );
        smelt_perf::perf::set_enabled(false);

        assert_eq!(
            source.items.len(),
            OLD_HISTORY_LEN,
            "the context precedes the new item"
        );
        assert_eq!(app.tui.session_history_len(), OLD_HISTORY_LEN + 1);
        assert_no_full_store_reads();

        let reader = session_reader(&app, &id);
        let after = reader.state().expect("read appended canonical session");
        assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
        assert_eq!(
            reader
                .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
                .expect("read persisted history tail"),
            vec![user("new user")]
        );
        let records = stored_transcript(&reader);
        assert_eq!(records.len(), OLD_HISTORY_LEN + 1);
        assert_eq!(
            records.last().and_then(|row| row.history_idx),
            Some(OLD_HISTORY_LEN as u64)
        );
    }

    #[test]
    fn session_info_counts_materialized_history_without_scanning_or_building_messages() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_ephemeral(true)
            .build();
        for _ in 0..64 {
            app.session_append_history(user("user"));
            app.session_append_history(assistant("assistant"));
        }
        assert!(!app.tui.conversation.document().is_stored());
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let counts: (usize, usize) = app
            .eval_lua(
                "local info = smelt.session.info(); return info.turn_count, info.message_count",
            )
            .unwrap();
        smelt_perf::perf::set_enabled(false);
        assert_eq!(counts, (64, 128));
        assert_perf_value_absent("session:history:scanned_items");
        app.session_append_history(user("new user"));
        assert_eq!(
            app.eval_lua::<usize>("return smelt.session.info().turn_count")
                .unwrap(),
            65
        );
        app.tui.session_truncate_from(100).unwrap();
        let counts: (usize, usize) = app
            .eval_lua(
                "local info = smelt.session.info(); return info.turn_count, info.message_count",
            )
            .unwrap();
        assert_eq!(counts, (50, 100));
    }

    #[test]
    fn checkpoint_uses_store_history_coordinates() {
        let mut app = large_saved_session_app(32);
        let id = app.session_id();
        app.load_session_by_id(&id);
        assert!(app.tui.conversation.document().is_stored());
        assert!(app.tui.conversation.document().history().items().is_empty());

        let installed = app.tui.install_context_checkpoint(
            "compaction".into(),
            "store summary".into(),
            4,
            Some(100),
        );

        assert!(installed);
        assert_eq!(app.tui.conversation.document().history().items().len(), 0);
        let checkpoint = app.tui.conversation.session().checkpoint.as_ref().unwrap();
        assert_eq!(checkpoint.first_live_index, 4);
        let source = app.tui.model_history_source().unwrap();
        assert_eq!(
            source.coordinates,
            protocol::ModelHistoryCoordinates::projected(1, 4)
        );
        assert_eq!(source.items.len(), 1 + 32 - 4);
        assert!(app.tui.conversation.open().has_unflushed_work());
    }

    #[test]
    fn clear_command_detaches_resumed_canonical_history_before_next_message() {
        const OLD_HISTORY_LEN: usize = 504;
        let mut app = large_saved_session_app(OLD_HISTORY_LEN);
        let old_id = app.session_id();
        assert!(app.load_session_by_id(&old_id));
        assert!(app.tui.conversation.document().is_stored());
        assert_eq!(app.session_message_count(), OLD_HISTORY_LEN);

        app.type_text("/clear");
        app.press(crossterm::event::KeyCode::Enter);

        assert_ne!(app.tui.conversation.session().id, old_id);
        assert!(!app.tui.conversation.document().is_stored());
        assert_eq!(app.session_message_count(), 0);

        app.type_text("fresh user");
        let submitted = user("fresh user")
            .with_sent_at_ms(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref()));
        app.press(crossterm::event::KeyCode::Enter);
        app.wait_for_turn_dispatch();

        let turn_id = app.current_turn_id().expect("fresh turn is active");
        let submitted_history_idx = app.session_message_count() - 1;
        let flush = app.flush_persist();
        assert!(matches!(
            flush,
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ));

        let history = app
            .tui
            .session_history_range(0..app.session_message_count())
            .unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|item| matches!(item, HistoryItem::User { .. }))
                .cloned()
                .collect::<Vec<_>>(),
            vec![submitted.clone()]
        );
        assert!(!history
            .iter()
            .any(|item| matches!(item, HistoryItem::Assistant(_))));

        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                turn_id,
                history: Some(protocol::HistoryDelta::new(
                    submitted_history_idx,
                    vec![submitted.clone()],
                )),
                meta: None,
            }),
        ));

        assert!(app.toast().is_none());
        assert_eq!(
            app.tui
                .session_history_range(submitted_history_idx..submitted_history_idx + 1)
                .unwrap(),
            vec![submitted.clone()]
        );
    }

    #[test]
    fn save_after_resume_persists_one_canonical_item() {
        const OLD_HISTORY_LEN: usize = 256;
        let mut app = large_saved_session_app(OLD_HISTORY_LEN);
        let id = app.session_id();
        app.load_session_by_id(&id);
        assert!(app.tui.conversation.document().is_stored());
        assert!(app.tui.conversation.document().history().items().is_empty());

        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        app.tui
            .append_engine_history_items(OLD_HISTORY_LEN, vec![assistant("new assistant")]);
        app.save_session();
        app.flush_persist();
        smelt_perf::perf::set_enabled(false);

        assert_eq!(app.session_message_count(), OLD_HISTORY_LEN + 1);
        assert!(app.tui.conversation.document().history().items().is_empty());
        assert_no_full_store_reads();

        let reader = session_reader(&app, &id);
        let after = reader.state().expect("read appended canonical session");
        assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
        let tail = reader
            .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
            .expect("read persisted tail");
        assert_eq!(tail, vec![assistant("new assistant")]);
    }

    #[test]
    fn normal_preview_and_open_use_only_bounded_store_reads() {
        let mut app = large_saved_session_app(256);
        let id = app.session_id();

        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        app.tui
            .lua
            .lua
            .globals()
            .set("session_id", id.clone())
            .expect("set session id");
        app.run_lua_result(
            r#"
                    preview_buf = smelt.buf.new({})
                    smelt.session.render_preview_into(
                        session_id,
                        { buf = preview_buf, width = 80, height = 12 }
                    )
                    "#,
        )
        .expect("request sparse session preview");
        app.render_silent();
        app.run_lua_result(
            r#"
                    local out = smelt.session.render_preview_into(
                        session_id,
                        { buf = preview_buf, width = 80, height = 12 }
                    )
                    assert(out ~= nil and out.total_rows > 0)
                    "#,
        )
        .expect("render sparse session preview");
        app.load_session_by_id(&id);
        smelt_perf::perf::set_enabled(false);

        assert_no_full_store_reads();
    }

    #[test]
    fn history_updated_save_persists_one_canonical_item() {
        const OLD_HISTORY_LEN: usize = 256;
        let mut app = large_saved_session_app(OLD_HISTORY_LEN);
        let id = app.session_id();
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        app.tui
            .set_history_from(OLD_HISTORY_LEN, vec![assistant("new assistant")]);
        app.save_session();
        app.flush_persist();
        smelt_perf::perf::set_enabled(false);

        assert_eq!(app.tui.session_history_len(), OLD_HISTORY_LEN + 1);
        assert_no_full_store_reads();

        let reader = session_reader(&app, &id);
        let after = reader.state().expect("read appended canonical session");
        assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
        assert_eq!(
            reader
                .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
                .expect("read persisted history tail"),
            vec![assistant("new assistant")]
        );
    }

    #[test]
    fn no_op_save_leaves_the_store_unchanged() {
        let mut app = large_saved_session_app(256);
        let id = app.session_id();
        let before = session_reader(&app, &id)
            .state()
            .expect("read canonical session before no-op save");

        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        app.save_session();
        app.flush_persist();
        smelt_perf::perf::set_enabled(false);

        let skipped = perf_value_max("session:save:skipped_unchanged");
        assert_eq!(
            skipped, 1,
            "no-op save did not take the unchanged fast path"
        );
        assert_no_full_store_reads();
        let after = session_reader(&app, &id)
            .state()
            .expect("read canonical session after no-op save");
        assert_eq!(after.head, before.head);
        assert_eq!(after.metadata, before.metadata);
    }

    #[test]
    fn normal_request_append_persists_touched_metadata_suffix() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let id = app.session_id();
        app.tui.commit_request_history_item(
            user("new user"),
            Some(Block::User {
                text: "new user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );

        let reader = session_reader(&app, &id);
        let snapshot = reader.state().expect("read canonical session");
        assert_eq!(stored_history(&reader), vec![user("new user")]);
        assert_eq!(snapshot.metadata_snapshots.len(), 1);
        assert_eq!(snapshot.metadata_snapshots[0].0, 1);
        assert_eq!(
            snapshot.metadata_snapshots[0].1.get("first_user_message"),
            Some(&serde_json::Value::String("new user".into()))
        );
    }

    #[test]
    fn compaction_preview_rewrites_and_clears_one_block() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.tui.update_compaction_preview("one".into());
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        app.render_to_frame();
        let id = app
            .tui
            .conversation
            .transcript()
            .compaction_preview_id()
            .expect("preview id");
        assert!(matches!(
            app.tui.conversation.transcript().history().block(id),
            Some(Block::CompactionPreview { summary }) if summary == "one"
        ));

        app.tui.update_compaction_preview("one\ntwo".into());
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        app.render_to_frame();
        assert_eq!(
            app.tui.conversation.transcript().compaction_preview_id(),
            Some(id)
        );
        assert!(matches!(
            app.tui.conversation.transcript().history().block(id),
            Some(Block::CompactionPreview { summary }) if summary == "one\ntwo"
        ));

        app.tui.clear_compaction_preview();
        assert!(app
            .tui
            .conversation
            .transcript()
            .compaction_preview_id()
            .is_none());
        assert!(app
            .tui
            .conversation
            .transcript()
            .history()
            .block(id)
            .is_none());
    }

    #[test]
    fn resumed_mode_removal_executes_the_shared_append_plan() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                "read",
                "plan",
                "plan mode",
            )),
            user("planned request"),
            HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                "read",
                "yolo",
                "yolo mode",
            )),
        ]);
        app.show_history();
        app.tui.save_session_and_flush();
        let session_id = app.session_id();
        app.resume_session(&session_id);
        assert!(app.tui.conversation.document().is_stored());

        let result =
            app.tui
                .apply_history_append_to_history(&protocol::HistoryAppend::mode_change(
                    HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                        "read",
                        "plan",
                        "plan mode",
                    )),
                    protocol::AgentMode::read(),
                ));

        assert_eq!(result, protocol::HistoryAppendResult::RemovedLast);
        assert_eq!(app.session_message_count(), 2);
        assert!(matches!(
            app.tui.session_history_range(1..2).unwrap().as_slice(),
            [HistoryItem::User { .. }]
        ));
    }

    #[test]
    fn checkpoint_commit_inserts_marker_without_rebuilding_transcript() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            user("old"),
            assistant("old reply"),
            user("recent"),
            assistant("recent reply"),
        ]);
        app.show_history();
        let before = app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .to_vec();

        let installed =
            app.tui
                .install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

        assert!(installed);
        assert_eq!(
            app.tui.conversation.session().display_context_tokens(),
            Some(0)
        );
        let usage = app
            .tui
            .core
            .signals
            .get::<protocol::TokenUsage>("tokens_used")
            .expect("tokens_used reset");
        assert_eq!(usage.context_tokens, Some(0));
        assert_eq!(usage.prompt_tokens, Some(0));
        let history = app.tui.conversation.transcript().history();
        assert_eq!(history.window().len(), before.len() + 1);
        assert_eq!(history.window()[0], before[0]);
        assert_eq!(history.window()[1], before[1]);
        assert_eq!(history.window()[2], before[2]);
        assert_eq!(history.window()[3], before[3]);
        assert!(matches!(
            history.block(history.window()[4]),
            Some(Block::Compacted { summary, .. }) if summary == "summary"
        ));
    }

    #[test]
    fn checkpoint_commit_preserves_existing_marker_at_historical_boundary() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            user("old"),
            assistant("old reply"),
            user("kept user"),
            assistant("kept reply"),
            user("newest"),
        ]);
        app.tui.conversation.set_checkpoint(Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "old summary".into(),
            first_live_index: 2,
            created_at_ms: 0,
            tokens_before: None,
            tokens_after_estimate: None,
            ..Default::default()
        }));
        app.show_history();

        let installed = app.tui.install_context_checkpoint(
            "compaction".into(),
            "new summary".into(),
            2,
            Some(100),
        );

        assert!(installed);
        let history = app.tui.conversation.transcript().history();
        let markers: Vec<_> = history
            .window()
            .iter()
            .enumerate()
            .filter_map(|(idx, id)| match history.block(*id) {
                Some(Block::Compacted { summary, .. }) => Some((idx, summary.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(markers, vec![(2, "old summary"), (6, "new summary")]);
        assert!(app.tui.conversation.open().has_unflushed_work());
    }

    #[test]
    fn checkpoint_commit_places_marker_without_existing_provenance() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            user("old"),
            assistant("old reply"),
            user("recent"),
            assistant("recent reply"),
        ]);
        for block in [
            Block::User {
                text: "old".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            },
            Block::Text {
                content: "old reply".into(),
            },
            Block::User {
                text: "recent".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            },
            Block::Text {
                content: "recent reply".into(),
            },
        ] {
            app.tui.push_block(block);
        }

        let installed =
            app.tui
                .install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

        assert!(installed);
        let history = app.tui.conversation.transcript().history();
        assert!(matches!(
            history.block(history.window()[4]),
            Some(Block::Compacted { summary, .. }) if summary == "summary"
        ));
    }

    #[test]
    fn checkpoint_projection_suppresses_duplicate_carried_tail_block() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "old".into(),
        });
        transcript.push(Block::Text {
            content: "recent".into(),
        });
        transcript.push_with_origin(
            Block::Text {
                content: "recent".into(),
            },
            smelt_core::BlockOrigin::History(1),
        );
        app.replace_transcript_document_for_harness(
            crate::app::transcript::TranscriptDocument::from_transcript(transcript),
        );

        let index = app.tui.suppress_duplicate_carried_tail_before(2);

        let history = app.tui.conversation.transcript().history();
        assert_eq!(index, 1);
        assert_eq!(history.window().len(), 2);
        assert!(
            matches!(history.block(history.window()[0]), Some(Block::Text { content }) if content == "old")
        );
        assert!(
            matches!(history.block(history.window()[1]), Some(Block::Text { content }) if content == "recent")
        );
    }

    #[test]
    fn checkpoint_commit_places_completion_after_unoriginated_tail() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .conversation
            .replace_history_for_harness(vec![user("restored"), assistant("restored reply")]);
        app.show_history();
        for item in [
            user("live old"),
            assistant("live old reply"),
            user("live recent"),
            assistant("live recent reply"),
        ] {
            app.tui.conversation.append_history_item(item);
        }
        for block in [
            Block::User {
                text: "live old".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            },
            Block::Text {
                content: "live old reply".into(),
            },
            Block::User {
                text: "live recent".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            },
            Block::Text {
                content: "live recent reply".into(),
            },
        ] {
            app.tui.push_block(block);
        }

        let installed =
            app.tui
                .install_context_checkpoint("compaction".into(), "summary".into(), 4, Some(100));

        assert!(installed);
        let history = app.tui.conversation.transcript().history();
        assert!(matches!(
            history.block(history.window()[5]),
            Some(Block::Text { content }) if content == "live recent reply"
        ));
        assert!(matches!(
            history.block(history.window()[6]),
            Some(Block::Compacted { summary, .. }) if summary == "summary"
        ));
    }

    #[test]
    fn checkpoint_commit_keeps_historical_and_user_compacted_blocks() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            HistoryItem::user(protocol::compaction_summary_content(
                "user-written summary-looking block",
            )),
            assistant("reply"),
            user("recent"),
        ]);
        app.tui.conversation.set_checkpoint(Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "old summary".into(),
            first_live_index: 2,
            created_at_ms: 0,
            tokens_before: None,
            tokens_after_estimate: None,
            ..Default::default()
        }));
        app.show_history();

        let installed = app.tui.install_context_checkpoint(
            "compaction".into(),
            "new summary".into(),
            2,
            Some(100),
        );

        assert!(installed);
        let history = app.tui.conversation.transcript().history();
        let summaries: Vec<_> = history
            .window()
            .iter()
            .filter_map(|id| match history.block(*id) {
                Some(Block::Compacted { summary, .. }) => Some(summary.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            summaries,
            vec![
                "user-written summary-looking block",
                "old summary",
                "new summary",
            ]
        );
    }

    #[test]
    fn ephemeral_session_save_does_not_create_persistent_session_dir() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_ephemeral(true)
            .build();
        let persistent_dir = app
            .tui
            .core
            .sessions
            .artifact_dir_for(app.tui.conversation.session());
        let temp_dir = app.tui.current_artifact_dir();
        app.session_append_history(user("temporary"));

        app.save_session();
        app.flush_persist();

        assert!(app.tui.ephemeral());
        assert!(temp_dir.exists());
        assert!(!persistent_dir.exists());
        assert_eq!(app.tui.conversation.resume_argv(), None);
        let shared = app.tui.conversation.shared_state().unwrap();
        assert_eq!(shared.resume_argv, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_session_stops_background_processes() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        add_background_process(&mut app).await;
        assert_eq!(app.tui.core.jobs.running_count(), 1);

        app.reset_session();

        assert_eq!(app.tui.core.jobs.running_count(), 0);
        assert!(app.tui.core.jobs.list().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_session_stops_background_processes() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        add_background_process(&mut app).await;
        assert_eq!(app.tui.core.jobs.running_count(), 1);

        let loaded = smelt_session::Session::new(99, std::path::PathBuf::from("/tmp/loaded"));
        app.load_session(loaded);

        assert_eq!(app.tui.core.jobs.running_count(), 0);
        assert!(app.tui.core.jobs.list().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fork_session_stops_background_processes() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .conversation
            .replace_history_for_harness(vec![user("hello")]);
        add_background_process(&mut app).await;
        assert_eq!(app.tui.core.jobs.running_count(), 1);

        app.fork_session();

        assert_eq!(app.tui.core.jobs.running_count(), 0);
        assert!(app.tui.core.jobs.list().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fork_session_cancels_session_bound_lua_tasks() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .conversation
            .replace_history_for_harness(vec![user("hello")]);
        app.exec_lua_entry(
            r#"
                _G.__fork_task_completed__ = false
                smelt.spawn(function()
                    smelt.sleep(10000)
                    _G.__fork_task_completed__ = true
                end)
                "#,
        )
        .expect("start session-bound Lua task");

        app.fork_session();

        let now = app.tui.core.clock.instant_now() + std::time::Duration::from_secs(20);
        let lua = app.tui.lua.execution();
        let outputs = crate::lua::scope_app(&mut app.tui, || lua.drive_tasks(now));
        assert!(outputs.is_empty(), "cancelled task produced output");
        let completed: bool = app
            .eval_lua("return _G.__fork_task_completed__")
            .expect("read cancelled task state");
        assert!(!completed, "pre-fork Lua task crossed the session boundary");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quit_cleanup_stops_background_processes() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        add_background_process(&mut app).await;
        assert_eq!(app.tui.core.jobs.running_count(), 1);

        app.tui.stop_shell_jobs();

        assert_eq!(app.tui.core.jobs.running_count(), 0);
        assert!(app.tui.core.jobs.list().is_empty());
    }

    #[test]
    fn is_compaction_summary_detects_prefix() {
        let item = HistoryItem::user(protocol::compaction_summary_content("here is the summary"));
        assert!(is_compaction_summary_item(&item));

        let normal = HistoryItem::user(Content::text("hello world"));
        assert!(!is_compaction_summary_item(&normal));
    }

    #[test]
    fn history_snapshots_truncate_entries_beyond_idx() {
        let mut snaps = smelt_session::HistorySnapshots::from_vec(vec![(1, 10), (3, 30), (5, 50)]);
        snaps.truncate_after(4);
        assert_eq!(snaps.as_slice(), &[(1, 10), (3, 30)]);
        snaps.truncate_after(0);
        assert!(snaps.is_empty());
    }

    #[test]
    fn model_history_checkpoint_skip_count() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            user("0"),
            assistant("0a"),
            user("1"),
            assistant("1a"),
            user("2"),
            assistant("2a"),
        ];
        session.checkpoint = Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "s".into(),
            first_live_index: 4, // keep user("2") and assistant("2a")
            created_at_ms: 0,
            tokens_before: None,
            tokens_after_estimate: None,
            ..Default::default()
        });
        let document =
            smelt_session::SessionDocument::new(session, smelt_session::NoRecords::default(), None);
        let model = document.model_history_read().read().unwrap().items;
        assert_eq!(model.len(), 3); // summary + user("2") + assistant("2a")
        assert!(
            matches!(&model[0], HistoryItem::User { content, .. } if content.text_content().contains("s"))
        );
        assert_eq!(model[1..], vec![user("2"), assistant("2a")]);
    }
}
