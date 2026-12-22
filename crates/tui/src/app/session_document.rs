//! The transcript side of the session document: transcript and stream
//! mutations, and the transcript as the records saved with the session.

use std::time::{Duration, Instant};

use protocol::HistoryItem;
use smelt_session::document::{DocumentChange, HistoryMutation};
use smelt_session::{HistoryView, RecordChanges};
use smelt_session::{Session, SessionDocument};
use smelt_transcript::content::stream_parser::{StreamParser, ToolStart};
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{
    Block, BlockId, BlockOrigin, CapturedRecordChanges, CapturedTranscriptBlockRecord, RecordShift,
    ToolOutputRef, ToolStatus, TranscriptBlockRecord,
};

use crate::app::transcript::TranscriptDocument;

type Document = SessionDocument<TranscriptDocument>;

impl smelt_session::RecordLog for TranscriptDocument {
    fn epoch(&self) -> u64 {
        self.record_epoch()
    }

    fn is_empty(&self) -> bool {
        TranscriptDocument::is_empty(self)
    }

    fn record_count(&self) -> usize {
        self.history().record_count()
    }

    fn has_changes(&self) -> bool {
        self.history().has_record_changes()
    }

    fn durable(&self) -> bool {
        self.history().records_durable()
    }

    fn capture(
        &mut self,
        origins_rewritten_from: Option<usize>,
        history: HistoryView<'_>,
    ) -> Result<RecordChanges, String> {
        let changes = self.history_mut().capture_records(origins_rewritten_from);
        let generation = changes.generation;
        record_changes(changes, history).inspect_err(|_| self.abandon_capture(generation))
    }

    fn pending(
        &self,
        origins_rewritten_from: Option<usize>,
        history: HistoryView<'_>,
    ) -> Result<RecordChanges, String> {
        record_changes(
            self.history()
                .pending_record_changes(origins_rewritten_from),
            history,
        )
    }

    fn abandon_capture(&mut self, generation: u64) {
        self.history_mut().abandon_capture(generation);
    }

    fn acknowledge(&mut self, epoch: u64, generation: u64) {
        self.acknowledge_records(epoch, generation);
    }

    fn fail(&mut self, epoch: u64) {
        self.fail_records(epoch);
    }

    fn require_full_rewrite(&mut self) {
        self.history_mut().require_full_record_rewrite();
    }

    fn clear_changes(&mut self) {
        self.history_mut().clear_record_changes();
    }

    fn set_store(&mut self, store: Option<smelt_session::SessionStoreAddress>) {
        self.set_store_address(store);
    }
}

/// `changes` as store operations: the shifts in order, then the puts.
fn record_changes(
    changes: CapturedRecordChanges,
    history: HistoryView<'_>,
) -> Result<RecordChanges, String> {
    use smelt_store::TranscriptRecordOp;
    let row = |idx: usize, record: CapturedTranscriptBlockRecord| {
        let mut record = record.prepare();
        // The store keeps only origins that name a history item. The
        // in-memory origin stays: a pending rebuild may still need it.
        if record
            .record
            .origin
            .is_some_and(|origin| !origin_matches(&record.record, origin, history))
        {
            record.record.origin = None;
        }
        let _perf = smelt_perf::perf::begin("session:project_transcript_record");
        smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
            idx,
            record.block_id.get(),
            &record.record,
        )
        .map_err(|error| error.to_string())
    };
    let generation = changes.generation;
    if changes.is_empty() {
        return Ok(RecordChanges {
            generation,
            ..Default::default()
        });
    }
    let mut ops = Vec::with_capacity(changes.shifts.len() + changes.puts.len());
    for shift in changes.shifts {
        ops.push(match shift {
            RecordShift::Insert { idx, record } => TranscriptRecordOp::Insert {
                idx: idx as u64,
                record: row(idx, *record)?,
            },
            RecordShift::Remove { idx } => TranscriptRecordOp::Remove { idx: idx as u64 },
            RecordShift::Truncate { len } => TranscriptRecordOp::Truncate { len: len as u64 },
        });
    }
    for (idx, record) in changes.puts {
        ops.push(TranscriptRecordOp::Put {
            idx: idx as u64,
            record: row(idx, record)?,
        });
    }
    Ok(RecordChanges {
        generation,
        ops: smelt_store::TranscriptRecordChanges { ops },
    })
}

/// Whether a history origin names a history item of the block's kind. Items
/// outside memory are durable and were checked when their records were saved.
fn origin_matches(
    record: &TranscriptBlockRecord,
    origin: BlockOrigin,
    history: HistoryView<'_>,
) -> bool {
    let BlockOrigin::History(index) = origin else {
        return true;
    };
    index < history.len()
        && history.in_memory(index).is_none_or(|item| {
            protocol::transcript_block_kind_matches_history_item(record.block.kind(), item)
        })
}

/// The end of a conversation, where a fork of it goes on.
pub(crate) struct ForkPoint {
    history_len: usize,
    transcript: Transcript,
}

impl ForkPoint {
    pub(crate) fn at_end(document: &Document) -> Self {
        Self {
            history_len: document.history_len(),
            transcript: Transcript::from_block_history(document.records().history().following()),
        }
    }

    /// The store rows that show `history` from here on.
    pub(crate) fn transcript_of(
        mut self,
        lua: &smelt_core::lua::LuaRuntime,
        history: &[HistoryItem],
    ) -> Result<Vec<smelt_store::StoredTranscriptBlock>, String> {
        for (offset, item) in history.iter().enumerate() {
            let index = self.history_len + offset;
            super::history::push_history_item(&mut self.transcript, lua, index, item);
        }
        self.transcript
            .history
            .stored_rows()
            .map_err(|error| error.to_string())
    }
}

pub(crate) struct FullSessionDocument {
    pub(crate) session: Session,
    pub(crate) transcript: crate::app::transcript::LoadedTranscript,
}

pub(crate) struct StoreBackedSessionDocument {
    pub(crate) session: Session,
    pub(crate) transcript: crate::app::transcript::LoadedTranscript,
    pub(crate) live_session: smelt_session::live::LiveSession,
    pub(crate) store_head: smelt_store::StoreHead,
}

impl FullSessionDocument {
    pub(crate) fn new(
        session: Session,
        transcript: crate::app::transcript::LoadedTranscript,
    ) -> Self {
        Self {
            session,
            transcript,
        }
    }
}

impl StoreBackedSessionDocument {
    pub(crate) fn new(
        session: Session,
        transcript: crate::app::transcript::LoadedTranscript,
        live_session: smelt_session::live::LiveSession,
        store_head: smelt_store::StoreHead,
    ) -> Self {
        Self {
            session,
            transcript,
            live_session,
            store_head,
        }
    }
}

pub(crate) enum TranscriptMutation {
    AppendBlock {
        block: Block,
    },
    InsertBlockBefore {
        before: BlockId,
        block: Block,
    },
    AppendAccepted {
        block: Block,
    },
    PromoteAccepted {
        id: BlockId,
        history_index: usize,
    },
    RemoveAccepted {
        id: BlockId,
    },
    RemoveSubmittedUser {
        id: BlockId,
        history_index: usize,
    },
    InsertCheckpointMarker {
        record: usize,
        history_index: usize,
        block: Block,
    },
    RemoveBlock {
        id: BlockId,
    },
    ReplaceFromHistory {
        transcript: Box<smelt_transcript::content::transcript::Transcript>,
    },
    /// Removes the records from `len` on.
    TruncateRecords {
        len: usize,
    },
    Clear,
    UpdateCompactionPreview {
        summary: String,
    },
    ClearCompactionPreview,
    /// Makes `blocks` the notes shown after the transcript until they join it.
    SetPending {
        blocks: Vec<Block>,
    },
    RewriteBlock {
        id: BlockId,
        block: Block,
    },
    EndBackgroundJob {
        id: BlockId,
        outcome: protocol::BackgroundOutcome,
        ended_at_ms: Option<u64>,
    },
}

pub(crate) enum StreamMutation {
    AppendThinking {
        delta: String,
    },
    FlushThinking,
    AppendText {
        delta: String,
    },
    FlushText,
    SyncActiveToolElapsed {
        now: Instant,
    },
    StartTool {
        start: ToolStart,
        now: Instant,
    },
    AppendToolOutput {
        invocation_id: protocol::InvocationId,
        line: String,
    },
    AppendToolOutputSlice {
        block_id: BlockId,
        chunk: smelt_transcript::transcript_content::SharedContentSlice,
        line_start: bool,
    },
    SetToolStatus {
        invocation_id: protocol::InvocationId,
        status: ToolStatus,
        now: Instant,
    },
    SetToolUserMessage {
        invocation_id: protocol::InvocationId,
        message: String,
    },
    /// Shows the running tool calls of `calls` in the background, and the
    /// rest as waited for.
    SetToolsInBackground {
        calls: Vec<String>,
        now: Instant,
    },
    FinishTool {
        invocation_id: protocol::InvocationId,
        status: ToolStatus,
        output: Option<ToolOutputRef>,
        engine_elapsed: Option<Duration>,
        now: Instant,
    },
    FinalizeTools,
    PromoteToolDraft {
        stream_id: Option<String>,
        start: ToolStart,
        now: Instant,
    },
    ClearToolDrafts,
    StartToolDraft {
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        native: bool,
    },
    AppendToolDraft {
        stream_id: String,
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
    },
    FinishToolDraft {
        stream_id: String,
        call_id: String,
        name: String,
        arguments: String,
    },
    SetToolDraftSummary {
        block_id: BlockId,
        summary: protocol::StyledLines,
    },
    StartExec {
        command: String,
    },
    AppendExecOutput {
        chunk: String,
    },
    FinishExec {
        final_output: Option<String>,
    },
}

/// What a transcript or stream mutation changed.
#[derive(Default)]
pub(crate) struct TranscriptChange {
    /// Some record changed and needs saving.
    pub(crate) transcript_dirty: bool,
    /// The records were replaced; the store holds none of them.
    pub(crate) records_unpersisted: bool,
    /// The mutation took effect.
    pub(crate) applied: bool,
    pub(crate) block_id: Option<BlockId>,
    pub(crate) presentation_changed: bool,
}

/// Commits a request's history item with the transcript block that shows it.
pub(crate) fn commit_request_item(
    document: &mut Document,
    item: HistoryItem,
    block: Option<Block>,
) -> DocumentChange {
    if let Some(block) = block {
        let index = document.history_len();
        document
            .records_mut()
            .push_with_origin(block, BlockOrigin::History(index));
    }
    document.apply_history(HistoryMutation::AppendItem { item })
}

pub(crate) fn apply_transcript(
    document: &mut Document,
    mutation: TranscriptMutation,
) -> TranscriptChange {
    let change = apply_to_transcript(document.records_mut(), mutation);
    track(document, &change);
    change
}

pub(crate) fn apply_stream(
    parser: &mut StreamParser,
    document: &mut Document,
    mutation: StreamMutation,
) -> TranscriptChange {
    let change = apply_stream_to(parser, document.records_mut(), mutation);
    track(document, &change);
    change
}

fn track(document: &mut Document, change: &TranscriptChange) {
    if change.transcript_dirty || change.records_unpersisted {
        document.record_change();
    }
}

fn apply_stream_to(
    parser: &mut StreamParser,
    transcript: &mut TranscriptDocument,
    mutation: StreamMutation,
) -> TranscriptChange {
    let before_generation = transcript.history().record_change_generation();
    let mut applied = false;
    let mut block_id = None;
    let mut presentation_changed = false;
    match mutation {
        StreamMutation::AppendThinking { delta } => {
            parser.append_streaming_thinking(transcript.history_mut(), &delta);
        }
        StreamMutation::FlushThinking => {
            parser.flush_streaming_thinking(transcript.history_mut());
        }
        StreamMutation::AppendText { delta } => {
            parser.append_streaming_text(transcript.history_mut(), &delta);
        }
        StreamMutation::FlushText => {
            parser.flush_streaming_text(transcript.history_mut());
        }
        StreamMutation::SyncActiveToolElapsed { now } => {
            parser.sync_active_tool_elapsed_at(transcript.history_mut(), now);
        }
        StreamMutation::StartTool { start, now } => {
            parser.start_tool(transcript.history_mut(), start, now);
        }
        StreamMutation::AppendToolOutput {
            invocation_id,
            line,
        } => {
            parser.append_active_output_line(transcript.history_mut(), invocation_id, line);
        }
        StreamMutation::AppendToolOutputSlice {
            block_id,
            chunk,
            line_start,
        } => {
            parser.append_tool_output_slice(transcript.history_mut(), block_id, chunk, line_start);
        }
        StreamMutation::SetToolStatus {
            invocation_id,
            status,
            now,
        } => {
            parser.set_active_status(transcript.history_mut(), invocation_id, status, now);
        }
        StreamMutation::SetToolUserMessage {
            invocation_id,
            message,
        } => {
            parser.set_active_user_message(transcript.history_mut(), invocation_id, message);
        }
        StreamMutation::SetToolsInBackground { calls, now } => {
            parser.set_active_in_background(
                transcript.history_mut(),
                |call| calls.iter().any(|shown| shown == call),
                now,
            );
        }
        StreamMutation::FinishTool {
            invocation_id,
            status,
            output,
            engine_elapsed,
            now,
        } => {
            parser.finish_tool(
                transcript.history_mut(),
                invocation_id,
                status,
                output,
                engine_elapsed,
                now,
            );
        }
        StreamMutation::FinalizeTools => {
            parser.finalize_active_tools(transcript.history_mut());
        }
        StreamMutation::PromoteToolDraft {
            stream_id,
            start,
            now,
        } => {
            applied = parser.promote_tool_draft(
                transcript.history_mut(),
                stream_id.as_deref(),
                start,
                now,
            );
        }
        StreamMutation::ClearToolDrafts => {
            parser.clear_tool_drafts(transcript.history_mut());
        }
        StreamMutation::StartToolDraft {
            stream_id,
            call_id,
            name,
            native,
        } => {
            let change =
                parser.start_tool_draft(transcript.history_mut(), stream_id, call_id, name, native);
            block_id = Some(change.block_id);
            presentation_changed = change.presentation_changed;
            applied = true;
        }
        StreamMutation::AppendToolDraft {
            stream_id,
            call_id,
            name,
            delta,
        } => {
            let change =
                parser.append_tool_draft(transcript.history_mut(), stream_id, call_id, name, delta);
            block_id = Some(change.block_id);
            presentation_changed = change.presentation_changed;
            applied = true;
        }
        StreamMutation::FinishToolDraft {
            stream_id,
            call_id,
            name,
            arguments,
        } => {
            let change = parser.finish_tool_draft(
                transcript.history_mut(),
                stream_id,
                call_id,
                name,
                arguments,
            );
            block_id = Some(change.block_id);
            presentation_changed = change.presentation_changed;
            applied = true;
        }
        StreamMutation::SetToolDraftSummary {
            block_id: id,
            summary,
        } => {
            applied = parser.set_tool_draft_summary(transcript.history_mut(), id, summary);
            block_id = Some(id);
        }
        StreamMutation::StartExec { command } => {
            parser.start_exec(transcript.history_mut(), command);
        }
        StreamMutation::AppendExecOutput { chunk } => {
            parser.append_exec_output(transcript.history_mut(), chunk);
        }
        StreamMutation::FinishExec { final_output } => {
            parser.finish_exec(transcript.history_mut(), final_output);
        }
    }
    let history = transcript.history();
    let transcript_dirty = history.record_change_generation() != before_generation;
    TranscriptChange {
        transcript_dirty,
        records_unpersisted: transcript_dirty,
        applied,
        block_id,
        presentation_changed,
    }
}

fn apply_to_transcript(
    transcript: &mut TranscriptDocument,
    mutation: TranscriptMutation,
) -> TranscriptChange {
    let before_generation = transcript.history().record_change_generation();
    let mut records_unpersisted = false;
    let mut block_id = None;
    let applied = match mutation {
        TranscriptMutation::AppendBlock { block } => {
            block_id = transcript.push(block);
            block_id.is_some()
        }
        TranscriptMutation::InsertBlockBefore { before, block } => {
            block_id = transcript.insert_before(before, block);
            block_id.is_some()
        }
        TranscriptMutation::AppendAccepted { block } => {
            block_id = transcript.push_with_origin(
                block,
                smelt_transcript::transcript_model::BlockOrigin::Accepted,
            );
            block_id.is_some()
        }
        TranscriptMutation::PromoteAccepted { id, history_index } => {
            transcript.history_mut().promote_accepted(id, history_index)
        }
        TranscriptMutation::RemoveAccepted { id } => transcript.history_mut().remove_accepted(id),
        TranscriptMutation::RemoveSubmittedUser { id, history_index } => transcript
            .history_mut()
            .remove_submitted_user(id, history_index),
        TranscriptMutation::InsertCheckpointMarker {
            record,
            history_index,
            block,
        } => {
            transcript.insert_checkpoint_marker_at_record(record, history_index, block);
            transcript.history().record_change_generation() != before_generation
        }
        TranscriptMutation::RemoveBlock { id } => transcript.remove_block(id),
        TranscriptMutation::ReplaceFromHistory {
            transcript: rebuilt,
        } => {
            transcript.replace_transcript(*rebuilt);
            transcript.history_mut().require_full_record_rewrite();
            records_unpersisted = true;
            true
        }
        TranscriptMutation::TruncateRecords { len } => {
            transcript.truncate_records(len);
            transcript.history().record_change_generation() != before_generation
        }
        TranscriptMutation::Clear => {
            transcript.clear();
            transcript.history().record_change_generation() != before_generation
        }
        TranscriptMutation::UpdateCompactionPreview { summary } => {
            block_id = transcript.set_compaction_preview(summary);
            block_id.is_some()
        }
        TranscriptMutation::ClearCompactionPreview => {
            block_id = transcript.clear_compaction_preview();
            block_id.is_some()
        }
        TranscriptMutation::SetPending { blocks } => {
            transcript.set_pending(blocks);
            true
        }
        TranscriptMutation::RewriteBlock { id, block } => {
            transcript.history_mut().rewrite(id, block);
            true
        }
        TranscriptMutation::EndBackgroundJob {
            id,
            outcome,
            ended_at_ms,
        } => transcript
            .history_mut()
            .end_background_job(id, outcome, ended_at_ms),
    };
    let history = transcript.history();
    TranscriptChange {
        transcript_dirty: history.record_change_generation() != before_generation,
        records_unpersisted,
        applied,
        block_id,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Content, ReasoningEffort, StyledLines};
    use smelt_session::document::{MetadataMutation, RuntimeSessionMetadata};
    use smelt_session::live::LiveSession;
    use smelt_session::ContextTokenIdentity;
    use std::collections::{HashMap, VecDeque};

    const INVOCATION_ID: protocol::InvocationId = protocol::InvocationId::new(1);

    fn empty_live_session_for(session: &Session, history_len: usize) -> LiveSession {
        LiveSession::from_parts(
            session.id.clone(),
            std::path::PathBuf::new(),
            None,
            history_len,
            session
                .history
                .iter()
                .take(history_len)
                .filter_map(smelt_session::live::rewind_label)
                .count(),
        )
    }

    fn document(session: Session) -> Document {
        SessionDocument::new(session, TranscriptDocument::new(), None)
    }

    #[test]
    fn committed_request_block_points_at_its_history_item() {
        let mut session = Session::new(1, std::path::PathBuf::from("/tmp"));
        session
            .history
            .push(HistoryItem::user(Content::text("existing")));
        let mut document = document(session);

        let result = commit_request_item(
            &mut document,
            HistoryItem::user(Content::text("new")),
            Some(user_block("new")),
        );

        assert!(result.session_dirty);
        assert_eq!(result.history_idx, Some(1));
        assert_eq!(result.history_dirty_from, Some(1));
        assert_eq!(document.session().history.len(), 2);
        assert_eq!(
            document.session().first_user_message.as_deref(),
            Some("new")
        );
        let transcript = document.records().history();
        assert_eq!(transcript.block_origin_at(0), Some(BlockOrigin::History(1)));
        assert!(transcript.has_record_changes());
    }

    #[test]
    fn committed_request_block_points_into_a_live_session() {
        let session = Session::new(1, std::path::PathBuf::from("/tmp"));
        let live = empty_live_session_for(&session, 0);
        let mut document = document(session);
        document.install_live_session_for_test(live);

        let result = commit_request_item(
            &mut document,
            HistoryItem::user(Content::text("new")),
            Some(user_block("new")),
        );

        assert_eq!(result.history_idx, Some(0));
        assert!(document.session().history.is_empty());
        assert_eq!(document.live_session().unwrap().history_len(), 1);
        assert_eq!(
            document.records().history().block_origin_at(0),
            Some(BlockOrigin::History(0))
        );
    }

    #[test]
    fn stream_mutation_records_a_document_change() {
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        let mut parser = StreamParser::new();

        let result = apply_stream(
            &mut parser,
            &mut document,
            StreamMutation::AppendText {
                delta: "hello".into(),
            },
        );

        assert!(result.transcript_dirty);
        assert!(document.records().history().has_record_changes());
        assert_eq!(document.revision(), 1);
    }

    #[test]
    fn append_transcript_block_mutation_updates_transcript_and_reports_dirty() {
        let mut transcript = TranscriptDocument::new();

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::AppendBlock {
                block: Block::Text {
                    content: "record-only text".into(),
                },
            },
        );

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert!(!transcript.history().window().is_empty());
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn empty_append_transcript_block_mutation_reports_noop() {
        let mut transcript = TranscriptDocument::new();

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::AppendBlock {
                block: Block::Text {
                    content: "  \n\t  ".into(),
                },
            },
        );

        assert!(!result.applied);
        assert!(!result.transcript_dirty);
        assert!(transcript.history().window().is_empty());
        assert!(!transcript.history().has_record_changes());
    }

    #[test]
    fn rewrite_transcript_block_mutation_updates_transcript_and_reports_dirty() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "old".into(),
        });
        let id = transcript.history().window()[0];
        transcript.history_mut().clear_record_changes();

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::RewriteBlock {
                id,
                block: Block::Text {
                    content: "new".into(),
                },
            },
        );

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert!(transcript.history().has_record_changes());
        assert!(matches!(
            transcript.history().block(id),
            Some(Block::Text { content }) if content == "new"
        ));
    }

    #[test]
    fn replace_transcript_from_history_reports_dirty_and_unpersisted() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "old".into(),
        });
        transcript.history_mut().clear_record_changes();

        let mut rebuilt = smelt_transcript::content::transcript::Transcript::new();
        rebuilt.push_with_origin(
            Block::Text {
                content: "rebuilt".into(),
            },
            BlockOrigin::History(0),
        );

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::ReplaceFromHistory {
                transcript: Box::new(rebuilt),
            },
        );

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert!(result.records_unpersisted);
        assert_eq!(transcript.history().window().len(), 1);
        assert!(transcript.history().has_record_changes());
        assert_eq!(
            transcript.history().block_origin_at(0),
            Some(BlockOrigin::History(0))
        );
    }

    #[test]
    fn checkpoint_marker_transcript_mutation_reports_dirty() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "history text".into(),
        });
        transcript.history_mut().clear_record_changes();

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::InsertCheckpointMarker {
                record: 0,
                history_index: 3,
                block: Block::Compacted {
                    summary: "summary".into(),
                    kept: Vec::new(),
                },
            },
        );

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert_eq!(
            transcript.history().block_origin_at(0),
            Some(BlockOrigin::Checkpoint { history_index: 3 })
        );
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn remove_block_transcript_mutation_reports_when_applied() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "temporary".into(),
        });
        let temporary = transcript.history().window()[0];
        transcript.push_with_origin(
            Block::Text {
                content: "history".into(),
            },
            BlockOrigin::History(0),
        );
        transcript.history_mut().clear_record_changes();

        let removed = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::RemoveBlock { id: temporary },
        );
        let skipped = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::RemoveBlock { id: temporary },
        );

        assert!(removed.applied);
        assert!(removed.transcript_dirty);
        assert!(!skipped.applied);
        assert!(!skipped.transcript_dirty);
        assert_eq!(transcript.history().window().len(), 1);
        assert_eq!(
            transcript.history().block_origin_at(0),
            Some(BlockOrigin::History(0))
        );
    }

    #[test]
    fn truncate_transcript_mutation_reports_dirty_when_it_removes_blocks() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "one".into(),
        });
        transcript.push(Block::Text {
            content: "two".into(),
        });
        transcript.history_mut().clear_record_changes();

        let result = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::TruncateRecords { len: 1 },
        );

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert_eq!(transcript.history().window().len(), 1);
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn clear_transcript_mutation_reports_dirty_and_removes_blocks() {
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "one".into(),
        });
        transcript.push(Block::Text {
            content: "two".into(),
        });
        transcript.history_mut().clear_record_changes();

        let result = apply_to_transcript(&mut transcript, TranscriptMutation::Clear);

        assert!(result.applied);
        assert!(result.transcript_dirty);
        assert!(transcript.history().window().is_empty());
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn compaction_preview_mutations_update_transcript_without_record_changes() {
        let mut transcript = TranscriptDocument::new();

        let updated = apply_to_transcript(
            &mut transcript,
            TranscriptMutation::UpdateCompactionPreview {
                summary: "streaming summary".into(),
            },
        );
        let id = updated.block_id.expect("preview block id");

        // A preview is never saved, so it changes no record.
        assert!(updated.applied);
        assert!(!updated.transcript_dirty);
        assert_eq!(transcript.compaction_preview_id(), Some(id));
        assert!(!transcript.history().has_record_changes());

        let cleared =
            apply_to_transcript(&mut transcript, TranscriptMutation::ClearCompactionPreview);

        assert!(cleared.applied);
        assert!(!cleared.transcript_dirty);
        assert_eq!(cleared.block_id, Some(id));
        assert_eq!(transcript.compaction_preview_id(), None);
    }

    #[test]
    fn stream_parser_noop_does_not_report_ambient_transcript_dirty() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();
        transcript.push(Block::Text {
            content: "already dirty".into(),
        });
        assert!(transcript.history().has_record_changes());

        let result = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::ClearToolDrafts,
        );

        assert!(!result.transcript_dirty);
        assert!(!result.records_unpersisted);
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn streaming_text_mutation_updates_transcript_and_reports_dirty() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();

        let result = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::AppendText {
                delta: "hello".into(),
            },
        );

        assert!(result.transcript_dirty);
        assert!(result.records_unpersisted);
        assert!(!transcript.history().window().is_empty());
        assert!(transcript.history().has_record_changes());
    }

    #[test]
    fn active_tool_elapsed_mutation_does_not_dirty_persistence() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();
        let now = Instant::now();

        apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::StartTool {
                start: ToolStart {
                    invocation_id: INVOCATION_ID,
                    call_id: "tool-1".into(),
                    name: "bash".into(),
                    summary: StyledLines::from_plain("bash"),
                    args: HashMap::new(),
                    preview_output: None,
                    called_at_ms: 0,
                },
                now,
            },
        );
        transcript.history_mut().clear_record_changes();

        let result = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::SyncActiveToolElapsed {
                now: now + Duration::from_secs(2),
            },
        );

        assert!(!result.transcript_dirty);
        assert!(!result.records_unpersisted);
        assert!(!transcript.history().has_record_changes());
        assert_eq!(
            transcript
                .history()
                .tool_state(transcript.history().window()[0])
                .and_then(|state| state.elapsed),
            Some(Duration::from_secs(2)),
        );
    }

    #[test]
    fn tool_lifecycle_mutations_update_transcript_and_report_dirty() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();
        let now = Instant::now();

        let started = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::StartTool {
                start: ToolStart {
                    invocation_id: INVOCATION_ID,
                    call_id: "tool-1".into(),
                    name: "bash".into(),
                    summary: StyledLines::from_plain("bash"),
                    args: HashMap::new(),
                    preview_output: None,
                    called_at_ms: 0,
                },
                now,
            },
        );
        let output = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::AppendToolOutput {
                invocation_id: INVOCATION_ID,
                line: "done".into(),
            },
        );
        let finished = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::FinishTool {
                invocation_id: INVOCATION_ID,
                status: ToolStatus::Ok,
                output: None,
                engine_elapsed: None,
                now,
            },
        );

        assert!(started.transcript_dirty);
        assert!(output.transcript_dirty);
        assert!(finished.transcript_dirty);
        assert!(transcript.history().has_record_changes());
        assert_eq!(transcript.history().window().len(), 1);
    }

    #[test]
    fn promoting_a_tool_draft_reports_the_first_record_change() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();
        let now = Instant::now();

        let appended = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::AppendToolDraft {
                stream_id: "stream-1".into(),
                call_id: Some("tool-1".into()),
                name: Some("bash".into()),
                delta: "{}".into(),
            },
        );
        let promoted = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::PromoteToolDraft {
                stream_id: Some("stream-1".into()),
                start: ToolStart {
                    invocation_id: INVOCATION_ID,
                    call_id: "tool-1".into(),
                    name: "bash".into(),
                    summary: StyledLines::from_plain("bash"),
                    args: HashMap::new(),
                    preview_output: None,
                    called_at_ms: 0,
                },
                now,
            },
        );

        // A draft is never saved; the tool call it becomes is.
        assert!(appended.applied);
        assert!(!appended.transcript_dirty);
        assert!(promoted.applied);
        assert!(promoted.transcript_dirty);
        assert!(transcript.history().has_record_changes());
        assert_eq!(transcript.history().window().len(), 1);
    }

    #[test]
    fn exec_lifecycle_mutations_update_transcript_and_report_dirty() {
        let mut parser = StreamParser::new();
        let mut transcript = TranscriptDocument::new();

        let started = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::StartExec {
                command: "echo hi".into(),
            },
        );
        let output = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::AppendExecOutput { chunk: "hi".into() },
        );
        let finished = apply_stream_to(
            &mut parser,
            &mut transcript,
            StreamMutation::FinishExec {
                final_output: Some("authoritative hi".into()),
            },
        );

        assert!(started.transcript_dirty);
        assert!(output.transcript_dirty);
        assert!(finished.transcript_dirty);
        assert!(transcript.history().has_record_changes());
        assert_eq!(transcript.history().window().len(), 1);
        let exec_id = transcript
            .history()
            .last_transcript_block_id()
            .expect("exec block id");
        let Block::Exec { output, .. } = transcript.history().block(exec_id).unwrap() else {
            panic!("expected exec block");
        };
        assert_eq!(output.snapshot(), "authoritative hi");
    }

    fn runtime_metadata() -> RuntimeSessionMetadata {
        RuntimeSessionMetadata {
            updated_at_ms: 20,
            mode: "agent".into(),
            reasoning_effort: ReasoningEffort::Low,
            model: Some("model-a".into()),
            fast_mode: false,
        }
    }

    /// A store the test writes to directly, standing in for the persist actor.
    struct TestStore {
        _root: tempfile::TempDir,
        store: smelt_store::Store,
    }

    impl TestStore {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let store = smelt_store::Store::new(root.path());
            Self { _root: root, store }
        }

        fn commit(
            &self,
            save: &smelt_session::writer::SessionSave,
        ) -> smelt_session::writer::DurableSave {
            let head = self
                .store
                .writer(&save.identity.id)
                .unwrap()
                .commit(&save.identity, &save.commit)
                .unwrap();
            smelt_session::writer::DurableSave {
                seq: save.seq,
                head,
            }
        }

        /// What one full write of `session` and `transcript` stores, under a fresh id.
        fn reference(
            &self,
            session: &Session,
            transcript: &TranscriptDocument,
        ) -> (
            smelt_store::SessionState,
            Vec<HistoryItem>,
            Vec<smelt_store::StoredTranscriptBlock>,
        ) {
            let mut reference = session.clone();
            reference.id = "f".repeat(64);
            let mut commit = smelt_session::full_commit(&reference).unwrap();
            commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
                0,
                expected_records(transcript, &session.history),
            ));
            self.store
                .writer(&reference.id)
                .unwrap()
                .commit(&smelt_session::store_identity(&reference), &commit)
                .unwrap();
            let stored = self.stored(&reference.id);
            self.store.delete(&reference.id).unwrap();
            stored
        }

        fn stored(
            &self,
            id: &str,
        ) -> (
            smelt_store::SessionState,
            Vec<HistoryItem>,
            Vec<smelt_store::StoredTranscriptBlock>,
        ) {
            let reader = self.store.reader(id).unwrap();
            let state = reader.state().unwrap();
            let history = reader
                .history_range(0, state.head.history_len.get())
                .unwrap();
            let transcript = reader
                .transcript_range(0, state.head.transcript_record_count.get())
                .unwrap();
            (state, history, transcript)
        }
    }

    fn expected_records(
        transcript: &TranscriptDocument,
        history: &[HistoryItem],
    ) -> Vec<smelt_store::StoredTranscriptBlock> {
        transcript
            .history()
            .block_records_with_ids()
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let mut record = record.clone();
                // The store keeps only origins that name a history item of the block's kind.
                if let Some(BlockOrigin::History(origin)) = record.record.origin {
                    if !history.get(origin).is_some_and(|item| {
                        protocol::transcript_block_kind_matches_history_item(
                            record.record.block.kind(),
                            item,
                        )
                    }) {
                        record.record.origin = None;
                    }
                }
                smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
                    index,
                    record.block_id.get(),
                    &record.record,
                )
                .unwrap()
            })
            .collect()
    }

    /// The stored session matches one full write of the document, ignoring only
    /// the session id.
    fn assert_store_matches_document(store: &TestStore, document: &Document, context: &str) {
        let session = document.session();
        let (mut state, history, transcript) = store.stored(&session.id);
        let (mut expected, expected_history, expected_transcript) =
            store.reference(session, document.records());
        state.identity.id.clear();
        expected.identity.id.clear();
        assert_eq!(history, expected_history, "{context}: history");
        assert_eq!(transcript, expected_transcript, "{context}: transcript");
        assert_eq!(state, expected, "{context}: session state");
    }

    fn user_block(text: &str) -> Block {
        Block::User {
            text: text.into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }
    }

    fn apply_generated_mutation(document: &mut Document, state: u64, label: &str) {
        let history_len = document.history_len();
        match state % 7 {
            0 | 1 => {
                commit_request_item(
                    document,
                    HistoryItem::user(Content::text(label)),
                    Some(user_block(label)),
                );
            }
            2 => {
                document.apply_history(HistoryMutation::AppendItem {
                    item: HistoryItem::assistant(protocol::AssistantStep::terminal(
                        Some(Content::text(label)),
                        None,
                        Vec::new(),
                    )),
                });
            }
            3 => {
                apply_transcript(
                    document,
                    TranscriptMutation::AppendBlock {
                        block: Block::Text {
                            content: label.into(),
                        },
                    },
                );
            }
            4 => {
                document.apply_history(HistoryMutation::TruncateFrom {
                    index: (state as usize >> 8) % (history_len + 1),
                    user_turn_count: None,
                    identity: ContextTokenIdentity {
                        model: None,
                        api_base: None,
                        provider_type: None,
                    },
                });
            }
            5 => {
                document.apply_metadata(MetadataMutation::SetTitle {
                    title: label.into(),
                    slug: label.into(),
                    snapshot_history_len: history_len,
                });
            }
            _ => {
                document.apply_metadata(MetadataMutation::SetCwd {
                    cwd: format!("/tmp/{label}"),
                });
            }
        }
    }

    #[test]
    fn pipelined_saves_with_failures_converge_on_the_document() {
        for seed in 0..48_u64 {
            let store = TestStore::new();
            let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
            let mut queued: VecDeque<smelt_session::writer::SessionSave> = VecDeque::new();
            let mut writer_failed = false;
            let mut state = seed.wrapping_add(1);
            for step in 0..40 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let label = format!("{seed}:{step}");
                match (state >> 33) % 6 {
                    0..=2 => apply_generated_mutation(&mut document, state >> 3, &label),
                    3 => {
                        if let Some(save) = document.capture_save(runtime_metadata()).unwrap() {
                            queued.push_back(save);
                        }
                    }
                    4 => {
                        // The actor commits the oldest save, skipping ones that build
                        // on a failure until a resync arrives.
                        if let Some(save) = queued.pop_front() {
                            if writer_failed && !save.resync {
                                continue;
                            }
                            writer_failed = false;
                            let durable = store.commit(&save);
                            assert!(document.acknowledge(durable));
                        }
                    }
                    _ => {
                        if let Some(save) = queued.pop_front() {
                            if !writer_failed || save.resync {
                                writer_failed = true;
                                document.fail_save(save.seq);
                            }
                        }
                    }
                }
            }
            loop {
                if let Some(save) = document.capture_save(runtime_metadata()).unwrap() {
                    queued.push_back(save);
                }
                let Some(save) = queued.pop_front() else {
                    break;
                };
                if writer_failed && !save.resync {
                    continue;
                }
                writer_failed = false;
                let durable = store.commit(&save);
                document.acknowledge(durable);
            }
            assert!(!document.has_unsaved_work(), "seed {seed}");
            if store.store.exists(&document.session().id).unwrap() {
                assert_store_matches_document(&store, &document, &format!("seed {seed}"));
            }
        }
    }

    #[test]
    fn unchanged_document_captures_nothing() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        assert!(document.capture_save(runtime_metadata()).unwrap().is_none());
        apply_generated_mutation(&mut document, 0, "first");
        let save = document
            .capture_save(runtime_metadata())
            .unwrap()
            .expect("first change is captured");
        assert!(document.has_unsaved_work());
        assert!(!document.has_uncaptured_work());
        document.acknowledge(store.commit(&save));
        assert!(!document.has_unsaved_work());
        assert!(document.capture_save(runtime_metadata()).unwrap().is_none());
    }

    #[test]
    fn a_save_writes_only_the_changed_suffix() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        for index in 0..32 {
            apply_generated_mutation(&mut document, 0, &format!("user {index}"));
        }
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        document.acknowledge(store.commit(&save));

        apply_generated_mutation(&mut document, 0, "next");
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        let history = save.commit.history.as_ref().expect("history suffix");
        assert_eq!(history.start, 32);
        assert_eq!(history.items.len(), 1);
        let transcript = save.commit.transcript.as_ref().expect("transcript suffix");
        let written = transcript
            .ops
            .iter()
            .filter_map(|op| match op {
                smelt_store::TranscriptRecordOp::Put { idx, .. } => Some(*idx),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(written, [32]);
        assert!(
            save.commit.first_user_message.is_none(),
            "unchanged first message is not rewritten"
        );
        assert!(
            save.commit.checkpoint.is_none(),
            "unchanged checkpoint is not rewritten"
        );
        document.acknowledge(store.commit(&save));
        assert_store_matches_document(&store, &document, "suffix save");
    }

    #[test]
    fn a_failed_save_resyncs_everything_after_the_durable_head() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        apply_generated_mutation(&mut document, 0, "durable");
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        document.acknowledge(store.commit(&save));

        apply_generated_mutation(&mut document, 0, "lost");
        let lost = document.capture_save(runtime_metadata()).unwrap().unwrap();
        apply_generated_mutation(&mut document, 0, "queued after loss");
        let skipped = document.capture_save(runtime_metadata()).unwrap().unwrap();
        assert!(!skipped.resync);
        assert!(document.fail_save(lost.seq));
        assert!(!document.fail_save(skipped.seq), "one failure resyncs once");
        assert!(document.has_uncaptured_work());

        let resync = document.capture_save(runtime_metadata()).unwrap().unwrap();
        assert!(resync.resync);
        assert_eq!(resync.commit.history.as_ref().unwrap().start, 1);
        document.acknowledge(store.commit(&resync));
        assert!(!document.has_unsaved_work());
        assert_store_matches_document(&store, &document, "after resync");
    }
}
