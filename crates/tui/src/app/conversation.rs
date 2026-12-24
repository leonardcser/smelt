use std::sync::Arc;

use smelt_buffer::attachment::Attachment;
use smelt_session::document::{
    HistoryMutation, MetadataMutation, TurnStateMutation, UsageMutation,
};
use smelt_session::{ContextTokenIdentity, OpenSession, RuntimeSessionMetadata, SessionDocument};
use smelt_transcript::transcript_model::BlockId;
use smelt_view::picture::Image;

use super::stream_reveal::{Baseline, StreamReveal};
use super::transcript::TranscriptDocument;
use super::transcript_mutation::{StreamMutation, TranscriptChange, TranscriptMutation};

use super::{
    agent::CommandScope, transcript::ResumePreviewCache, CommittedTranscriptView, TurnState,
};

/// Which channel of the response a delta streams into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Text,
    Thinking,
}

/// A stream whose newest glyphs the transcript reveal paces.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RevealKey {
    /// The response's text and raw thinking.
    Response,
    /// A reasoning summary part, by id.
    Summary(String),
    /// A tool call's streamed arguments, by stream id.
    ToolDraft(String),
    Compaction,
}

/// A reasoning summary part still receiving deltas.
#[derive(Default)]
struct SummaryDraft {
    text: String,
    /// Deltas arrived since the part was last rendered as finished.
    streaming: bool,
    title: Option<String>,
    previous: Option<super::transcript::ReasoningSummarySnapshot>,
}

struct SummaryPart {
    id: String,
    block_id: Option<smelt_transcript::transcript_model::BlockId>,
    after: Option<smelt_transcript::transcript_model::BlockId>,
    draft: Option<SummaryDraft>,
}

/// Owns canonical conversation state and the runtime machinery that keeps its
/// session, transcript, turn, and durable store projections aligned.
pub(crate) struct ConversationRuntime {
    pub(crate) runtime:
        smelt_harness::session_host::SessionRuntime<TranscriptDocument, super::QueuedInput>,
    committed_transcript_view: Option<CommittedTranscriptView>,
    parser: smelt_transcript::content::stream_parser::StreamParser,
    /// Paces the newest glyphs of streamed transcript blocks on screen.
    reveal: StreamReveal<RevealKey>,
    /// The channel the response streamed into last, while its reveal runs.
    streaming_kind: Option<StreamKind>,
    // Keep completed slots until response acceptance so delayed parts retain their position.
    summary_parts: Vec<SummaryPart>,
    compaction_source: String,
    response_draft_blocks: Vec<smelt_transcript::transcript_model::BlockId>,
    /// The pending revision and pending block count the transcript showed when
    /// it last took the pending deliveries.
    shown_pending: Option<(u64, usize)>,
    /// Earliest canonical suffix whose transcript projection must be rebuilt
    /// after live stream-parser blocks finish.
    pending_transcript_history_rebuild_from: Option<usize>,
    pub(super) resume_previews: ResumePreviewCache,
    /// The program a resume command runs, resolved at startup: an in-place
    /// upgrade later renames the running binary.
    resume_program: String,
    /// Another process runs and saves the session.
    elsewhere: bool,
    /// The machine of that process, if not this one.
    host: Option<String>,
    /// The running turn, unless a dispatch borrowed it; `runtime.turns` keeps
    /// its id.
    active_turn: Option<TurnState>,
    pub(crate) command: CommandScope,
    /// The mode the running turn was last given.
    pub(super) applied_mode: protocol::AgentMode,
    pub(super) applied_reasoning_effort: protocol::ReasoningEffort,
    pub(super) submissions: super::agent::TurnSubmissions,
    ownership_recovery: super::session_load::OwnershipRecovery,
}

impl ConversationRuntime {
    pub(crate) fn new(
        open: OpenSession<TranscriptDocument>,
        resume_previews: ResumePreviewCache,
        applied_mode: protocol::AgentMode,
        applied_reasoning_effort: protocol::ReasoningEffort,
    ) -> Self {
        Self {
            runtime: smelt_harness::session_host::SessionRuntime::new(open),
            committed_transcript_view: None,
            parser: smelt_transcript::content::stream_parser::StreamParser::new(),
            reveal: StreamReveal::default(),
            streaming_kind: None,
            summary_parts: Default::default(),
            compaction_source: String::new(),
            response_draft_blocks: Vec::new(),
            shown_pending: None,
            pending_transcript_history_rebuild_from: None,
            resume_previews,
            resume_program: resume_program(),
            elsewhere: false,
            host: None,
            active_turn: None,
            command: CommandScope::default(),
            applied_mode,
            applied_reasoning_effort,
            submissions: Default::default(),
            ownership_recovery: Default::default(),
        }
    }

    /// Shows the session of `client`, which another process runs. The rest of
    /// what it is arrives with its first update.
    pub(super) fn show_elsewhere(&mut self, client: &smelt_control::Client) {
        self.elsewhere = true;
        self.host = client.host().name();
        self.session_mut().id = client.session().to_owned();
    }

    /// Whether the session is saved, here or elsewhere.
    fn can_reopen(&self) -> bool {
        self.elsewhere || !self.runtime.open.is_ephemeral()
    }

    pub(crate) fn session(&self) -> &smelt_session::Session {
        self.runtime.open.session()
    }

    pub(crate) fn document(&self) -> &SessionDocument<TranscriptDocument> {
        self.runtime.open.document()
    }

    pub(crate) fn document_mut(&mut self) -> &mut SessionDocument<TranscriptDocument> {
        self.runtime.open.document_mut()
    }

    /// The session, for changes that need no saving.
    fn session_mut(&mut self) -> &mut smelt_session::Session {
        self.runtime.open.document_mut().session_mut()
    }

    /// Takes over what another process says about the session shown here.
    pub(super) fn show_session(&mut self, copy: impl FnOnce(&mut smelt_session::Session)) {
        copy(self.session_mut());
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

    pub(crate) fn transcript(&self) -> &TranscriptDocument {
        self.runtime.open.document().records()
    }

    /// The transcript, for laying it out, folding it and loading its windows.
    /// Its blocks change through the methods of this type, which record what
    /// the next save must write.
    pub(crate) fn transcript_mut(&mut self) -> &mut TranscriptDocument {
        self.runtime.open.document_mut().records_mut()
    }

    /// Records that the background work of call `id` ended.
    pub(crate) fn end_background_job(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        outcome: protocol::BackgroundOutcome,
        ended_at_ms: Option<u64>,
    ) {
        self.apply_transcript_mutation(TranscriptMutation::EndBackgroundJob {
            id,
            outcome,
            ended_at_ms,
        });
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn active_tool_block_id(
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
        self.transcript()
            .history()
            .tool_state(block_id)?
            .output
            .as_ref()
            .map(|output| output.content.clone())
    }

    pub(crate) fn promote_last_reasoning_summary(
        &mut self,
    ) -> Option<super::transcript::ReasoningSummarySnapshot> {
        let id = self.transcript().history().last_transcript_block_id()?;
        if !self.response_draft_blocks.contains(&id) {
            return None;
        }
        self.transcript_mut().promote_last_reasoning_summary()
    }

    /// The image tool block `id` shows or read, at its best resolution and
    /// named after its file.
    pub(crate) fn transcript_tool_image(&self, id: BlockId) -> Option<Image> {
        let history = self.transcript().history();
        let output = history.tool_state(id)?.output.as_deref()?;
        let content = output
            .content_field("original")
            .or_else(|| output.content_field("image"))?
            .clone();
        let args = match history.block(id)? {
            smelt_transcript::transcript_model::Block::ToolCall { args, .. } => {
                args.get("file_path")
            }
            _ => None,
        };
        let path = output
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("path"))
            .or(args)
            .and_then(|path| path.as_str())
            .unwrap_or_default();
        Some(Image::snapshot(
            protocol::image::image_label_from_path(path),
            content,
        ))
    }

    /// The image behind label `label` of user message block `id`.
    pub(crate) fn transcript_message_image(&self, id: BlockId, label: usize) -> Option<Image> {
        let history = self.transcript().history();
        let (name, image) = history.block(id)?.labelled_image(label)?;
        let Some(smelt_core::BlockOrigin::History(item)) = history.block_origin(id) else {
            return None;
        };
        let items = self.document().history_range(item..item + 1).ok()?;
        let protocol::HistoryItem::User { content, .. } = items.first()? else {
            return None;
        };
        let (_, data_url) = content.images().nth(image)?;
        Some(Image::attachment(Attachment::image(
            name.to_owned(),
            data_url.to_owned(),
        )))
    }

    pub(crate) fn with_transcript_display_document<R>(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        width: u16,
        theme: &crate::smelt_edit::Theme,
        f: impl FnOnce(&mut dyn crate::smelt_edit::DisplayDocument) -> R,
    ) -> R {
        let mut document = super::transcript::TranscriptDisplayDocument::new(
            self.transcript_mut(),
            lua,
            width,
            theme,
        );
        f(&mut document)
    }

    pub(crate) fn install_loaded_store_session(
        &mut self,
        transcript: super::transcript::LoadedTranscript,
        history: smelt_session::history::SessionHistory,
        store_head: smelt_store::StoreHead,
    ) {
        let document = self.document_mut();
        document.records_mut().replace_loaded_transcript(transcript);
        document.install_stored_history(history, store_head);
        self.bind_transcript_store();
    }

    pub(super) fn finish_loading(&mut self) {
        self.document_mut().finish_loading();
    }

    pub(crate) fn install_rewind_prefix(
        &mut self,
        transcript: super::transcript::LoadedTranscript,
    ) {
        self.document_mut()
            .records_mut()
            .install_rewind_prefix(transcript);
        self.bind_transcript_store();
        self.clear_stream_tools();
    }

    /// Points the transcript at the current session's store, wherever its
    /// blocks came from, so durable records outside the window can leave
    /// memory. Where the history lives does not change.
    fn bind_transcript_store(&mut self) {
        let store = self.runtime.open.store_address();
        self.document_mut().records_mut().set_store_address(store);
    }

    fn apply_transcript_mutation(&mut self, mutation: TranscriptMutation) -> TranscriptChange {
        super::transcript_mutation::apply_transcript(self.document_mut(), mutation)
    }

    fn apply_stream_mutation(&mut self, mutation: StreamMutation) -> TranscriptChange {
        super::transcript_mutation::apply_stream(
            &mut self.parser,
            self.runtime.open.document_mut(),
            mutation,
        )
    }

    pub(crate) fn append_history_item(&mut self, item: protocol::HistoryItem) -> usize {
        self.document_mut()
            .apply_history(HistoryMutation::AppendItem { item })
            .history_idx
            .expect("history append returns its canonical index")
    }

    pub(crate) fn commit_request_history_item(
        &mut self,
        item: protocol::HistoryItem,
        block: Option<smelt_transcript::transcript_model::Block>,
    ) -> usize {
        super::transcript_mutation::commit_request_item(self.document_mut(), item, block)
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
    pub(crate) fn rewind_history(
        &mut self,
        index: usize,
        keep_checkpoint_at_boundary: bool,
        identity: ContextTokenIdentity,
    ) -> Result<Option<protocol::TurnMeta>, String> {
        let count = self.document().history().user_turn_count_before(index)?;
        Ok(self.rewind_history_with_count(index, count, keep_checkpoint_at_boundary, identity))
    }

    pub(crate) fn rewind_history_with_count(
        &mut self,
        index: usize,
        user_turn_count: usize,
        keep_checkpoint_at_boundary: bool,
        identity: ContextTokenIdentity,
    ) -> Option<protocol::TurnMeta> {
        self.runtime.rewind(
            index,
            user_turn_count,
            keep_checkpoint_at_boundary,
            identity,
        )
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

    pub(crate) fn set_title(&mut self, title: String, slug: String, snapshot_history_len: usize) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetTitle {
                title,
                slug,
                snapshot_history_len,
            });
    }

    pub(crate) fn restore_metadata_after_rewind(&mut self, history_len: usize) {
        self.document_mut()
            .apply_metadata(MetadataMutation::RestoreAfterRewind { history_len });
    }

    pub(crate) fn set_fast_mode(&mut self, enabled: bool) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetFastMode { enabled });
    }

    pub(crate) fn set_cwd(&mut self, cwd: String) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetCwd { cwd });
    }

    pub(crate) fn set_projects(&mut self, projects: Vec<String>) {
        self.document_mut()
            .apply_metadata(MetadataMutation::SetProjects { projects });
    }

    pub(crate) fn set_checkpoint(&mut self, checkpoint: Option<smelt_session::ContextCheckpoint>) {
        self.document_mut()
            .apply_turn_state(TurnStateMutation::SetCheckpoint { checkpoint });
    }

    pub(super) fn append_accepted_block(
        &mut self,
        block: smelt_transcript::transcript_model::Block,
    ) -> smelt_transcript::transcript_model::BlockId {
        self.apply_transcript_mutation(TranscriptMutation::AppendAccepted { block })
            .block_id
            .expect("accepted user block")
    }

    pub(super) fn promote_accepted_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        history_index: usize,
    ) -> bool {
        self.apply_transcript_mutation(TranscriptMutation::PromoteAccepted { id, history_index })
            .applied
    }

    pub(super) fn remove_accepted_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
    ) {
        self.apply_transcript_mutation(TranscriptMutation::RemoveAccepted { id });
    }

    pub(super) fn remove_submitted_user_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        history_index: usize,
    ) {
        self.apply_transcript_mutation(TranscriptMutation::RemoveSubmittedUser {
            id,
            history_index,
        });
    }

    pub(crate) fn append_block(
        &mut self,
        block: smelt_transcript::transcript_model::Block,
    ) -> bool {
        self.finish_stream_reveal();
        self.apply_transcript_mutation(TranscriptMutation::AppendBlock { block })
            .applied
    }

    /// Inserts a checkpoint marker as transcript record `record`.
    pub(crate) fn insert_checkpoint_marker(
        &mut self,
        record: usize,
        history_index: usize,
        block: smelt_transcript::transcript_model::Block,
    ) {
        self.apply_transcript_mutation(TranscriptMutation::InsertCheckpointMarker {
            record,
            history_index,
            block,
        });
    }

    pub(crate) fn remove_transcript_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
    ) -> bool {
        self.apply_transcript_mutation(TranscriptMutation::RemoveBlock { id })
            .applied
    }

    pub(crate) fn pending_transcript_history_rebuild_from(&self) -> Option<usize> {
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

    pub(crate) fn has_live_transcript_blocks(&self) -> bool {
        self.parser.has_live_transcript_blocks()
    }

    pub(crate) fn replace_transcript_from_history(
        &mut self,
        transcript: smelt_transcript::content::transcript::Transcript,
    ) {
        self.apply_transcript_mutation(TranscriptMutation::ReplaceFromHistory {
            transcript: Box::new(transcript),
        });
        self.clear_pending_transcript_history_rebuild();
    }

    pub(crate) fn truncate_transcript_records(&mut self, len: usize) {
        self.apply_transcript_mutation(TranscriptMutation::TruncateRecords { len });
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.runtime.pending.take();
        self.clear_pending_transcript_history_rebuild();
        self.apply_transcript_mutation(TranscriptMutation::Clear);
        self.clear_stream_parser();
    }

    pub(crate) fn update_compaction_preview(
        &mut self,
        summary: String,
        arrived_at: std::time::Instant,
    ) -> Option<smelt_transcript::transcript_model::BlockId> {
        if summary == self.compaction_source {
            if let Some(id) = self.transcript().compaction_preview_id() {
                return Some(id);
            }
        }
        if !summary.starts_with(&self.compaction_source) {
            self.reveal.finish(&RevealKey::Compaction);
        }
        self.compaction_source.clone_from(&summary);
        let existed = self.transcript().compaction_preview_id();
        let id = self
            .apply_transcript_mutation(TranscriptMutation::UpdateCompactionPreview { summary })
            .block_id?;
        // A new preview's header shows at once; the summary types in below it.
        let baseline = if existed == Some(id) {
            Baseline::Current
        } else {
            Baseline::Header
        };
        self.reveal.track(RevealKey::Compaction, id.get(), baseline);
        self.reveal.arrive(&RevealKey::Compaction, arrived_at);
        Some(id)
    }

    pub(crate) fn clear_compaction_preview(&mut self) {
        self.reveal.finish(&RevealKey::Compaction);
        self.compaction_source.clear();
        self.apply_transcript_mutation(TranscriptMutation::ClearCompactionPreview);
    }

    pub(crate) fn rewrite_block(
        &mut self,
        id: smelt_transcript::transcript_model::BlockId,
        block: smelt_transcript::transcript_model::Block,
    ) -> bool {
        self.apply_transcript_mutation(TranscriptMutation::RewriteBlock { id, block })
            .applied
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
        if let Some(previous) = &previous {
            self.reveal.track(
                RevealKey::Summary(id.clone()),
                previous.id.get(),
                Baseline::Current,
            );
        }
        self.summary_parts.push(SummaryPart {
            id,
            block_id: previous.as_ref().map(|previous| previous.id),
            after: self.transcript().history().last_transcript_block_id(),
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
        arrived_at: std::time::Instant,
    ) {
        if delta.is_empty() {
            return;
        }
        let key = RevealKey::Summary(id.clone());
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
        self.reveal.arrive(&key, arrived_at);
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
        let block = super::transcript::reasoning_summary_block(previous, title, body);
        if let Some(id) = part.block_id {
            self.rewrite_block(id, block);
        } else {
            let predecessor = parts[..index].iter().rev().find_map(|part| part.block_id);
            let history = self.transcript().history();
            let anchor = match (predecessor, part.after) {
                (Some(predecessor), Some(after)) if history.is_before(predecessor, after) => {
                    Some(after)
                }
                (Some(predecessor), _) => Some(predecessor),
                (None, after) => after,
            };
            let mutation = match anchor.and_then(|anchor| history.block_after(anchor)) {
                Some(before) => TranscriptMutation::InsertBlockBefore { before, block },
                None => TranscriptMutation::AppendBlock { block },
            };
            if let Some(id) = self.apply_transcript_mutation(mutation).block_id {
                parts[index].block_id = Some(id);
                self.response_draft_blocks.push(id);
                if parts[index].draft.is_some() {
                    self.reveal.track(
                        RevealKey::Summary(parts[index].id.clone()),
                        id.get(),
                        Baseline::Empty,
                    );
                }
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
            parts[index].draft = None;
            self.reveal
                .finish(&RevealKey::Summary(parts[index].id.clone()));
        }
        self.summary_parts = parts;
        true
    }

    /// Render the summary parts that received deltas as finished, before a
    /// block that follows them in the transcript. A part stays open for its
    /// own finish event.
    fn finish_summary_parts(&mut self) {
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
        self.reveal
            .finish_where(|key| matches!(key, RevealKey::Summary(_)));
    }

    pub(super) fn append_stream_delta(
        &mut self,
        kind: StreamKind,
        delta: String,
        arrived_at: std::time::Instant,
    ) {
        use super::transcript_mutation::StreamMutation;

        if delta.is_empty() {
            return;
        }
        if kind == StreamKind::Text {
            self.finish_summary_parts();
        }
        if self.streaming_kind.is_some_and(|active| active != kind) {
            self.reveal.finish(&RevealKey::Response);
        }
        self.streaming_kind = Some(kind);
        let first = self.response_draft_boundary();
        self.apply_stream_mutation(match kind {
            StreamKind::Text => StreamMutation::AppendText { delta },
            StreamKind::Thinking => StreamMutation::AppendThinking { delta },
        });
        for id in self
            .runtime
            .open
            .document()
            .records()
            .history()
            .blocks_created_since(first)
        {
            self.reveal
                .track(RevealKey::Response, id.get(), Baseline::Empty);
        }
        self.reveal.arrive(&RevealKey::Response, arrived_at);
        self.track_response_draft_from(first);
    }

    /// Show everything the response and its summaries streamed so far, before
    /// a block that follows them in the transcript.
    pub(super) fn finish_stream_reveal(&mut self) {
        self.reveal.finish(&RevealKey::Response);
        self.streaming_kind = None;
        self.finish_summary_parts();
    }

    pub(crate) fn reveal_mut(&mut self) -> &mut StreamReveal<RevealKey> {
        &mut self.reveal
    }

    pub(crate) fn flush_streaming_thinking(&mut self) {
        if self.streaming_kind == Some(StreamKind::Thinking) {
            self.finish_stream_reveal();
        }
        self.apply_stream_mutation(StreamMutation::FlushThinking);
    }

    pub(crate) fn flush_streaming_text(&mut self) {
        self.finish_stream_reveal();
        self.finish_tool_draft_reveals();
        self.apply_stream_mutation(StreamMutation::FlushText);
    }

    pub(crate) fn sync_active_tool_elapsed(&mut self, now: std::time::Instant) {
        self.apply_stream_mutation(StreamMutation::SyncActiveToolElapsed { now });
    }

    pub(crate) fn start_tool(
        &mut self,
        start: smelt_transcript::content::stream_parser::ToolStart,
        now: std::time::Instant,
    ) {
        self.finish_stream_reveal();
        self.apply_stream_mutation(StreamMutation::StartTool { start, now });
    }

    pub(super) fn append_tool_output_line(
        &mut self,
        invocation_id: protocol::InvocationId,
        line: String,
    ) -> Option<super::transcript_work::PendingToolOutputAppend> {
        let block_id = self.parser.active_tool_block_id(invocation_id)?;
        if line.len() <= super::transcript_work::STREAM_CONTENT_SLICE_BYTES {
            self.apply_stream_mutation(StreamMutation::AppendToolOutput {
                invocation_id,
                line,
            });
            return None;
        }

        let source = Arc::new(line);
        let end = super::transcript_work::stream_content_slice_end(
            &source,
            0,
            super::transcript_work::STREAM_CONTENT_SLICE_BYTES,
        );
        self.append_tool_output_slice(
            block_id,
            smelt_transcript::transcript_content::SharedContentSlice::new(
                Arc::clone(&source),
                0..end,
            ),
            true,
        );
        (end < source.len()).then(|| {
            super::transcript_work::PendingToolOutputAppend::new(
                block_id,
                invocation_id,
                source,
                end,
                false,
            )
        })
    }

    pub(super) fn advance_tool_output_append(
        &mut self,
        mut pending: super::transcript_work::PendingToolOutputAppend,
    ) -> Option<super::transcript_work::PendingToolOutputAppend> {
        let start = pending.offset;
        let end = super::transcript_work::stream_content_slice_end(
            &pending.source,
            start,
            super::transcript_work::STREAM_CONTENT_SLICE_BYTES,
        );
        let chunk = smelt_transcript::transcript_content::SharedContentSlice::new(
            Arc::clone(&pending.source),
            start..end,
        );
        let line_start = std::mem::take(&mut pending.line_start);
        pending.offset = end;
        self.append_tool_output_slice(pending.block_id, chunk, line_start);
        (end < pending.source.len()).then_some(pending)
    }

    fn append_tool_output_slice(
        &mut self,
        block_id: smelt_transcript::transcript_model::BlockId,
        chunk: smelt_transcript::transcript_content::SharedContentSlice,
        line_start: bool,
    ) {
        self.apply_stream_mutation(StreamMutation::AppendToolOutputSlice {
            block_id,
            chunk,
            line_start,
        });
    }

    pub(crate) fn set_tool_status(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: smelt_transcript::transcript_model::ToolStatus,
        now: std::time::Instant,
    ) {
        self.apply_stream_mutation(StreamMutation::SetToolStatus {
            invocation_id,
            status,
            now,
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
            .active_call_ids(self.runtime.open.document().records().history())
            .peekable();
        if running.peek().is_none() {
            return;
        }
        let calls = running
            .filter(|call| in_background(call))
            .map(str::to_owned)
            .collect();
        self.apply_stream_mutation(StreamMutation::SetToolsInBackground { calls, now });
    }

    pub(crate) fn set_tool_user_message(
        &mut self,
        invocation_id: protocol::InvocationId,
        message: String,
    ) {
        self.apply_stream_mutation(StreamMutation::SetToolUserMessage {
            invocation_id,
            message,
        });
    }

    pub(crate) fn finish_tool(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: smelt_transcript::transcript_model::ToolStatus,
        output: Option<smelt_transcript::transcript_model::ToolOutputRef>,
        engine_elapsed: Option<std::time::Duration>,
        now: std::time::Instant,
    ) {
        self.apply_stream_mutation(StreamMutation::FinishTool {
            invocation_id,
            status,
            output,
            engine_elapsed,
            now,
        });
    }

    pub(crate) fn finalize_tools(&mut self) {
        self.apply_stream_mutation(StreamMutation::FinalizeTools);
    }

    pub(crate) fn promote_tool_draft(
        &mut self,
        stream_id: Option<String>,
        start: smelt_transcript::content::stream_parser::ToolStart,
        now: std::time::Instant,
    ) -> bool {
        self.finish_stream_reveal();
        if let Some(id) = &stream_id {
            self.reveal.finish(&RevealKey::ToolDraft(id.clone()));
        }
        self.apply_stream_mutation(StreamMutation::PromoteToolDraft {
            stream_id,
            start,
            now,
        })
        .applied
    }

    /// Marks where the blocks of the next response change begin: every
    /// block created after it belongs to the response draft.
    pub(crate) fn response_draft_boundary(&self) -> BlockId {
        self.transcript().history().next_block_id()
    }

    pub(crate) fn track_response_draft_from(&mut self, first: BlockId) {
        let history = self.runtime.open.document().records().history();
        self.response_draft_blocks
            .extend(history.blocks_created_since(first));
    }

    pub(crate) fn accept_response_draft(&mut self) {
        self.flush_streaming_text();
        self.summary_parts.clear();
        self.response_draft_blocks.clear();
    }

    pub(crate) fn reject_response_draft(&mut self) {
        self.reveal.finish_all();
        self.streaming_kind = None;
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
        self.finish_tool_draft_reveals();
        self.apply_stream_mutation(StreamMutation::ClearToolDrafts);
    }

    pub(crate) fn start_tool_draft(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        native: bool,
    ) -> Option<smelt_transcript::transcript_model::BlockId> {
        self.finish_stream_reveal();
        let first = self.response_draft_boundary();
        let id = self
            .apply_stream_mutation(StreamMutation::StartToolDraft {
                stream_id: stream_id.clone(),
                call_id,
                name,
                native,
            })
            .block_id?;
        let baseline = self.tool_draft_baseline(first);
        self.reveal
            .track(RevealKey::ToolDraft(stream_id), id.get(), baseline);
        Some(id)
    }

    pub(crate) fn append_tool_draft(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
        arrived_at: std::time::Instant,
    ) -> Option<(smelt_transcript::transcript_model::BlockId, bool)> {
        if delta.is_empty() {
            return None;
        }
        let key = RevealKey::ToolDraft(stream_id.clone());
        if !self.reveal.tracks(&key) {
            self.finish_stream_reveal();
        }
        let first = self.response_draft_boundary();
        let change = self.apply_stream_mutation(StreamMutation::AppendToolDraft {
            stream_id,
            call_id,
            name,
            delta,
        });
        let baseline = self.tool_draft_baseline(first);
        self.track_response_draft_from(first);
        let block_id = change.block_id?;
        self.reveal.track(key.clone(), block_id.get(), baseline);
        self.reveal.arrive(&key, arrived_at);
        Some((block_id, change.presentation_changed))
    }

    /// A draft created since boundary `first` shows its header at once and
    /// types in its arguments below it.
    fn tool_draft_baseline(&self, first: BlockId) -> Baseline {
        if first < self.response_draft_boundary() {
            Baseline::Header
        } else {
            Baseline::Current
        }
    }

    fn finish_tool_draft_reveals(&mut self) {
        self.reveal
            .finish_where(|key| matches!(key, RevealKey::ToolDraft(_)));
    }

    pub(crate) fn finish_tool_draft(
        &mut self,
        stream_id: String,
        call_id: String,
        name: String,
        arguments: String,
    ) -> Option<smelt_transcript::transcript_model::BlockId> {
        self.reveal.finish(&RevealKey::ToolDraft(stream_id.clone()));
        self.apply_stream_mutation(StreamMutation::FinishToolDraft {
            stream_id,
            call_id,
            name,
            arguments,
        })
        .block_id
    }

    pub(crate) fn set_tool_draft_summary(
        &mut self,
        block_id: smelt_transcript::transcript_model::BlockId,
        summary: protocol::StyledLines,
    ) {
        self.apply_stream_mutation(StreamMutation::SetToolDraftSummary { block_id, summary });
    }

    pub(crate) fn tool_draft_preview(
        &self,
        block_id: smelt_transcript::transcript_model::BlockId,
    ) -> Option<(
        String,
        std::collections::HashMap<String, serde_json::Value>,
        bool,
    )> {
        let smelt_transcript::transcript_model::Block::ToolDraft(draft) =
            self.transcript().history().block(block_id)?
        else {
            return None;
        };
        Some((
            draft.name.clone(),
            draft.arguments.preview().clone(),
            draft.finished,
        ))
    }

    pub(crate) fn start_exec(&mut self, command: String) {
        self.finish_stream_reveal();
        self.apply_stream_mutation(StreamMutation::StartExec { command });
    }

    pub(crate) fn append_exec_output(&mut self, chunk: String) {
        self.apply_stream_mutation(StreamMutation::AppendExecOutput { chunk });
    }

    pub(crate) fn finish_exec(&mut self, final_output: Option<String>) {
        self.apply_stream_mutation(StreamMutation::FinishExec { final_output });
    }

    pub(crate) fn begin_turn(&mut self) {
        self.reveal.finish_all();
        self.streaming_kind = None;
        self.summary_parts.clear();
        self.response_draft_blocks.clear();
        self.parser.begin_turn();
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active_turn.is_some()
    }

    pub(crate) fn active(&self) -> Option<&TurnState> {
        self.active_turn.as_ref()
    }

    pub(crate) fn set_active(&mut self, turn: Option<TurnState>) {
        self.runtime
            .turns
            .set_active(turn.as_ref().map(|turn| turn.turn_id));
        self.active_turn = turn;
    }

    pub(crate) fn clear_active(&mut self) -> Option<TurnState> {
        self.runtime.turns.set_active(None);
        self.active_turn.take()
    }

    pub(crate) fn queue_history_append(
        &mut self,
        append: protocol::HistoryAppend,
    ) -> Result<(), String> {
        self.runtime
            .pending
            .queue(self.runtime.open.document(), append)
    }

    pub(crate) fn begin_dispatch(&mut self) -> Option<TurnState> {
        self.active_turn.take()
    }

    pub(crate) fn finish_dispatch(&mut self, turn: TurnState) {
        if self.runtime.turns.active_id() == Some(turn.turn_id) {
            self.active_turn = Some(turn);
        }
    }

    pub(crate) fn begin_prepared_turn(&mut self) {
        self.runtime.turns.prepare();
        self.command = CommandScope::default();
    }

    pub(crate) fn remove_pending_tool(&mut self, invocation_id: protocol::InvocationId) {
        if let Some(turn) = &mut self.active_turn {
            turn.pending
                .retain(|tool| tool.invocation_id != invocation_id);
        }
    }

    pub(crate) fn clear_pending_tools(&mut self) {
        if let Some(turn) = &mut self.active_turn {
            turn.pending.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn record_context_tokens_for_harness(
        &mut self,
        tokens: u32,
        identity: ContextTokenIdentity,
    ) {
        let history_len = self.history_len();
        self.session_mut()
            .record_context_tokens(tokens, history_len, identity);
    }

    #[cfg(test)]
    pub(crate) fn set_context_token_baseline_for_harness(&mut self, tokens: Option<u32>) {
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
    pub(crate) fn replace_history_for_harness(&mut self, history: Vec<protocol::HistoryItem>) {
        let store = self.runtime.open.store_address();
        self.document_mut()
            .set_history_for_test(smelt_session::history::SessionHistory::new(history, store));
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn reset_context_accounting_for_harness(&mut self) {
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
        let revision = self.runtime.pending.revision();
        if self.shown_pending == Some((revision, self.shown_pending_count())) {
            return;
        }
        let staged = self
            .runtime
            .pending
            .appends()
            .iter()
            .filter_map(|append| append.item.as_note());
        let blocks = protocol::in_arrival_runs(staged.collect(), |note| Some(*note))
            .into_iter()
            .chain(self.runtime.pending.held())
            .filter_map(super::transcript_rebuild::delivery_block)
            .collect();
        self.apply_transcript_mutation(TranscriptMutation::SetPending { blocks });
        self.shown_pending = Some((revision, self.shown_pending_count()));
    }

    fn shown_pending_count(&self) -> usize {
        self.transcript().history().pending_ids().len()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn streaming_state(&self) -> (bool, bool, bool) {
        (
            self.parser.has_active_text(),
            self.parser.has_active_thinking(),
            self.parser.has_active_exec(),
        )
    }

    pub(crate) fn set_active_tools_paused(&mut self, paused: bool, now: std::time::Instant) {
        self.parser.set_active_tools_paused(
            self.runtime.open.document_mut().records_mut().history_mut(),
            paused,
            now,
        );
    }

    pub(crate) fn clear_stream_parser(&mut self) {
        self.reveal.finish_all();
        self.streaming_kind = None;
        self.summary_parts.clear();
        self.compaction_source.clear();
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
            .tool_draft_block_for_call(self.transcript().history(), call_id)
        else {
            return (None, false);
        };
        let Some(smelt_transcript::transcript_model::Block::ToolDraft(draft)) =
            self.transcript().history().block(block_id)
        else {
            return (None, false);
        };
        (Some(draft.stream_id.clone()), draft.finished)
    }

    pub(crate) fn invalidate_transcript_theme(&mut self) {
        self.transcript_mut().invalidate_theme();
        self.resume_previews.invalidate_theme();
    }

    pub(crate) fn set_transcript_inline_options(
        &mut self,
        options: smelt_transcript::content::highlight::InlineOptions,
    ) {
        self.transcript_mut().set_inline_options(options.clone());
        self.resume_previews.set_inline_options(options);
    }

    pub(crate) fn invalidate_transcript_renderer(&mut self, generation: u64, render_env_key: u64) {
        self.transcript_mut()
            .invalidate_renderer_if_changed(generation, render_env_key);
        self.resume_previews
            .invalidate_renderer_if_changed(generation, render_env_key);
    }

    pub(crate) fn open(&self) -> &OpenSession<TranscriptDocument> {
        &self.runtime.open
    }

    pub(crate) fn open_mut(&mut self) -> &mut OpenSession<TranscriptDocument> {
        &mut self.runtime.open
    }

    pub(crate) fn history_len(&self) -> usize {
        self.document().history_len()
    }

    pub(crate) fn has_resume_hint_messages(&self) -> bool {
        let document = self.document();
        document.is_stored() || document.history_len() > 0 || !document.records().is_empty()
    }

    /// The command that reopens this session, or `None` while there is
    /// nothing to resume. Resuming restores the session's model, mode and
    /// reasoning effort, so the command needs no other flags.
    pub(crate) fn resume_argv(&self) -> Option<Vec<String>> {
        self.reopen_argv()
            .filter(|_| self.has_resume_hint_messages())
    }

    /// The command that shows this session while another process runs it.
    pub(crate) fn reopen_argv(&self) -> Option<Vec<String>> {
        self.can_reopen().then(|| {
            let id = &self.session().id;
            self.show_argv(match &self.host {
                Some(host) => format!("{host}/{id}"),
                None => id.clone(),
            })
        })
    }

    /// The command that shows the session at `address`.
    pub(crate) fn show_argv(&self, address: String) -> Vec<String> {
        vec![self.resume_program.clone(), "--resume".into(), address]
    }

    /// The command that continues this session in a new process: its resume
    /// command, or the bare program while there is nothing to resume. `None`
    /// for a session that is not saved.
    pub(crate) fn restart_argv(&self) -> Option<Vec<String>> {
        self.can_reopen().then(|| {
            self.resume_argv()
                .unwrap_or_else(|| vec![self.resume_program.clone()])
        })
    }

    pub(crate) fn commit_transcript_view(&mut self, state: super::TranscriptViewState) -> bool {
        if self
            .committed_transcript_view
            .as_ref()
            .is_some_and(|view| view.state == state)
        {
            return false;
        }
        let revision = self
            .committed_transcript_view
            .as_ref()
            .map(|view| view.revision.wrapping_add(1))
            .unwrap_or(1);
        self.committed_transcript_view = Some(CommittedTranscriptView { revision, state });
        true
    }

    pub(crate) fn committed_transcript_view(&self) -> Option<CommittedTranscriptView> {
        self.committed_transcript_view.clone()
    }

    pub(crate) fn mark_read_only(&mut self, reason: String) {
        self.ownership_recovery.cancel();
        self.runtime.open.mark_read_only(reason);
    }

    pub(super) fn wait_for_ownership(
        &mut self,
        width: u16,
        target_rows: u16,
        events: tokio::sync::mpsc::UnboundedSender<super::AppEvent>,
    ) -> Result<(), String> {
        self.ownership_recovery.request(
            self.runtime.open.sessions().clone(),
            self.session().id.clone(),
            width,
            target_rows,
            events,
        )?;
        self.runtime.open.wait_for_ownership();
        Ok(())
    }

    pub(super) fn take_ownership_recovery(
        &mut self,
    ) -> Option<Result<super::session_load::RecoveredSession, String>> {
        if !self.runtime.open.ownership_wait_settled() {
            return None;
        }
        self.ownership_recovery.take_result()
    }

    #[cfg(test)]
    pub(crate) fn take_ownership_observer(
        &mut self,
    ) -> std::sync::mpsc::Receiver<super::session_load::OwnershipRecoveryEvent> {
        self.ownership_recovery.take_observer()
    }

    pub(crate) fn reset(&mut self, pid: u32, cwd: std::path::PathBuf) -> String {
        self.ownership_recovery.cancel();
        let old_id = self.session().id.clone();
        self.runtime.reset(smelt_session::Session::new(pid, cwd));
        self.command = CommandScope::default();
        old_id
    }

    pub(crate) fn install_loaded_session(
        &mut self,
        loaded: smelt_session::Session,
    ) -> Option<String> {
        self.ownership_recovery.cancel();
        self.runtime.install_loaded(loaded);
        self.command = CommandScope::default();
        self.session().cwd.clone()
    }

    /// Captures the changes since the last save and hands them to the writer.
    pub(crate) fn save(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<smelt_session::SaveStatus, String> {
        self.runtime.open.save(metadata)
    }

    /// Clears a save failure, retries failed transcript loads, and saves again.
    pub(crate) fn retry_blocked_persistence(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<smelt_session::SaveStatus, String> {
        if !self.runtime.open.automatic_save_blocked() {
            return Ok(smelt_session::SaveStatus::Unchanged);
        }
        self.document_mut()
            .records_mut()
            .retry_failed_window_loads();
        self.runtime.open.retry_blocked_save(metadata)
    }
}

/// `smelt` when that name on `PATH` runs this binary, else the binary's path.
fn resume_program() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "smelt".to_string();
    };
    let canonical = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    let exe_canonical = canonical(&exe);
    let name = format!("smelt{}", std::env::consts::EXE_SUFFIX);
    let on_path = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(&name))
            .find(|candidate| candidate.is_file())
            .is_some_and(|found| exe_canonical.is_some() && canonical(&found) == exe_canonical)
    });
    if on_path {
        "smelt".to_string()
    } else {
        exe.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn streaming_save_keeps_deltas_that_arrive_after_its_capture() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_submitted_turn("initial request");
        let release = app.pause_persistence();
        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                delta: "captured streaming text α".into(),
            }),
        ));
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        app.render_silent();
        app.save_session();
        assert!(!app.tui.conversation.document().has_uncaptured_work());
        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                delta: " newer text 界".into(),
            }),
        ));
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        app.render_silent();
        assert!(app.tui.conversation.document().has_uncaptured_work());
        release.send(()).unwrap();
        app.save_session_and_flush();
        assert!(!app.tui.conversation.open().has_unflushed_work());

        let reader = app
            .tui
            .core
            .sessions
            .reader(&app.session_snapshot().id)
            .unwrap();
        let count = reader.head().unwrap().transcript_record_count.get();
        let saved = reader.transcript_range(count - 1, count).unwrap();
        let record =
            smelt_core::TranscriptBlockRecord::try_from(saved.into_iter().next().unwrap()).unwrap();
        assert_eq!(
            record.block.raw_text().unwrap(),
            "captured streaming text α newer text 界"
        );
        assert_eq!(record.content_hash, record.block.content_hash());
    }
}
