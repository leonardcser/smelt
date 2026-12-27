//! The transcript as the records saved with the session.

use protocol::feed::{Find, Found, TranscriptUpdate, Wanted};
use protocol::HistoryItem;
use smelt_session::document::PageRead;
use smelt_session::history::SessionHistory;
use smelt_session::{RecordChanges, RecordLog, SessionStoreAddress};
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{
    BlockOrigin, CapturedRecordChanges, CapturedTranscriptBlockRecord, RecordShift,
    TranscriptBlockRecord,
};

use super::{Document, SessionTranscript};

impl RecordLog for SessionTranscript {
    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn revision(&self) -> u64 {
        self.history().record_change_generation()
    }

    fn is_empty(&self) -> bool {
        self.history().is_empty()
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
        history: &SessionHistory,
    ) -> Result<RecordChanges, String> {
        let changes = self.history_mut().capture_records(origins_rewritten_from);
        let generation = changes.generation;
        record_changes(changes, history).inspect_err(|_| self.abandon_capture(generation))
    }

    fn pending(
        &self,
        origins_rewritten_from: Option<usize>,
        history: &SessionHistory,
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
        if epoch == self.epoch {
            self.history_mut().acknowledge_records(generation);
            self.shed();
        }
    }

    fn fail(&mut self, epoch: u64) {
        if epoch == self.epoch {
            self.history_mut().fail_records();
        }
    }

    fn require_full_rewrite(&mut self) {
        self.history_mut().require_full_record_rewrite();
    }

    fn clear_changes(&mut self) {
        self.history_mut().clear_record_changes();
    }

    fn set_store(&mut self, store: Option<SessionStoreAddress>) {
        self.store = store;
    }

    fn feed_revision(&self) -> u64 {
        self.history().change_revision()
    }

    fn latest_entries(&self, bytes: usize) -> TranscriptUpdate {
        self.history().latest_entries(bytes)
    }

    fn entry_changes(&self, revision: u64) -> Option<TranscriptUpdate> {
        self.history().entry_changes(revision)
    }

    fn page(&self, wanted: Wanted, bytes: usize) -> PageRead {
        let page = self.history().page(wanted, bytes);
        let store = self.store.clone();
        Box::new(move || page.read(|| store?.reader().ok()))
    }
}

impl SessionTranscript {
    /// Finishes a search on a thread that may wait for storage. `None` when that
    /// can't be read now.
    pub(crate) fn find(
        &self,
        find: Find,
    ) -> impl FnOnce(&dyn Fn() -> bool) -> Option<Found> + Send + 'static {
        let read = self.history().find(find);
        let store = self.store.clone();
        move |is_over| read.read(|| store?.reader().ok(), is_over)
    }
}

/// `changes` as store operations: the shifts in order, then the puts.
fn record_changes(
    changes: CapturedRecordChanges,
    history: &SessionHistory,
) -> Result<RecordChanges, String> {
    use smelt_store::TranscriptRecordOp;
    let row = |record: CapturedTranscriptBlockRecord| {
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
        record.to_stored().map_err(|error| error.to_string())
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
                record: row(*record)?,
            },
            RecordShift::Remove { idx } => TranscriptRecordOp::Remove { idx: idx as u64 },
            RecordShift::Truncate { len } => TranscriptRecordOp::Truncate { len: len as u64 },
        });
    }
    for (idx, record) in changes.puts {
        ops.push(TranscriptRecordOp::Put {
            idx: idx as u64,
            record: row(record)?,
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
    history: &SessionHistory,
) -> bool {
    let BlockOrigin::History(index) = origin else {
        return true;
    };
    index < history.len()
        && history.item(index).is_none_or(|item| {
            protocol::transcript_block_kind_matches_history_item(record.block.kind(), item)
        })
}

/// The end of a conversation, where a fork of it goes on.
pub struct ForkPoint {
    history_len: usize,
    transcript: Transcript,
}

impl ForkPoint {
    pub fn at_end(document: &Document) -> Self {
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
            smelt_core::history_blocks::push_history_item(&mut self.transcript, lua, index, item);
        }
        self.transcript
            .history
            .stored_rows()
            .map_err(|error| error.to_string())
    }
}
