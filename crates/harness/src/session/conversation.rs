use crate::transcript::{self, reasoning_summary_block, ReasoningSummary, SessionTranscript};
use smelt_core::confirms::Origin;
use smelt_session::document::{
    HistoryMutation, MetadataMutation, TurnStateMutation, UsageMutation,
};
use smelt_session::{ContextTokenIdentity, OpenSession, RuntimeSessionMetadata, SessionDocument};
use smelt_transcript::content::stream_parser::StreamParser;
use smelt_transcript::transcript_model::{BlockHistory, BlockId, BlockOrigin};

use super::agent::{CommandScope, PendingTool, TurnState};
use super::pending::PendingHistory;
use super::queue::QueuedInput;
use super::request_hooks::RequestHooks;
use super::submissions::Submissions;
use super::turn::SessionTurns;
use smelt_kernel::queue::InputQueue;

/// Which channel of the response a delta streams into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Text,
    Thinking,
}

/// A reasoning summary part still receiving deltas.
#[derive(Default)]
struct SummaryDraft {
    text: String,
    /// Deltas arrived since the part was last rendered as finished.
    streaming: bool,
    title: Option<String>,
    previous: Option<ReasoningSummary>,
}

struct SummaryPart {
    id: String,
    block_id: Option<smelt_transcript::transcript_model::BlockId>,
    after: Option<smelt_transcript::transcript_model::BlockId>,
    draft: Option<SummaryDraft>,
}

/// The conversation: its history and transcript, the turn that runs, and what
/// waits for one. They change together and are saved together.
pub struct Conversation {
    open: OpenSession<SessionTranscript>,
    pub queue: InputQueue<QueuedInput>,
    /// The revision of the queue that the saved session holds. `None` while it
    /// holds one that an earlier process left there.
    pub(super) kept_queue: Option<u64>,
    /// What programs submitted that did not become a turn yet.
    pub(crate) submissions: Submissions,
    pub turns: SessionTurns,
    pub request_hooks: RequestHooks,
    pub pending: PendingHistory,
    parser: StreamParser,
    /// The drafts of tool calls whose arguments outgrew their description.
    outgrown_drafts: Vec<BlockId>,
    // Keep completed slots until response acceptance so delayed parts retain their position.
    summary_parts: Vec<SummaryPart>,
    response_draft_blocks: Vec<smelt_transcript::transcript_model::BlockId>,
    /// The pending revision and pending block count the transcript showed when
    /// it last took the pending deliveries.
    shown_pending: Option<(u64, usize)>,
    /// Earliest canonical suffix whose transcript projection must be rebuilt
    /// after live stream-parser blocks finish.
    pending_transcript_history_rebuild_from: Option<usize>,
    active_turn: Option<TurnState>,
    /// The calls that run, of the turn and of what a native agent does beside it.
    pending_tools: Vec<PendingTool>,
    pub command: CommandScope,
    /// The mode the running turn was last given.
    pub(super) applied_mode: protocol::AgentMode,
    pub(super) applied_reasoning_effort: protocol::ReasoningEffort,
    /// The turn under preparation.
    pub(super) starting: super::agent::TurnSubmissions,
    ownership_recovery: super::session_load::OwnershipRecovery,
}

impl Conversation {
    pub fn new(
        open: OpenSession<SessionTranscript>,
        applied_mode: protocol::AgentMode,
        applied_reasoning_effort: protocol::ReasoningEffort,
    ) -> Self {
        let mut turns = SessionTurns::default();
        turns.restore(open.session().last_turn_id);
        Self {
            open,
            queue: InputQueue::default(),
            kept_queue: Some(0),
            submissions: Submissions::default(),
            turns,
            request_hooks: RequestHooks::default(),
            pending: PendingHistory::default(),
            parser: StreamParser::new(),
            outgrown_drafts: Vec::new(),
            summary_parts: Default::default(),
            response_draft_blocks: Vec::new(),
            shown_pending: None,
            pending_transcript_history_rebuild_from: None,
            active_turn: None,
            pending_tools: Vec::new(),
            command: CommandScope::default(),
            applied_mode,
            applied_reasoning_effort,
            starting: Default::default(),
            ownership_recovery: Default::default(),
        }
    }

    pub(super) fn is_saved(&self) -> bool {
        !self.open.is_ephemeral()
    }

    /// The ID of the session.
    pub fn id(&self) -> &str {
        &self.session().id
    }

    pub fn session(&self) -> &smelt_session::Session {
        self.open.session()
    }

    pub fn document(&self) -> &SessionDocument<SessionTranscript> {
        self.open.document()
    }

    pub fn document_mut(&mut self) -> &mut SessionDocument<SessionTranscript> {
        self.open.document_mut()
    }

    /// The session, for changes that need no saving.
    fn session_mut(&mut self) -> &mut smelt_session::Session {
        self.open.document_mut().session_mut()
    }

    pub(crate) fn install_startup_runtime(&mut self, runtime: &smelt_core::RuntimeState) {
        let session = self.session_mut();
        session.mode = Some(runtime.mode.as_str().to_string());
        session.reasoning_effort = Some(runtime.reasoning_effort.clone());
        session.model = runtime.active_model().map(|model| model.key.clone());
        session.fast_mode = Some(runtime.settings.fast_mode);
        self.applied_mode = runtime.mode.clone();
        self.applied_reasoning_effort = runtime.reasoning_effort.clone();
    }

    /// The transcript that the session saves and shows its clients.
    #[cfg(any(test, feature = "harness"))]
    pub fn records_mut(&mut self) -> &mut SessionTranscript {
        self.document_mut().records_mut()
    }

    pub fn records(&self) -> &SessionTranscript {
        self.open.document().records()
    }

    /// Records that the background work of call `id` ended.
    pub fn end_background_job(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        outcome: protocol::BackgroundOutcome,
        ended_at_ms: Option<u64>,
    ) {
        self.edit(|records| {
            records
                .history_mut()
                .end_background_job(id, outcome, ended_at_ms)
        });
    }

    pub(crate) fn set_display_state(
        &mut self,
        invocation_id: protocol::InvocationId,
        display_state: Option<serde_json::Value>,
    ) -> bool {
        self.edit(|records| {
            records
                .history_mut()
                .set_display_state(invocation_id, display_state)
        })
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn active_tool_block_id(
        &self,
        invocation_id: protocol::InvocationId,
    ) -> Option<smelt_transcript::transcript_model::BlockId> {
        self.parser.active_tool_block_id(invocation_id)
    }

    pub(crate) fn active_tool_output_content(
        &self,
        invocation_id: protocol::InvocationId,
    ) -> Option<smelt_transcript::transcript_content::TranscriptContent> {
        let block_id = self.parser.active_tool_block_id(invocation_id)?;
        self.records()
            .history()
            .tool_state(block_id)?
            .output
            .as_ref()
            .map(|output| output.content.clone())
    }

    pub(crate) fn promote_last_reasoning_summary(&mut self) -> Option<ReasoningSummary> {
        let id = self.records().history().last_transcript_block_id()?;
        if !self.response_draft_blocks.contains(&id) {
            return None;
        }
        self.records().last_reasoning_summary()
    }

    pub(crate) fn install_loaded_store_session(
        &mut self,
        transcript: BlockHistory,
        history: smelt_session::history::SessionHistory,
        store_head: smelt_store::StoreHead,
    ) {
        let document = self.document_mut();
        document.records_mut().open(transcript);
        document.install_stored_history(history, store_head);
    }

    pub(super) fn finish_loading(&mut self) {
        self.document_mut().finish_loading();
    }

    pub(crate) fn install_rewind_prefix(&mut self, transcript: BlockHistory) {
        self.document_mut().records_mut().rewind_to(transcript);
        self.clear_stream_tools();
    }

    /// Changes the transcript.
    fn edit<R>(&mut self, change: impl FnOnce(&mut SessionTranscript) -> R) -> R {
        transcript::edit(self.open.document_mut(), change)
    }

    /// Changes the transcript as what the agent streams says.
    fn stream<R>(&mut self, change: impl FnOnce(&mut StreamParser, &mut BlockHistory) -> R) -> R {
        let parser = &mut self.parser;
        transcript::edit(self.open.document_mut(), |records| {
            change(parser, records.history_mut())
        })
    }

    pub fn append_history_item(&mut self, item: protocol::HistoryItem) -> usize {
        self.document_mut()
            .apply_history(HistoryMutation::AppendItem { item })
            .history_idx
            .expect("history append returns its canonical index")
    }

    pub fn commit_request_history_item(
        &mut self,
        item: protocol::HistoryItem,
        block: Option<smelt_transcript::transcript_model::Block>,
    ) -> usize {
        transcript::commit_request_item(self.document_mut(), item, block)
            .history_idx
            .expect("request history commit returns its canonical index")
    }

    pub(crate) fn truncate_history(
        &mut self,
        index: usize,
        identity: ContextTokenIdentity,
    ) -> Result<Option<protocol::TurnMeta>, String> {
        let user_turn_count = self.document().history().user_turn_count_before(index)?;
        Ok(self
            .document_mut()
            .apply_history(HistoryMutation::TruncateFrom {
                index,
                user_turn_count: Some(user_turn_count),
                identity,
            })
            .turn_meta)
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn rewind_history(
        &mut self,
        index: usize,
        keep_checkpoint_at_boundary: bool,
        identity: ContextTokenIdentity,
    ) -> Result<Option<protocol::TurnMeta>, String> {
        let count = self.document().history().user_turn_count_before(index)?;
        Ok(self.rewind_history_with_count(index, count, keep_checkpoint_at_boundary, identity))
    }

    /// Rewinding to the first live prompt leaves its summary in context.
    pub(super) fn keep_checkpoint_at(&self, index: usize) -> bool {
        let checkpoint = self.session().checkpoint.as_ref();
        checkpoint.is_some_and(|checkpoint| checkpoint.first_live_index == index)
    }

    pub(crate) fn rewind_history_with_count(
        &mut self,
        index: usize,
        user_turn_count: usize,
        keep_checkpoint_at_boundary: bool,
        identity: ContextTokenIdentity,
    ) -> Option<protocol::TurnMeta> {
        let document = self.document_mut();
        document.set_completed(false);
        document
            .apply_history(HistoryMutation::RewindTo {
                index,
                user_turn_count: Some(user_turn_count),
                keep_checkpoint_at_boundary,
                identity,
            })
            .turn_meta
    }

    pub(crate) fn update_runtime_metadata(&mut self, metadata: RuntimeSessionMetadata) {
        self.document_mut()
            .apply_metadata(MetadataMutation::UpdateRuntime {
                updated_at_ms: metadata.updated_at_ms,
                mode: metadata.mode,
                reasoning_effort: metadata.reasoning_effort,
                model: metadata.model,
                fast_mode: metadata.fast_mode,
            });
    }

    pub fn set_title(&mut self, title: String, slug: String, snapshot_history_len: usize) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetTitle {
                title,
                slug,
                snapshot_history_len,
            });
    }

    pub fn restore_metadata_after_rewind(&mut self, history_len: usize) {
        self.document_mut()
            .apply_metadata(MetadataMutation::RestoreAfterRewind { history_len });
    }

    pub fn set_fast_mode(&mut self, enabled: bool) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetFastMode { enabled });
    }

    pub fn set_cwd(&mut self, cwd: String) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetCwd { cwd });
    }

    pub fn set_projects(&mut self, projects: Vec<String>) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetProjects { projects });
    }

    pub fn set_checkpoint(&mut self, checkpoint: Option<smelt_session::ContextCheckpoint>) {
        self.document_mut()
            .apply_turn_state(TurnStateMutation::SetCheckpoint { checkpoint });
    }

    pub(super) fn append_accepted_block(
        &mut self,
        block: smelt_transcript::transcript_model::Block,
    ) -> smelt_transcript::transcript_model::BlockId {
        self.edit(|records| {
            records
                .transcript
                .push_with_origin(block, BlockOrigin::Accepted)
        })
        .expect("accepted user block")
    }

    pub(super) fn promote_accepted_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        history_index: usize,
    ) -> bool {
        self.edit(|records| records.history_mut().promote_accepted(id, history_index))
    }

    pub(super) fn remove_accepted_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
    ) {
        self.edit(|records| records.history_mut().remove_accepted(id));
    }

    pub(super) fn remove_submitted_user_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        history_index: usize,
    ) {
        self.edit(|records| {
            records
                .history_mut()
                .remove_submitted_user(id, history_index)
        });
    }

    pub fn append_block(&mut self, block: smelt_transcript::transcript_model::Block) -> bool {
        self.finish_summary_parts();
        self.edit(|records| records.transcript.push(block))
            .is_some()
    }

    /// Inserts a checkpoint marker as transcript record `record`.
    pub fn insert_checkpoint_marker(
        &mut self,
        record: usize,
        history_index: usize,
        block: smelt_transcript::transcript_model::Block,
    ) {
        self.edit(|records| {
            records
                .transcript
                .insert_checkpoint_marker_at_record(record, history_index, block)
        });
    }

    pub(crate) fn remove_transcript_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
    ) -> bool {
        self.edit(|records| records.transcript.remove_block(id))
    }

    pub fn pending_transcript_history_rebuild_from(&self) -> Option<usize> {
        self.pending_transcript_history_rebuild_from
    }

    pub(crate) fn defer_transcript_history_rebuild_from(&mut self, first_index: usize) {
        self.pending_transcript_history_rebuild_from = Some(
            self.pending_transcript_history_rebuild_from
                .map_or(first_index, |pending| pending.min(first_index)),
        );
    }

    pub(crate) fn clear_pending_transcript_history_rebuild(&mut self) {
        self.pending_transcript_history_rebuild_from = None;
    }

    pub fn has_live_transcript_blocks(&self) -> bool {
        self.parser.has_live_transcript_blocks()
    }

    pub fn replace_transcript_from_history(
        &mut self,
        transcript: smelt_transcript::content::transcript::Transcript,
    ) {
        let document = self.open.document_mut();
        document.records_mut().rebuild(transcript);
        document.record_change();
        self.clear_pending_transcript_history_rebuild();
    }

    pub fn truncate_transcript_records(&mut self, len: usize) {
        self.edit(|records| records.transcript.truncate_records(len));
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.pending.take();
        self.clear_pending_transcript_history_rebuild();
        self.edit(SessionTranscript::clear);
        self.clear_stream_parser();
    }

    pub fn update_compaction_preview(&mut self, summary: String) {
        self.edit(|records| records.show_compaction_preview(summary));
    }

    pub fn clear_compaction_preview(&mut self) {
        self.edit(SessionTranscript::clear_compaction_preview);
    }

    pub fn take_finished_blocks(&mut self) -> usize {
        self.open
            .document_mut()
            .records_mut()
            .take_finished_blocks()
    }

    pub(crate) fn rewrite_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        block: smelt_transcript::transcript_model::Block,
    ) {
        self.edit(|records| records.history_mut().rewrite(id, block));
    }

    pub(super) fn start_summary_part(&mut self, id: String) -> usize {
        if let Some(index) = self.summary_parts.iter().position(|part| part.id == id) {
            return index;
        }
        self.flush_streaming_thinking();
        let previous = self.promote_last_reasoning_summary().filter(|previous| {
            !self
                .summary_parts
                .iter()
                .any(|part| part.draft.is_some() && part.block_id == Some(previous.id))
        });
        let index = self.summary_parts.len();
        self.summary_parts.push(SummaryPart {
            id,
            block_id: previous.as_ref().map(|previous| previous.id),
            after: self.records().history().last_transcript_block_id(),
            draft: Some(SummaryDraft {
                previous,
                ..Default::default()
            }),
        });
        index
    }

    pub(super) fn append_summary_delta(
        &mut self,
        id: String,
        title: Option<String>,
        delta: String,
    ) {
        if delta.is_empty() {
            return;
        }
        let index = self.start_summary_part(id);
        let mut parts = std::mem::take(&mut self.summary_parts);
        if let Some(draft) = parts[index].draft.as_mut() {
            if title.is_some() {
                draft.title = title;
            }
            draft.text.push_str(&delta);
            draft.streaming = true;
            self.render_summary_draft(
                &mut parts,
                index,
                smelt_kernel::ReasoningSummaryPhase::Streaming,
            );
        }
        self.summary_parts = parts;
    }

    fn render_summary_draft(
        &mut self,
        parts: &mut [SummaryPart],
        index: usize,
        phase: smelt_kernel::ReasoningSummaryPhase,
    ) {
        let Some(draft) = parts[index].draft.as_ref() else {
            return;
        };
        let (mut title, body) = smelt_kernel::normalize_reasoning_summary(&draft.text, phase);
        if phase == smelt_kernel::ReasoningSummaryPhase::Streaming {
            title = title.or_else(|| draft.title.clone());
        }
        self.render_summary(parts, index, title, &body);
        if let Some(id) = parts[index].block_id {
            let streaming = phase == smelt_kernel::ReasoningSummaryPhase::Streaming;
            self.edit(|records| records.history_mut().set_streaming(id, streaming));
        }
    }

    fn render_summary(
        &mut self,
        parts: &mut [SummaryPart],
        index: usize,
        title: Option<String>,
        body: &str,
    ) {
        let part = &parts[index];
        if part.block_id.is_none() && title.is_none() && body.is_empty() {
            return;
        }
        let previous = part
            .draft
            .as_ref()
            .and_then(|draft| draft.previous.as_ref());
        let block = reasoning_summary_block(previous, title, body);
        if let Some(id) = part.block_id {
            self.rewrite_block(id, block);
        } else {
            let predecessor = parts[..index].iter().rev().find_map(|part| part.block_id);
            let history = self.records().history();
            let anchor = match (predecessor, part.after) {
                (Some(predecessor), Some(after)) if history.is_before(predecessor, after) => {
                    Some(after)
                }
                (Some(predecessor), _) => Some(predecessor),
                (None, after) => after,
            };
            let before = anchor.and_then(|anchor| history.block_after(anchor));
            let added = self.edit(|records| match before {
                Some(before) => records.transcript.insert_before(before, block),
                None => records.transcript.push(block),
            });
            if let Some(id) = added {
                parts[index].block_id = Some(id);
                self.response_draft_blocks.push(id);
            }
        }
    }

    pub(super) fn finish_summary_part(
        &mut self,
        id: &str,
        title: Option<&str>,
        content: &str,
    ) -> bool {
        let Some(index) = self.summary_parts.iter().position(|part| part.id == id) else {
            return false;
        };
        let mut parts = std::mem::take(&mut self.summary_parts);
        if parts[index].draft.is_some() {
            self.render_summary(&mut parts, index, title.map(str::to_string), content);
            if let Some(id) = parts[index].block_id {
                let streaming = false;
                self.edit(|records| records.history_mut().set_streaming(id, streaming));
            }
            parts[index].draft = None;
        }
        self.summary_parts = parts;
        true
    }

    /// Render the summary parts that received deltas as finished, before a
    /// block that follows them in the transcript. A part stays open for its
    /// own finish event.
    pub(super) fn finish_summary_parts(&mut self) {
        let mut parts = std::mem::take(&mut self.summary_parts);
        for index in 0..parts.len() {
            let Some(draft) = parts[index].draft.as_mut() else {
                continue;
            };
            if std::mem::take(&mut draft.streaming) {
                self.render_summary_draft(
                    &mut parts,
                    index,
                    smelt_kernel::ReasoningSummaryPhase::Finished,
                );
            }
        }
        self.summary_parts = parts;
    }

    pub(super) fn append_stream_delta(&mut self, kind: StreamKind, delta: String) {
        if delta.is_empty() {
            return;
        }
        if kind == StreamKind::Text {
            self.finish_summary_parts();
        }
        let first = self.response_draft_boundary();
        self.stream(|parser, history| match kind {
            StreamKind::Text => parser.append_streaming_text(history, &delta),
            StreamKind::Thinking => parser.append_streaming_thinking(history, &delta),
        });
        self.track_response_draft_from(first);
    }

    pub fn flush_streaming_thinking(&mut self) {
        if self.parser.has_active_thinking() {
            self.finish_summary_parts();
        }
        self.stream(StreamParser::flush_streaming_thinking);
    }

    pub fn flush_streaming_text(&mut self) {
        self.finish_summary_parts();
        self.stream(StreamParser::flush_streaming_text);
    }

    pub fn sync_active_tool_elapsed(&mut self, now: std::time::Instant) {
        self.stream(|parser, history| parser.sync_active_tool_elapsed(history, now));
    }

    pub fn start_tool(
        &mut self,
        start: smelt_transcript::content::stream_parser::ToolStart,
        now: std::time::Instant,
    ) {
        self.finish_summary_parts();
        self.stream(|parser, history| parser.start_tool(history, start, now));
    }

    pub(super) fn append_tool_output_line(
        &mut self,
        invocation_id: protocol::InvocationId,
        line: String,
    ) {
        self.stream(|parser, history| {
            parser.append_active_output_line(history, invocation_id, line)
        });
    }

    pub(crate) fn set_tool_status(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: smelt_transcript::transcript_model::ToolStatus,
        now: std::time::Instant,
    ) {
        self.stream(|parser, history| {
            parser.set_active_status(history, invocation_id, status, now)
        });
    }

    /// Shows each running tool call `in_background` names there, and the
    /// rest as waited for.
    pub(crate) fn set_tools_in_background(
        &mut self,
        in_background: impl Fn(&str) -> bool,
        now: std::time::Instant,
    ) {
        let mut running = self
            .parser
            .active_call_ids(self.open.document().records().history())
            .peekable();
        if running.peek().is_none() {
            return;
        }
        drop(running);
        self.stream(|parser, history| parser.set_active_in_background(history, in_background, now));
    }

    pub(crate) fn set_tool_user_message(
        &mut self,
        invocation_id: protocol::InvocationId,
        message: String,
    ) {
        self.stream(|parser, history| {
            parser.set_active_user_message(history, invocation_id, message)
        });
    }

    pub fn finish_tool(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: smelt_transcript::transcript_model::ToolStatus,
        output: Option<smelt_transcript::transcript_model::ToolOutputRef>,
        engine_elapsed: Option<std::time::Duration>,
        now: std::time::Instant,
    ) {
        self.stream(|parser, history| {
            parser.finish_tool(history, invocation_id, status, output, engine_elapsed, now)
        });
    }

    pub(crate) fn finalize_tools(&mut self) {
        self.stream(StreamParser::finalize_active_tools);
    }

    pub fn promote_tool_draft(
        &mut self,
        stream_id: Option<String>,
        start: smelt_transcript::content::stream_parser::ToolStart,
        now: std::time::Instant,
    ) -> bool {
        self.finish_summary_parts();
        self.stream(|parser, history| {
            parser.promote_tool_draft(history, stream_id.as_deref(), start, now)
        })
    }

    /// Marks where the blocks of the next response change begin: every
    /// block created after it belongs to the response draft.
    pub(crate) fn response_draft_boundary(&self) -> BlockId {
        self.records().history().next_block_id()
    }

    pub(crate) fn track_response_draft_from(&mut self, first: BlockId) {
        let history = self.open.document().records().history();
        self.response_draft_blocks
            .extend(history.blocks_created_since(first));
    }

    pub(crate) fn accept_response_draft(&mut self) {
        self.flush_streaming_text();
        self.summary_parts.clear();
        self.response_draft_blocks.clear();
    }

    pub(crate) fn reject_response_draft(&mut self) {
        self.summary_parts.clear();
        self.parser.clear_response_output();
        for id in std::mem::take(&mut self.response_draft_blocks)
            .into_iter()
            .rev()
        {
            self.remove_transcript_block(id);
        }
    }

    pub(crate) fn clear_stream_tool_drafts(&mut self) {
        self.stream(StreamParser::clear_tool_drafts);
    }

    pub fn start_tool_draft(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        native: bool,
    ) -> BlockId {
        self.finish_summary_parts();
        self.stream(|parser, history| {
            parser.start_tool_draft(history, stream_id, call_id, name, native)
        })
        .block_id
    }

    pub fn append_tool_draft(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
    ) {
        if delta.is_empty() {
            return;
        }
        let first = self.response_draft_boundary();
        let change = self.stream(|parser, history| {
            parser.append_tool_draft(history, stream_id, call_id, name, delta)
        });
        if self.response_draft_boundary() > first {
            self.finish_summary_parts();
        }
        self.track_response_draft_from(first);
        if change.presentation_changed && !self.outgrown_drafts.contains(&change.block_id) {
            self.outgrown_drafts.push(change.block_id);
        }
    }

    /// The drafts that have to be described again.
    pub(super) fn take_outgrown_drafts(&mut self) -> Vec<BlockId> {
        std::mem::take(&mut self.outgrown_drafts)
    }

    pub fn finish_tool_draft(
        &mut self,
        stream_id: String,
        call_id: String,
        name: String,
        arguments: String,
    ) -> BlockId {
        self.stream(|parser, history| {
            parser.finish_tool_draft(history, stream_id, call_id, name, arguments)
        })
        .block_id
    }

    pub(super) fn describe_tool_draft(
        &mut self,
        block_id: BlockId,
        summary: protocol::StyledLines,
        error: Option<String>,
    ) {
        self.stream(|_, history| history.describe_tool_draft(block_id, summary, error));
    }

    pub fn start_exec(&mut self, command: String) {
        self.finish_summary_parts();
        self.stream(|parser, history| parser.start_exec(history, command));
    }

    pub fn append_exec_output(&mut self, chunk: String) {
        self.stream(|parser, history| parser.append_exec_output(history, chunk));
    }

    pub fn finish_exec(&mut self, final_output: Option<String>) {
        self.stream(|parser, history| parser.finish_exec(history, final_output));
    }

    pub fn begin_turn(&mut self) {
        self.summary_parts.clear();
        self.response_draft_blocks.clear();
        self.parser.begin_turn();
    }

    pub fn active(&self) -> Option<&TurnState> {
        self.active_turn.as_ref()
    }

    pub fn set_active(&mut self, turn: Option<TurnState>) {
        self.turns
            .set_active(turn.as_ref().map(|turn| turn.turn_id));
        self.active_turn = turn;
        self.drop_pending_tools(Origin::Turn);
    }

    /// Notes that the agent answered in turn `id`, unless that ended meanwhile.
    pub(super) fn turn_answered(&mut self, id: Option<u64>) {
        let turn = self.active_turn.as_mut();
        if let Some(turn) = turn.filter(|turn| Some(turn.turn_id) == id) {
            turn.assistant_output_started = true;
        }
    }

    pub(crate) fn queue_history_append(
        &mut self,
        append: protocol::HistoryAppend,
    ) -> Result<(), String> {
        self.pending.queue(self.open.document(), append)
    }

    pub(crate) fn begin_prepared_turn(&mut self) {
        self.turns.prepare();
        self.command = CommandScope::default();
    }

    pub fn pending_tools(&self) -> &[PendingTool] {
        &self.pending_tools
    }

    pub(super) fn add_pending_tool(&mut self, tool: PendingTool) {
        self.pending_tools.push(tool);
    }

    pub(super) fn take_pending_tool(&mut self, id: protocol::InvocationId) -> Option<PendingTool> {
        let mut tools = self.pending_tools.iter();
        let index = tools.position(|tool| tool.invocation_id == id)?;
        Some(self.pending_tools.remove(index))
    }

    pub(super) fn drop_pending_tools(&mut self, origin: Origin) {
        self.pending_tools.retain(|tool| tool.origin != origin);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn record_context_tokens(&mut self, tokens: u32, identity: ContextTokenIdentity) {
        let history_len = self.history_len();
        self.session_mut()
            .record_context_tokens(tokens, history_len, identity);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn set_context_token_baseline(&mut self, tokens: Option<u32>) {
        let history_len = self.history_len();
        let session = self.session_mut();
        session.context_tokens = tokens;
        session.context_tokens_history_len = tokens.map(|_| history_len);
        if tokens.is_none() {
            session.display_context_tokens = None;
            session.display_context_token_identity = None;
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn replace_history(&mut self, history: Vec<protocol::HistoryItem>) {
        let store = self.open.store_address();
        self.document_mut()
            .set_history_for_test(smelt_session::history::SessionHistory::new(history, store));
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn reset_context_accounting(&mut self) {
        let session = self.session_mut();
        session.context_tokens = None;
        session.context_tokens_history_len = None;
        session.context_token_identity = None;
        session.display_context_tokens = None;
        session.display_context_token_identity = None;
        session.checkpoint = None;
        session.context_snapshots.clear();
        session.turn_metas.clear();
    }

    /// Shows the deliveries that wait to join history after the transcript,
    /// in the order they will join it: staged notes first, then the notes the
    /// native session holds, which come in that order already.
    pub(crate) fn sync_pending_transcript(&mut self) {
        let revision = self.pending.revision();
        if self.shown_pending == Some((revision, self.shown_pending_count())) {
            return;
        }
        let staged = self
            .pending
            .appends()
            .iter()
            .filter_map(|append| append.item.as_note());
        let blocks: Vec<_> = protocol::in_arrival_runs(staged.collect(), |note| Some(*note))
            .into_iter()
            .chain(self.pending.held())
            .filter_map(smelt_core::history_blocks::delivery_block)
            .collect();
        self.edit(|records| records.transcript.set_pending(blocks));
        self.shown_pending = Some((revision, self.shown_pending_count()));
    }

    fn shown_pending_count(&self) -> usize {
        self.records().history().pending_ids().len()
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn streaming_state(&self) -> (bool, bool, bool) {
        (
            self.parser.has_active_text(),
            self.parser.has_active_thinking(),
            self.parser.has_active_exec(),
        )
    }

    pub fn set_active_tools_paused(&mut self, paused: bool, now: std::time::Instant) {
        self.parser.set_active_tools_paused(
            self.open.document_mut().records_mut().history_mut(),
            paused,
            now,
        );
    }

    pub(crate) fn clear_stream_parser(&mut self) {
        self.summary_parts.clear();
        self.response_draft_blocks.clear();
        self.parser.clear();
    }

    pub(crate) fn clear_stream_tools(&mut self) {
        self.parser.clear_tools();
    }

    pub(crate) fn clear_token_baseline(&mut self, identity: ContextTokenIdentity) {
        self.document_mut()
            .apply_usage(UsageMutation::ClearTokenBaselineIfMismatched { identity });
    }

    pub(crate) fn tool_draft_state(&self, call_id: &str) -> (Option<String>, bool) {
        let Some(block_id) = self
            .parser
            .tool_draft_block_for_call(self.records().history(), call_id)
        else {
            return (None, false);
        };
        let Some(smelt_transcript::transcript_model::Block::ToolDraft(draft)) =
            self.records().history().block(block_id)
        else {
            return (None, false);
        };
        (Some(draft.stream_id.clone()), draft.finished)
    }

    pub fn open(&self) -> &OpenSession<SessionTranscript> {
        &self.open
    }

    pub fn open_mut(&mut self) -> &mut OpenSession<SessionTranscript> {
        &mut self.open
    }

    pub fn history_len(&self) -> usize {
        self.document().history_len()
    }

    /// Whether anything happened in the session that is worth resuming.
    pub(crate) fn has_resume_hint_messages(&self) -> bool {
        let document = self.document();
        document.is_stored()
            || document.history_len() > 0
            || !document.records().history().is_empty()
    }

    pub fn mark_read_only(&mut self, reason: String) {
        self.ownership_recovery.cancel();
        self.open.mark_read_only(reason);
    }

    pub(super) fn wait_for_ownership(
        &mut self,
        events: tokio::sync::mpsc::UnboundedSender<super::Event>,
    ) -> Result<(), String> {
        self.ownership_recovery.request(
            self.open.sessions().clone(),
            self.id().to_owned(),
            events,
        )?;
        self.open.wait_for_ownership();
        Ok(())
    }

    pub(super) fn take_ownership_recovery(
        &mut self,
    ) -> Option<Result<super::session_load::RecoveredSession, String>> {
        if !self.open.ownership_wait_settled() {
            return None;
        }
        self.ownership_recovery.take_result()
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn take_ownership_observer(
        &mut self,
    ) -> std::sync::mpsc::Receiver<super::session_load::OwnershipRecoveryEvent> {
        self.ownership_recovery.take_observer()
    }

    pub(crate) fn install_loaded_session(
        &mut self,
        loaded: smelt_session::Session,
    ) -> Option<String> {
        self.ownership_recovery.cancel();
        self.open.install_loaded(loaded);
        self.kept_queue = None;
        self.submissions = Submissions::default();
        self.turns.invalidate_callbacks();
        self.turns.restore(self.open.session().last_turn_id);
        self.request_hooks = RequestHooks::default();
        self.pending.take();
        self.pending.set_held(Vec::new());
        self.command = CommandScope::default();
        self.session().cwd.clone()
    }

    /// Captures the changes since the last save and hands them to the writer.
    pub fn save(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<smelt_session::SaveStatus, String> {
        self.open.save(metadata)
    }

    /// Clears a save failure, and saves again.
    pub(crate) fn retry_blocked_persistence(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<smelt_session::SaveStatus, String> {
        if !self.open.automatic_save_blocked() {
            return Ok(smelt_session::SaveStatus::Unchanged);
        }
        self.open.retry_blocked_save(metadata)
    }
}
