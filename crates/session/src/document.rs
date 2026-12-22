//! The canonical session document: the session, where its history lives, and
//! the save bookkeeping that turns its changes into store commits.
//!
//! Transcript records are saved with the session when the frontend keeps
//! them. They plug in through [`RecordLog`]; a frontend without a transcript
//! uses [`NoRecords`].

use std::collections::VecDeque;

use protocol::{HistoryItem, ReasoningEffort, TokenUsage, TurnMeta};

use super::{ContextCheckpoint, ContextTokenIdentity, Session, SessionStoreAddress};
use crate::context_estimate::PrepareContextEstimate;
use crate::live::{HistoryNavigation, HistoryRead, LiveSession, ModelHistoryRead};

/// The transcript records saved with a session.
pub trait RecordLog {
    /// Changes when the records are replaced whole; acknowledgements for
    /// captures of an earlier epoch no longer apply.
    fn epoch(&self) -> u64;
    fn is_empty(&self) -> bool;
    fn record_count(&self) -> usize;
    /// Whether some change is not captured into a save yet.
    fn has_changes(&self) -> bool;
    /// Whether every change is durable.
    fn durable(&self) -> bool;
    /// Takes the changes since the previous capture, saved with `history`.
    /// Records whose origin is history item `origins_rewritten_from` or later
    /// are written again. A capture that fails leaves its changes in place.
    fn capture(
        &mut self,
        origins_rewritten_from: Option<usize>,
        history: HistoryView<'_>,
    ) -> Result<RecordChanges, String>;
    /// The changes the next capture would take, leaving them in place.
    fn pending(
        &self,
        origins_rewritten_from: Option<usize>,
        history: HistoryView<'_>,
    ) -> Result<RecordChanges, String>;
    /// The latest capture, `generation`, was never sent.
    fn abandon_capture(&mut self, generation: u64);
    /// Every capture of `epoch` through `generation` is durable.
    fn acknowledge(&mut self, epoch: u64, generation: u64);
    /// The captures of `epoch` that are not durable yet were dropped.
    fn fail(&mut self, epoch: u64);
    /// The next capture writes every record: the store holds none of them.
    fn require_full_rewrite(&mut self);
    /// Treats every record as durable.
    fn clear_changes(&mut self);
    /// The store the records are read back from, if any.
    fn set_store(&mut self, store: Option<SessionStoreAddress>);
}

/// Record changes captured for one save.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordChanges {
    /// The capture they belong to.
    pub generation: u64,
    pub ops: smelt_store::TranscriptRecordChanges,
}

/// The records of a frontend that keeps no transcript. Records another
/// frontend stored stop matching once history they do not show is saved, so
/// that save drops them; a frontend with a transcript then rebuilds it from
/// the history.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRecords {
    /// Records the store holds once every capture is durable.
    stored: usize,
    /// Records the store holds durably.
    durable: usize,
    /// The capture that drops the stored records, until it is durable.
    dropping: Option<u64>,
    generation: u64,
}

impl NoRecords {
    /// The store holds `count` records another frontend wrote.
    pub fn stored(count: usize) -> Self {
        Self {
            stored: count,
            durable: count,
            ..Self::default()
        }
    }

    fn drop_stored(&self, origins_rewritten_from: Option<usize>) -> bool {
        origins_rewritten_from.is_some() && self.stored > 0
    }

    fn dropped(&self, generation: u64) -> RecordChanges {
        RecordChanges {
            generation,
            ops: smelt_store::TranscriptRecordChanges {
                ops: vec![smelt_store::TranscriptRecordOp::Truncate { len: 0 }],
            },
        }
    }
}

impl RecordLog for NoRecords {
    fn epoch(&self) -> u64 {
        0
    }
    fn is_empty(&self) -> bool {
        self.stored == 0
    }
    fn record_count(&self) -> usize {
        self.stored
    }
    fn has_changes(&self) -> bool {
        false
    }
    fn durable(&self) -> bool {
        self.dropping.is_none()
    }
    fn capture(
        &mut self,
        origins_rewritten_from: Option<usize>,
        _: HistoryView<'_>,
    ) -> Result<RecordChanges, String> {
        if !self.drop_stored(origins_rewritten_from) {
            return Ok(RecordChanges {
                generation: self.generation,
                ..Default::default()
            });
        }
        self.generation += 1;
        self.stored = 0;
        self.dropping = Some(self.generation);
        Ok(self.dropped(self.generation))
    }
    fn pending(
        &self,
        origins_rewritten_from: Option<usize>,
        _: HistoryView<'_>,
    ) -> Result<RecordChanges, String> {
        Ok(if self.drop_stored(origins_rewritten_from) {
            self.dropped(self.generation + 1)
        } else {
            RecordChanges {
                generation: self.generation,
                ..Default::default()
            }
        })
    }
    fn abandon_capture(&mut self, generation: u64) {
        if self.dropping == Some(generation) {
            self.fail(0);
        }
    }
    fn acknowledge(&mut self, _: u64, generation: u64) {
        if self.dropping.is_some_and(|dropping| dropping <= generation) {
            self.durable = 0;
            self.dropping = None;
        }
    }
    fn fail(&mut self, _: u64) {
        if self.dropping.take().is_some() {
            self.stored = self.durable;
        }
    }
    fn require_full_rewrite(&mut self) {}
    fn clear_changes(&mut self) {
        self.dropping = None;
        self.durable = self.stored;
    }
    fn set_store(&mut self, _: Option<SessionStoreAddress>) {}
}

/// Save bookkeeping: what changed, what was captured for saving, and what is durable.
///
/// Every capture holds only the changes since the previous one. Saves reach the store
/// in capture order, so the store head after a capture is known when it is taken.
#[derive(Debug, Default)]
struct DocumentChanges {
    /// Bumped by every change that needs saving.
    current: u64,
    /// `current` when the last save was captured.
    captured: u64,
    /// `current` of the last durable save.
    durable: u64,
    /// Sequence number of the last captured save.
    seq: u64,
    /// Store head once every captured save is durable.
    captured_head: smelt_store::StoreHead,
    durable_head: smelt_store::StoreHead,
    history_dirty_from: Option<usize>,
    /// A save failed: the next capture rewrites everything after the durable head.
    resync: bool,
    in_flight: VecDeque<InFlightSave>,
    /// Last captured values, so unchanged ones are not written again.
    first_user_message: Option<Option<std::sync::Arc<str>>>,
    checkpoint: Option<Option<serde_json::Value>>,
}

#[derive(Clone, Copy, Debug)]
struct InFlightSave {
    seq: u64,
    generation: u64,
    /// Where the save's history suffix starts, if it has one.
    history_start: Option<usize>,
    records: RecordCapture,
}

/// The record capture a save holds: the record epoch it came from and its
/// capture generation there.
#[derive(Clone, Copy, Debug)]
struct RecordCapture {
    epoch: u64,
    generation: u64,
}

impl DocumentChanges {
    fn new(head: smelt_store::StoreHead) -> Self {
        Self {
            captured_head: head,
            durable_head: head,
            ..Self::default()
        }
    }

    fn record(&mut self, history_dirty_from: Option<usize>) {
        self.current += 1;
        if let Some(index) = history_dirty_from {
            self.mark_history_dirty_from(index);
        }
    }

    fn mark_history_dirty_from(&mut self, index: usize) {
        self.history_dirty_from = Some(self.history_dirty_from.map_or(index, |i| i.min(index)));
    }

    /// The store copy at `head` is stale: the next capture rewrites the session.
    fn rewrite_all(&mut self, head: smelt_store::StoreHead) {
        *self = Self {
            current: 1,
            seq: self.seq,
            history_dirty_from: Some(0),
            resync: true,
            ..Self::new(head)
        };
    }
}

/// One session's canonical state and its save bookkeeping.
pub struct SessionDocument<R> {
    session: Session,
    records: R,
    /// The history when it lives in the store, with its recent suffix in memory.
    live_session: Option<LiveSession>,
    /// Navigation over `session.history` while there is no live session.
    navigation: HistoryNavigation,
    /// The store the history moves into once a save is durable, as for a
    /// session started here. Without one it stays in memory.
    history_store: Option<SessionStoreAddress>,
    changes: DocumentChanges,
    tracking: bool,
}

impl<R: RecordLog> SessionDocument<R> {
    /// A document for `session`, saved to `store`.
    pub fn new(session: Session, mut records: R, store: Option<SessionStoreAddress>) -> Self {
        records.set_store(store.clone());
        Self {
            navigation: HistoryNavigation::from_history(&session.history),
            session,
            records,
            live_session: None,
            history_store: store,
            changes: DocumentChanges::default(),
            tracking: true,
        }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The session, for changes that need no saving or are saved by a
    /// later tracked change.
    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn records(&self) -> &R {
        &self.records
    }

    pub fn records_mut(&mut self) -> &mut R {
        &mut self.records
    }

    /// Replaces the session, keeping its history in memory.
    pub fn replace_session(&mut self, session: Session) {
        self.session = session;
        self.clear_live_session();
    }

    /// Binds the session to `store`: its records read from it, and its history
    /// moves into it once a save is durable.
    pub fn set_store(&mut self, store: Option<SessionStoreAddress>) {
        self.records.set_store(store.clone());
        self.history_store = store;
    }

    /// Changes are tracked for saving only while the session may be saved.
    pub fn set_change_tracking(&mut self, enabled: bool) {
        self.tracking = enabled;
    }

    /// Records a change that needs saving, made outside the document's own
    /// mutations, such as to its records.
    pub fn record_change(&mut self) {
        if self.tracking {
            self.changes.record(None);
        }
    }

    fn track(&mut self, change: &DocumentChange) {
        if self.tracking && (change.session_dirty || change.history_dirty_from.is_some()) {
            self.changes.record(change.history_dirty_from);
        }
    }

    // History reads.

    pub fn live_session(&self) -> Option<&LiveSession> {
        self.live_session.as_ref()
    }

    pub fn clear_live_session(&mut self) {
        self.live_session = None;
        self.navigation = HistoryNavigation::from_history(&self.session.history);
    }

    pub fn navigation(&self) -> &HistoryNavigation {
        self.live_session
            .as_ref()
            .map_or(&self.navigation, LiveSession::navigation)
    }

    fn history(&self) -> HistoryView<'_> {
        HistoryView::new(self.live_session.as_ref(), &self.session.history)
    }

    pub fn history_len(&self) -> usize {
        self.history().len()
    }

    pub fn history_is_empty(&self) -> bool {
        self.history_len() == 0
    }

    pub fn history_range(&self, range: std::ops::Range<usize>) -> Result<Vec<HistoryItem>, String> {
        self.history().range(range)
    }

    pub fn history_range_read(&self, range: std::ops::Range<usize>) -> HistoryRead {
        if let Some(live) = &self.live_session {
            return live.history_range_read(range);
        }
        let end = range.end.min(self.session.history.len());
        let start = range.start.min(end);
        HistoryRead::loaded(self.session.history[start..end].to_vec())
    }

    pub fn history_tail_read(
        &self,
        max_items: usize,
        max_bytes: Option<usize>,
    ) -> Result<HistoryRead, String> {
        if let Some(live) = &self.live_session {
            return live.history_tail_read(max_items, max_bytes);
        }
        crate::live::bounded_history_tail(&self.session.history, max_items, max_bytes)
            .map(HistoryRead::loaded)
    }

    pub fn mode_at_history_boundary(&self, index: usize) -> Result<protocol::AgentMode, String> {
        let fallback = self.session.mode.as_deref().unwrap_or("read");
        let mode = match &self.live_session {
            Some(live) => live.effective_mode_at(index, fallback)?,
            None => protocol::effective_mode_at(&self.session.history, index, fallback).to_owned(),
        };
        Ok(protocol::AgentMode::parse(&mode).unwrap_or_else(protocol::AgentMode::read))
    }

    pub fn user_turn_count_before(&self, index: usize) -> Result<usize, String> {
        match &self.live_session {
            Some(live) => live.user_turn_count_before(index),
            None => Ok(self
                .navigation
                .user_turn_count_before(index.min(self.session.history.len()))),
        }
    }

    /// The model context; stored items are read by request preparation.
    pub fn model_history_read(&self) -> ModelHistoryRead {
        let checkpoint = self.session.checkpoint.as_ref();
        if let Some(live) = &self.live_session {
            return live.model_history_read(checkpoint);
        }
        ModelHistoryRead::loaded(
            self.session.history.clone(),
            checkpoint.map(|checkpoint| checkpoint.summary.clone()),
            checkpoint.map_or(0, |checkpoint| checkpoint.first_live_index),
        )
    }

    /// The messages the next request sends: the checkpoint summary, then the
    /// history since it.
    pub fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.model_history_read()
            .read()
            .map(|source| protocol::history_to_messages(&source.items))
    }

    /// Installs a model-context checkpoint whose live tail starts at the
    /// 1-based `first_live_message_index` of [`Self::model_messages`], and
    /// records the advisory token estimate of the context after it. Returns
    /// whether one was installed: `false` when the boundary is a no-op.
    pub fn install_context_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> Result<bool, String> {
        let mutation = match &self.live_session {
            Some(live) => {
                if summary.trim().is_empty() || live.is_empty() {
                    return Ok(false);
                }
                let Some(first_live_index) = live.first_live_history_index_for_model_message(
                    self.session.checkpoint.as_ref(),
                    first_live_message_index,
                )?
                else {
                    return Ok(false);
                };
                TurnStateMutation::InstallCheckpointAtHistoryIndex {
                    kind,
                    summary,
                    first_live_index,
                    tokens_before,
                    history_len: live.history_len(),
                }
            }
            None => TurnStateMutation::InstallCheckpoint {
                kind,
                summary,
                first_live_message_index,
                tokens_before,
            },
        };
        if !self.apply_turn_state(mutation).applied {
            return Ok(false);
        }
        // The estimate is advisory: without it, the next request reports real usage.
        if let Ok(messages) = self.model_messages() {
            self.apply_turn_state(TurnStateMutation::SetCheckpointTokensAfterEstimate {
                tokens: super::estimate_message_tokens(&messages),
                history_len: self.history_len(),
            });
        }
        Ok(true)
    }

    /// The context the next request takes: the latest provider reading on
    /// `identity`'s model, or else the checkpoint estimate, plus the history
    /// since. Without either, or when too much history follows, it is the
    /// whole request's `estimated_tokens`.
    pub fn context_estimate(
        &self,
        identity: &ContextTokenIdentity,
        estimated_tokens: u32,
    ) -> Result<PrepareContextEstimate, String> {
        let session = &self.session;
        let current = self.history_len();
        let checkpoint = session.checkpoint.as_ref().and_then(|checkpoint| {
            checkpoint
                .tokens_after_estimate
                .map(|tokens| (tokens, checkpoint.tokens_after_estimate_history_len))
        });
        let base = session
            .context_tokens_history_len
            .or_else(|| checkpoint.and_then(|(_, len)| len))
            .unwrap_or(current);
        if current.saturating_sub(base) > crate::context_estimate::HISTORY_DELTA_MAX_ITEMS {
            return Ok(PrepareContextEstimate::full_request(
                estimated_tokens,
                current,
            ));
        }
        let delta = if base < current {
            self.history_range(base..current)?
        } else {
            Vec::new()
        };
        Ok(PrepareContextEstimate::from_history_delta(
            session.context_tokens_for(identity),
            session.context_tokens_history_len,
            checkpoint,
            current,
            &delta,
            estimated_tokens,
        ))
    }

    pub fn plan_history_append(
        &self,
        append: &protocol::HistoryAppend,
    ) -> Result<protocol::HistoryAppendPlan, String> {
        match &self.live_session {
            Some(live) => live.plan_history_append(append),
            None => protocol::plan_history_append(self.session.history.as_slice(), append)
                .map_err(|never| match never {}),
        }
    }

    // Mutations.

    /// Records that turn `turn_id` started; numbering continues after it.
    pub fn record_started_turn(&mut self, turn_id: u64) {
        self.session.last_turn_id = self.session.last_turn_id.max(turn_id);
    }

    /// Applies `append` as its policy plans it: pushed, coalesced with the
    /// last item, or skipped when the history already says the same.
    pub fn apply_history_append(
        &mut self,
        append: &protocol::HistoryAppend,
        identity: ContextTokenIdentity,
    ) -> Result<protocol::HistoryAppendResult, String> {
        use protocol::HistoryAppendPlan;

        let plan = self.plan_history_append(append)?;
        if plan == HistoryAppendPlan::Unchanged {
            return Ok(plan.result());
        }
        if plan != HistoryAppendPlan::Push {
            let index = self
                .history_len()
                .checked_sub(1)
                .ok_or("tail history mutation requires an existing item")?;
            let user_turn_count = self.user_turn_count_before(index)?;
            self.apply_history(HistoryMutation::TruncateFrom {
                index,
                user_turn_count: Some(user_turn_count),
                identity,
            });
        }
        if plan != HistoryAppendPlan::RemoveLast {
            self.apply_history(HistoryMutation::AppendItem {
                item: append.item.clone(),
            });
        }
        Ok(plan.result())
    }

    pub fn apply_history(&mut self, mutation: HistoryMutation) -> DocumentChange {
        let change = apply_history(&mut self.session, self.live_session.as_mut(), mutation);
        if self.live_session.is_none() {
            if let Some(start) = change.history_dirty_from {
                self.navigation.truncate(start);
                for (offset, item) in self
                    .session
                    .history
                    .get(start..)
                    .unwrap_or(&[])
                    .iter()
                    .enumerate()
                {
                    self.navigation.append(start + offset, item);
                }
            }
        }
        self.track(&change);
        change
    }

    /// Makes the history from `first_index` on equal to `items`. Items both
    /// already share stay; the history is rewritten from the first that differs.
    pub fn replace_history_from(
        &mut self,
        first_index: usize,
        items: Vec<HistoryItem>,
        identity: ContextTokenIdentity,
    ) -> Result<HistorySplice, String> {
        let current_len = self.history_len();
        if first_index > current_len {
            return Err(format!(
                "history update starts at {first_index}, past its length {current_len}"
            ));
        }
        let overlap = items.len().min(current_len - first_index);
        let existing = self.history_range(first_index..first_index + overlap)?;
        let common = existing
            .iter()
            .zip(&items)
            .take_while(|(existing, item)| existing == item)
            .count();
        let first_changed = first_index + common;
        let changed = first_changed < current_len || common < items.len();
        if changed {
            let user_turn_count = self.user_turn_count_before(first_changed)?;
            self.apply_history(HistoryMutation::TruncateFrom {
                index: first_changed,
                user_turn_count: Some(user_turn_count),
                identity,
            });
            for item in items.into_iter().skip(common) {
                self.apply_history(HistoryMutation::AppendItem { item });
            }
        }
        Ok(HistorySplice {
            first_changed,
            changed,
        })
    }

    pub fn apply_usage(&mut self, mutation: UsageMutation) -> DocumentChange {
        let change = apply_usage(&mut self.session, mutation);
        self.track(&change);
        change
    }

    pub fn apply_metadata(&mut self, mutation: MetadataMutation) -> DocumentChange {
        let change = apply_metadata(&mut self.session, mutation);
        self.track(&change);
        change
    }

    pub fn apply_turn_state(&mut self, mutation: TurnStateMutation) -> DocumentChange {
        let change = apply_turn_state(&mut self.session, mutation);
        self.track(&change);
        change
    }

    /// Drops a token baseline taken on another model, without saving: a
    /// loaded session keeps its stored baseline until the next change.
    pub fn clear_token_baseline_for_loaded_model(&mut self, identity: ContextTokenIdentity) {
        apply_usage(
            &mut self.session,
            UsageMutation::ClearTokenBaselineIfMismatched { identity },
        );
    }

    // Save state.

    /// Whether some change is not durable yet.
    pub fn has_unsaved_work(&self) -> bool {
        self.changes.current > self.changes.durable
            || self.changes.resync
            || !self.records.durable()
    }

    /// Whether some change is not captured into a save yet.
    pub fn has_uncaptured_work(&self) -> bool {
        self.changes.current > self.changes.captured
            || self.changes.resync
            || self.records.has_changes()
    }

    pub fn records_persisted(&self) -> bool {
        self.records.durable() && self.changes.in_flight.is_empty() && !self.changes.resync
    }

    pub fn durable_head(&self) -> smelt_store::StoreHead {
        self.changes.durable_head
    }

    /// Advances with every change that needs saving.
    pub fn revision(&self) -> u64 {
        self.changes.current
    }

    /// The store holds nothing of this session: the next save writes all of it.
    pub fn mark_session_unpersisted(&mut self) {
        self.changes.rewrite_all(smelt_store::StoreHead::default());
        self.records.require_full_rewrite();
    }

    /// The records were replaced; `persisted` says whether the store holds them.
    pub fn install_materialized_records(&mut self, persisted: bool) {
        if persisted {
            self.records.clear_changes();
        } else {
            self.records.require_full_rewrite();
        }
    }

    /// Installs a session whose store copy at `store_head` the next save
    /// rewrites. Its history stays in memory.
    pub fn install_loaded_full_session(&mut self, store_head: smelt_store::StoreHead) {
        self.live_session = None;
        self.history_store = None;
        self.changes.rewrite_all(store_head);
        self.records.require_full_rewrite();
    }

    /// Installs a session the store holds at `store_head`. Its history lives
    /// in `live_session`, or in the session when there is none.
    pub fn install_stored_history(
        &mut self,
        live_session: Option<LiveSession>,
        store_head: smelt_store::StoreHead,
    ) {
        debug_assert_eq!(
            store_head.history_len.as_usize(),
            live_session
                .as_ref()
                .map_or(self.session.history.len(), LiveSession::history_len)
        );
        self.navigation = match live_session {
            Some(_) => HistoryNavigation::default(),
            None => HistoryNavigation::from_history(&self.session.history),
        };
        self.live_session = live_session;
        self.changes = DocumentChanges::new(store_head);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn install_live_session_for_test(&mut self, live_session: LiveSession) {
        self.live_session = Some(live_session);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn set_history_resave_from_for_test(&mut self, history_index: usize) {
        self.changes.current += 1;
        self.changes.mark_history_dirty_from(history_index);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn dirty_history_from_for_test(&self) -> Option<usize> {
        self.changes.history_dirty_from
    }

    /// Captures every change since the previous capture as one save.
    pub fn capture_save(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<Option<super::writer::SessionSave>, String> {
        let _perf = smelt_perf::perf::begin("session:capture_save");
        if !self.has_uncaptured_work() {
            return Ok(None);
        }
        if self.changes.captured_head == smelt_store::StoreHead::default()
            && self.history_len() == 0
            && self.records.is_empty()
        {
            return Ok(None);
        }
        let change = apply_metadata(&mut self.session, metadata.into_mutation());
        if change.session_dirty {
            self.changes.record(None);
        }
        if let Some(live) = &self.live_session {
            smelt_perf::perf::record_value(
                "live_session:suffix_items",
                live.live_suffix_len() as u64,
            );
        }
        let resync = self.changes.resync;
        let base = if resync {
            self.changes.durable_head
        } else {
            self.changes.captured_head
        };
        let history = HistoryView::new(self.live_session.as_ref(), &self.session.history);
        let history_len = history.len();
        let suffix = capture_suffix(
            RecordAccess::Take(&mut self.records),
            history,
            base,
            self.changes.history_dirty_from,
        )?;
        let records = RecordCapture {
            epoch: self.records.epoch(),
            generation: suffix.record_generation,
        };

        let session = &mut self.session;
        if resync {
            session.turn_metas.mark_all_dirty();
            session.metadata_snapshots.mark_all_dirty();
            session.context_snapshots.mark_all_dirty();
            session.checkpoint_events.mark_all_dirty();
        }
        let first_user_message = Some(session.first_user_message.clone());
        let history_start = suffix
            .history
            .as_ref()
            .map(|history| history.start as usize);
        let head = suffix.head;
        let previous = &self.changes;
        let built = (|| -> Result<_, String> {
            let encode = |error: serde_json::Error| format!("encode session rows: {error}");
            let checkpoint = Some(
                super::store_checkpoint(session.checkpoint.as_ref(), history_len)
                    .map_err(|error| error.to_string())?,
            );
            let commit = smelt_store::SessionCommit {
                metadata: super::store_metadata(session).map_err(|error| error.to_string())?,
                first_user_message: (resync || first_user_message != previous.first_user_message)
                    .then(|| {
                        first_user_message
                            .clone()
                            .flatten()
                            .map(|text| text.to_string())
                    }),
                checkpoint: (resync || checkpoint != previous.checkpoint)
                    .then(|| checkpoint.clone().flatten()),
                history: suffix.history,
                turn_metas: session.turn_metas.take_changes().map_err(encode)?,
                metadata_snapshots: session.metadata_snapshots.take_changes().map_err(encode)?,
                context_snapshots: session.context_snapshots.take_changes().map_err(encode)?,
                checkpoint_events: session.checkpoint_events.take_changes().map_err(encode)?,
                transcript: suffix.transcript,
            };
            Ok((commit, checkpoint))
        })();
        // The record changes were taken above; a capture that fails gives
        // them back to the next one.
        let (commit, checkpoint) =
            built.inspect_err(|_| self.records.abandon_capture(records.generation))?;

        let changes = &mut self.changes;
        changes.seq += 1;
        changes.captured = changes.current;
        changes.captured_head = head;
        changes.history_dirty_from = None;
        changes.resync = false;
        changes.first_user_message = first_user_message;
        changes.checkpoint = checkpoint;
        changes.in_flight.push_back(InFlightSave {
            seq: changes.seq,
            generation: changes.current,
            history_start,
            records,
        });
        Ok(Some(super::writer::SessionSave {
            seq: changes.seq,
            resync,
            identity: super::store_identity(&self.session),
            commit,
        }))
    }

    /// Snapshots a fork of what this session shows, without taking changes
    /// from it. The store has to hold every submitted save before the fork is
    /// created. The fork worker encodes the metadata, which can include large
    /// checkpoint archives.
    pub(super) fn capture_fork(
        &self,
        pid: u32,
        metadata: RuntimeSessionMetadata,
    ) -> Result<SessionFork, String> {
        let _perf = smelt_perf::perf::begin("session:capture_fork_commit");
        let base = self.changes.captured_head;
        let mut session = self.session.fork_with_history(pid, Vec::new());
        if base == smelt_store::StoreHead::default() {
            session.parent_id = None;
        }
        apply_metadata(&mut session, metadata.into_mutation());
        let suffix = capture_suffix(
            RecordAccess::Peek(&self.records),
            self.history(),
            base,
            self.changes.history_dirty_from,
        )?;
        Ok(SessionFork { session, suffix })
    }

    /// Applies the store's report that every save through `durable.seq` is durable.
    /// Memory then keeps only history that is not durable yet.
    pub fn acknowledge(&mut self, durable: super::writer::DurableSave) -> bool {
        let mut acknowledged = None;
        while let Some(save) = self
            .changes
            .in_flight
            .front()
            .copied()
            .filter(|save| save.seq <= durable.seq)
        {
            self.changes.in_flight.pop_front();
            self.records
                .acknowledge(save.records.epoch, save.records.generation);
            acknowledged = Some(save);
        }
        let Some(save) = acknowledged else {
            return false;
        };
        self.changes.durable = save.generation;
        self.changes.durable_head = durable.head;
        if !self.changes.in_flight.is_empty() {
            return true;
        }
        debug_assert_eq!(durable.head, self.changes.captured_head);
        self.adopt_stored_history();
        if let Some(live) = self.live_session.as_mut() {
            let keep_from = durable
                .head
                .history_len
                .as_usize()
                .min(self.changes.history_dirty_from.unwrap_or(usize::MAX));
            live.release_before(keep_from);
        }
        true
    }

    /// Moves the history of a session that now exists in the store into a
    /// store-backed live session, like a resumed one, so durable items can leave memory.
    fn adopt_stored_history(&mut self) {
        if self.live_session.is_some() {
            return;
        }
        let Some(address) = self
            .history_store
            .as_ref()
            .filter(|address| address.session_id == self.session.id)
            .cloned()
        else {
            return;
        };
        let mut live = LiveSession::from_store(address, 0, 0);
        for item in std::mem::take(&mut self.session.history) {
            live.append_history(item);
        }
        self.navigation = HistoryNavigation::default();
        self.live_session = Some(live);
    }

    /// Every save in flight was dropped: rewrite everything after the durable head.
    pub fn fail_all_in_flight(&mut self) {
        self.fail_save(u64::MAX);
    }

    /// Saves from `seq` on were dropped: rewrite everything after the durable head.
    /// Returns false when this failure was already handled.
    pub fn fail_save(&mut self, seq: u64) -> bool {
        let changes = &mut self.changes;
        if changes.in_flight.front().is_none_or(|save| save.seq > seq) {
            return false;
        }
        let failed: Vec<_> = changes.in_flight.drain(..).collect();
        // Only the current records replay; earlier ones were replaced whole.
        let epoch = self.records.epoch();
        if failed.iter().any(|save| save.records.epoch == epoch) {
            self.records.fail(epoch);
        }
        changes.resync = true;
        changes.captured_head = changes.durable_head;
        let history_start = failed
            .iter()
            .filter_map(|save| save.history_start)
            .min()
            .unwrap_or(usize::MAX);
        changes.mark_history_dirty_from(
            history_start.min(changes.durable_head.history_len.as_usize()),
        );
        changes.first_user_message = None;
        changes.checkpoint = None;
        true
    }

    /// Ephemeral sessions are never saved; treat every change as durable.
    pub fn mark_ephemeral_persisted(&mut self, metadata: RuntimeSessionMetadata) {
        apply_metadata(&mut self.session, metadata.into_mutation());
        let changes = &mut self.changes;
        changes.captured = changes.current;
        changes.durable = changes.current;
        changes.history_dirty_from = None;
        changes.resync = false;
        self.records.clear_changes();
    }
}

/// Whether a capture takes the record changes or only reads them.
enum RecordAccess<'a, R> {
    Take(&'a mut R),
    Peek(&'a R),
}

impl<R: RecordLog> RecordAccess<'_, R> {
    fn records(&self) -> &R {
        match self {
            Self::Take(records) => records,
            Self::Peek(records) => records,
        }
    }
}

/// What a fork adds to the conversation it copies.
#[derive(Default)]
pub struct ForkAddition {
    /// Replaces the title of the copied session.
    pub title: Option<String>,
    pub history: Vec<HistoryItem>,
    /// The transcript that shows `history`.
    pub transcript: Vec<smelt_store::StoredTranscriptBlock>,
}

/// A new session: a copy of its parent, or nothing when the store holds no
/// parent, plus the changes in `suffix`. Can be passed to a worker without the
/// live document or its writer.
pub(super) struct SessionFork {
    session: Session,
    suffix: CapturedSuffix,
}

impl SessionFork {
    /// Appends `addition` to the forked conversation.
    pub(super) fn add(&mut self, addition: ForkAddition) {
        let Self { session, suffix } = self;
        if let Some(title) = addition.title {
            session.slug = Some(smelt_text::slugify(&title));
            session.title = Some(title);
        }
        if session.first_user_message.is_none() {
            session.first_user_message = addition.history.iter().find_map(naming_text);
        }
        let head = suffix.head;
        let history_len = head.history_len.get() + addition.history.len() as u64;
        let record_count = head.transcript_record_count.get() + addition.transcript.len() as u64;
        suffix
            .history
            .get_or_insert_with(|| smelt_store::HistorySuffix {
                start: head.history_len.get(),
                items: Vec::new(),
            })
            .items
            .extend(addition.history);
        suffix.transcript.get_or_insert_default().ops.extend(
            smelt_store::TranscriptRecordChanges::replace_from(
                head.transcript_record_count.get(),
                addition.transcript,
            )
            .ops,
        );
        suffix.head = smelt_store::StoreHead {
            history_len: smelt_store::HistoryLen::new(history_len),
            transcript_record_count: smelt_store::TranscriptRecordCount::new(record_count),
        };
    }

    /// Stores the new session and returns its id.
    pub(super) fn create(self, sessions: &super::SessionStorage) -> Result<String, String> {
        let store = sessions.store();
        let id = self.session.id.clone();
        let parent = self.session.parent_id.clone();
        let created_at = self.session.created_at_ms.min(i64::MAX as u64) as i64;
        let (identity, commit) = self.into_save()?;
        if let Some(parent) = &parent {
            store
                .fork(parent, &id, created_at)
                .map_err(|error| format!("failed to fork session store: {error}"))?;
        }
        let saved = store
            .writer(&id)
            .and_then(|mut writer| writer.commit(&identity, &commit));
        let Err(error) = saved else {
            return Ok(id);
        };
        let error = format!("failed to preserve fork state: {error}");
        if parent.is_some() {
            store.delete(&id).map_err(|cleanup| {
                format!("{error}; failed to remove incomplete fork: {cleanup}")
            })?;
        }
        Err(error)
    }

    fn into_save(
        self,
    ) -> Result<(smelt_store::SessionIdentity, smelt_store::SessionCommit), String> {
        let Self { session, suffix } = self;
        let mut commit = super::full_commit(&session).map_err(|error| error.to_string())?;
        commit.checkpoint = Some(
            super::store_checkpoint(
                session.checkpoint.as_ref(),
                suffix.head.history_len.as_usize(),
            )
            .map_err(|error| error.to_string())?,
        );
        commit.history = suffix.history;
        commit.transcript = suffix.transcript;
        Ok((super::store_identity(&session), commit))
    }
}

struct CapturedSuffix {
    history: Option<smelt_store::HistorySuffix>,
    transcript: Option<smelt_store::TranscriptRecordChanges>,
    record_generation: u64,
    head: smelt_store::StoreHead,
}

fn capture_suffix<R: RecordLog>(
    mut records: RecordAccess<'_, R>,
    source_history: HistoryView<'_>,
    base: smelt_store::StoreHead,
    history_dirty_from: Option<usize>,
) -> Result<CapturedSuffix, String> {
    let history_len = source_history.len();
    let base_history_len = base.history_len.as_usize();
    let history_start = history_dirty_from
        .map_or(base_history_len, |dirty| dirty.min(base_history_len))
        .min(history_len);
    let history = (history_start < history_len || history_len != base_history_len)
        .then(|| {
            Ok::<_, String>(smelt_store::HistorySuffix {
                start: history_start as u64,
                items: source_history.range(history_start..history_len)?,
            })
        })
        .transpose()?;

    // A record's stored origin depends on the history saved with it, so records
    // that point into a rewritten history suffix are written again.
    let origins_rewritten_from = history.as_ref().map(|suffix| suffix.start as usize);
    let changes = match &mut records {
        RecordAccess::Take(records) => records.capture(origins_rewritten_from, source_history),
        RecordAccess::Peek(records) => records.pending(origins_rewritten_from, source_history),
    }
    .map_err(|error| format!("encode transcript records: {error}"))?;
    let record_generation = changes.generation;
    let transcript = (!changes.ops.is_empty()).then_some(changes.ops);
    Ok(CapturedSuffix {
        history,
        transcript,
        record_generation,
        head: smelt_store::StoreHead {
            history_len: history_len.into(),
            transcript_record_count: records.records().record_count().into(),
        },
    })
}

/// The history a save writes: in memory, or a live session whose durable
/// prefix stays in the store.
#[derive(Clone, Copy)]
pub enum HistoryView<'a> {
    Materialized(&'a [HistoryItem]),
    StoreBacked(&'a LiveSession),
}

impl<'a> HistoryView<'a> {
    fn new(live_session: Option<&'a LiveSession>, session_history: &'a [HistoryItem]) -> Self {
        live_session.map_or(Self::Materialized(session_history), Self::StoreBacked)
    }

    pub fn len(self) -> usize {
        match self {
            Self::Materialized(history) => history.len(),
            Self::StoreBacked(live) => live.history_len(),
        }
    }

    fn range(self, range: std::ops::Range<usize>) -> Result<Vec<HistoryItem>, String> {
        match self {
            Self::Materialized(history) => {
                let end = range.end.min(history.len());
                Ok(history[range.start.min(end)..end].to_vec())
            }
            Self::StoreBacked(live) => live.history_range(range),
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The item at `index`, if it is held in memory.
    pub fn in_memory(self, index: usize) -> Option<&'a HistoryItem> {
        match self {
            Self::Materialized(history) => history.get(index),
            Self::StoreBacked(live) => index
                .checked_sub(live.live_start)
                .and_then(|offset| live.live_history().get(offset)),
        }
    }
}

/// The runtime settings a save records with the session.
#[derive(Clone, Debug)]
pub struct RuntimeSessionMetadata {
    pub updated_at_ms: u64,
    pub mode: String,
    pub reasoning_effort: ReasoningEffort,
    pub model: Option<String>,
    pub fast_mode: bool,
}

impl RuntimeSessionMetadata {
    pub fn into_mutation(self) -> MetadataMutation {
        MetadataMutation::UpdateRuntime {
            updated_at_ms: self.updated_at_ms,
            mode: self.mode,
            reasoning_effort: self.reasoning_effort,
            model: self.model,
            fast_mode: self.fast_mode,
        }
    }
}

pub enum HistoryMutation {
    AppendItem {
        item: HistoryItem,
    },
    TruncateFrom {
        index: usize,
        user_turn_count: Option<usize>,
        identity: ContextTokenIdentity,
    },
    RewindTo {
        index: usize,
        user_turn_count: Option<usize>,
        keep_checkpoint_at_boundary: bool,
        identity: ContextTokenIdentity,
    },
}

pub enum UsageMutation {
    RecordTokens {
        usage: TokenUsage,
        history_len: usize,
        identity: ContextTokenIdentity,
    },
    ClearTokenBaselineIfMismatched {
        identity: ContextTokenIdentity,
    },
    Accumulate {
        usage: TokenUsage,
        cost_usd: f64,
    },
}

pub enum MetadataMutation {
    SetTitle {
        title: String,
        slug: String,
        snapshot_history_len: usize,
    },
    UpdateRuntime {
        updated_at_ms: u64,
        mode: String,
        reasoning_effort: ReasoningEffort,
        model: Option<String>,
        fast_mode: bool,
    },
    SetFastMode {
        enabled: bool,
    },
    SetCwd {
        cwd: String,
    },
    RestoreAfterRewind {
        history_len: usize,
    },
}

pub enum TurnStateMutation {
    Finish {
        history_len: usize,
        meta: TurnMeta,
        update_context_token_history_len: bool,
    },
    InstallCheckpoint {
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    },
    InstallCheckpointAtHistoryIndex {
        kind: String,
        summary: String,
        first_live_index: usize,
        tokens_before: Option<u32>,
        history_len: usize,
    },
    SetCheckpoint {
        checkpoint: Option<ContextCheckpoint>,
    },
    SetCheckpointTokensAfterEstimate {
        tokens: u32,
        history_len: usize,
    },
    PruneRewindable {
        history_len: usize,
        identity: ContextTokenIdentity,
    },
}

/// What [`SessionDocument::replace_history_from`] changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HistorySplice {
    /// The first index whose item differs, or the end of the new history.
    pub first_changed: usize,
    pub changed: bool,
}

/// What a mutation changed.
#[derive(Debug, Default)]
pub struct DocumentChange {
    /// The session changed and needs saving.
    pub session_dirty: bool,
    pub context_tokens_updated: bool,
    /// The mutation took effect.
    pub applied: bool,
    /// The index of an appended history item.
    pub history_idx: Option<usize>,
    /// The first history item that changed.
    pub history_dirty_from: Option<usize>,
    /// The turn meta in effect after a rewind.
    pub turn_meta: Option<TurnMeta>,
}

fn apply_history(
    session: &mut Session,
    mut live_session: Option<&mut LiveSession>,
    mutation: HistoryMutation,
) -> DocumentChange {
    let rewrites_history = matches!(
        mutation,
        HistoryMutation::TruncateFrom { .. } | HistoryMutation::RewindTo { .. }
    );
    let live_span = |live: Option<&LiveSession>| live.map(|l| (l.live_start, l.live_suffix_len()));
    let before_session = rewrites_history.then(|| session.clone());
    let before_live = rewrites_history
        .then(|| live_span(live_session.as_deref()))
        .flatten();
    let mut result = match mutation {
        HistoryMutation::AppendItem { item } => {
            let idx = append(session, live_session.as_deref_mut(), item);
            DocumentChange {
                session_dirty: true,
                applied: true,
                history_idx: Some(idx),
                history_dirty_from: Some(idx),
                ..Default::default()
            }
        }
        HistoryMutation::TruncateFrom {
            index,
            user_turn_count,
            identity,
        } => {
            let dirty_from = truncate(session, live_session.as_deref_mut(), index, user_turn_count);
            let turn_meta = session.prune_rewindable_snapshots(dirty_from);
            session.clear_context_tokens_baseline_if_mismatched(&identity);
            DocumentChange {
                session_dirty: true,
                history_dirty_from: Some(dirty_from),
                turn_meta,
                ..Default::default()
            }
        }
        HistoryMutation::RewindTo {
            index,
            user_turn_count,
            keep_checkpoint_at_boundary,
            identity,
        } => {
            let dirty_from = truncate(session, live_session.as_deref_mut(), index, user_turn_count);
            let turn_meta = session
                .restore_rewindable_snapshots_after_rewind(dirty_from, keep_checkpoint_at_boundary);
            session.clear_context_tokens_baseline_if_mismatched(&identity);
            DocumentChange {
                session_dirty: true,
                history_dirty_from: Some(dirty_from),
                turn_meta,
                ..Default::default()
            }
        }
    };
    if before_session
        .as_ref()
        .is_some_and(|before| before == session)
        && before_live == live_span(live_session.as_deref())
    {
        result.session_dirty = false;
        result.history_dirty_from = None;
    }
    result
}

/// Truncates the history to `index` items; returns the new length.
fn truncate(
    session: &mut Session,
    live_session: Option<&mut LiveSession>,
    index: usize,
    user_turn_count: Option<usize>,
) -> usize {
    match live_session {
        Some(live) => {
            let index = index.min(live.history_len());
            live.truncate_from(index, user_turn_count);
            index
        }
        None => {
            let index = index.min(session.history.len());
            session.history.truncate(index);
            index
        }
    }
}

/// The text of a user message that names its session: what the user typed, or
/// the command they ran.
fn naming_text(item: &HistoryItem) -> Option<std::sync::Arc<str>> {
    let HistoryItem::User {
        content,
        display,
        command,
        ..
    } = item
    else {
        return None;
    };
    Some(match display {
        Some(display) if *command => display.as_str().into(),
        _ => content.text_content().as_ref().into(),
    })
}

/// Appends `item`. The first user message names the session.
fn append(
    session: &mut Session,
    live_session: Option<&mut LiveSession>,
    item: HistoryItem,
) -> usize {
    if session.first_user_message.is_none() {
        if let Some(name) = naming_text(&item) {
            let idx = live_session
                .as_deref()
                .map_or(session.history.len(), LiveSession::history_len);
            session.first_user_message = Some(name);
            session.snapshot_metadata_at(idx + 1);
        }
    }
    match live_session {
        Some(live) => live.append_history(item),
        None => {
            session.history.push(item);
            session.history.len() - 1
        }
    }
}

fn apply_usage(session: &mut Session, mutation: UsageMutation) -> DocumentChange {
    let dirty = |changed| DocumentChange {
        session_dirty: changed,
        ..Default::default()
    };
    match mutation {
        UsageMutation::RecordTokens {
            usage,
            history_len,
            identity,
        } => {
            let Some(tokens) = usage
                .context_tokens
                .or(usage.prompt_tokens)
                .filter(|tokens| *tokens != 0)
            else {
                return DocumentChange::default();
            };
            let changed = session.context_tokens != Some(tokens)
                || session.context_tokens_history_len != Some(history_len)
                || session.context_token_identity.as_ref() != Some(&identity)
                || session.display_context_tokens != Some(tokens)
                || session.display_context_token_identity.as_ref() != Some(&identity);
            session.record_context_tokens(tokens, history_len, identity);
            DocumentChange {
                session_dirty: changed,
                context_tokens_updated: changed,
                ..Default::default()
            }
        }
        UsageMutation::ClearTokenBaselineIfMismatched { identity } => {
            let changed = session
                .context_token_identity
                .as_ref()
                .is_some_and(|current| current != &identity);
            session.clear_context_tokens_baseline_if_mismatched(&identity);
            dirty(changed)
        }
        UsageMutation::Accumulate { usage, cost_usd } => {
            let before_cost = session.session_cost_usd;
            let before_usage = session.session_usage.clone();
            session.session_cost_usd += cost_usd;
            session.session_usage.accumulate(&usage);
            dirty(session.session_cost_usd != before_cost || session.session_usage != before_usage)
        }
    }
}

fn apply_metadata(session: &mut Session, mutation: MetadataMutation) -> DocumentChange {
    let changed = match mutation {
        MetadataMutation::SetTitle {
            title,
            slug,
            snapshot_history_len,
        } => {
            let changed =
                session.title.as_ref() != Some(&title) || session.slug.as_ref() != Some(&slug);
            session.title = Some(title);
            session.slug = Some(slug);
            session.snapshot_metadata_at(snapshot_history_len) || changed
        }
        MetadataMutation::UpdateRuntime {
            updated_at_ms,
            mode,
            reasoning_effort,
            model,
            fast_mode,
        } => {
            let changed = session.updated_at_ms != updated_at_ms
                || session.mode.as_deref() != Some(mode.as_str())
                || session.reasoning_effort.as_ref() != Some(&reasoning_effort)
                || session.model != model
                || session.fast_mode != Some(fast_mode);
            session.updated_at_ms = updated_at_ms;
            session.mode = Some(mode);
            session.reasoning_effort = Some(reasoning_effort);
            session.model = model;
            session.fast_mode = Some(fast_mode);
            changed
        }
        MetadataMutation::SetFastMode { enabled } => {
            let changed = session.fast_mode != Some(enabled);
            session.fast_mode = Some(enabled);
            changed
        }
        MetadataMutation::SetCwd { cwd } => {
            let changed = session.cwd.as_deref() != Some(cwd.as_str());
            session.cwd = Some(cwd);
            changed
        }
        MetadataMutation::RestoreAfterRewind { history_len } => {
            let before_title = session.title.clone();
            let before_slug = session.slug.clone();
            let before_first_user_message = session.first_user_message.clone();
            let before_snapshots = session.metadata_snapshots.clone();
            session.restore_metadata_after_rewind(history_len);
            session.title != before_title
                || session.slug != before_slug
                || session.first_user_message != before_first_user_message
                || session.metadata_snapshots != before_snapshots
        }
    };
    DocumentChange {
        session_dirty: changed,
        ..Default::default()
    }
}

fn apply_turn_state(session: &mut Session, mutation: TurnStateMutation) -> DocumentChange {
    let applied = |changed| DocumentChange {
        session_dirty: changed,
        applied: changed,
        ..Default::default()
    };
    match mutation {
        TurnStateMutation::Finish {
            history_len,
            meta,
            update_context_token_history_len,
        } => {
            applied(session.finish_turn_state(history_len, meta, update_context_token_history_len))
        }
        TurnStateMutation::InstallCheckpoint {
            kind,
            summary,
            first_live_message_index,
            tokens_before,
        } => applied(session.install_context_checkpoint(
            kind,
            summary,
            first_live_message_index,
            tokens_before,
        )),
        TurnStateMutation::InstallCheckpointAtHistoryIndex {
            kind,
            summary,
            first_live_index,
            tokens_before,
            history_len,
        } => applied(session.install_context_checkpoint_at_history_index(
            kind,
            summary,
            first_live_index,
            tokens_before,
            history_len,
        )),
        TurnStateMutation::SetCheckpoint { checkpoint } => {
            if session.checkpoint == checkpoint {
                return DocumentChange::default();
            }
            session.checkpoint = checkpoint;
            DocumentChange {
                session_dirty: true,
                ..Default::default()
            }
        }
        TurnStateMutation::SetCheckpointTokensAfterEstimate {
            tokens,
            history_len,
        } => applied(session.record_checkpoint_tokens_after_estimate(tokens, history_len)),
        TurnStateMutation::PruneRewindable {
            history_len,
            identity,
        } => {
            let before = (
                session.turn_metas.len(),
                session.context_snapshots.len(),
                session.metadata_snapshots.len(),
                session.context_tokens,
                session.context_token_identity.clone(),
            );
            let turn_meta = session.prune_rewindable_snapshots(history_len);
            session.clear_context_tokens_baseline_if_mismatched(&identity);
            let after = (
                session.turn_metas.len(),
                session.context_snapshots.len(),
                session.metadata_snapshots.len(),
                session.context_tokens,
                session.context_token_identity.clone(),
            );
            DocumentChange {
                session_dirty: before != after,
                turn_meta,
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Content;

    fn session() -> Session {
        Session::new(1, std::path::PathBuf::from("/tmp"))
    }

    fn token_identity() -> ContextTokenIdentity {
        ContextTokenIdentity {
            model: Some("model-a".into()),
            api_base: Some("https://api.example.test".into()),
            provider_type: Some("openai".into()),
        }
    }

    #[test]
    fn record_token_usage_mutation_updates_accounting_and_reports_dirty() {
        let identity = token_identity();
        let mut session = session();

        let result = apply_usage(
            &mut session,
            UsageMutation::RecordTokens {
                usage: TokenUsage {
                    context_tokens: Some(777),
                    ..Default::default()
                },
                history_len: 12,
                identity: identity.clone(),
            },
        );

        assert!(result.session_dirty);
        assert!(result.context_tokens_updated);
        assert_eq!(session.display_context_tokens(), Some(777));
        assert_eq!(session.context_tokens_history_len, Some(12));
        assert_eq!(session.context_token_identity, Some(identity.clone()));
        assert_eq!(session.display_context_token_identity, Some(identity));
    }

    #[test]
    fn zero_token_usage_mutation_is_noop() {
        let identity = token_identity();
        let mut session = session();

        let result = apply_usage(
            &mut session,
            UsageMutation::RecordTokens {
                usage: TokenUsage {
                    context_tokens: Some(0),
                    ..Default::default()
                },
                history_len: 0,
                identity,
            },
        );

        assert!(!result.session_dirty);
        assert!(!result.context_tokens_updated);
        assert_eq!(session.display_context_tokens(), None);
    }

    #[test]
    fn clear_context_tokens_baseline_mutation_reports_dirty_on_identity_mismatch() {
        let mut session = session();
        session.record_context_tokens(100, 0, token_identity());
        let mut new_identity = token_identity();
        new_identity.model = Some("model-b".into());

        let result = apply_usage(
            &mut session,
            UsageMutation::ClearTokenBaselineIfMismatched {
                identity: new_identity,
            },
        );

        assert!(result.session_dirty);
        assert_eq!(session.context_tokens, None);
        assert_eq!(session.context_token_identity, None);
    }

    #[test]
    fn accumulate_usage_mutation_updates_accounting_and_reports_dirty() {
        let mut session = session();

        let result = apply_usage(
            &mut session,
            UsageMutation::Accumulate {
                usage: TokenUsage {
                    prompt_tokens: Some(10),
                    completion_tokens: Some(5),
                    ..Default::default()
                },
                cost_usd: 0.25,
            },
        );

        assert!(result.session_dirty);
        assert_eq!(session.session_cost_usd, 0.25);
        assert_eq!(session.session_usage.prompt_tokens, Some(10));
        assert_eq!(session.session_usage.completion_tokens, Some(5));
    }

    #[test]
    fn first_user_item_names_the_session_once() {
        let mut session = session();
        let append = |session: &mut Session, item| {
            apply_history(session, None, HistoryMutation::AppendItem { item })
        };

        append(
            &mut session,
            HistoryItem::note(protocol::HistoryNote::context("cwd")),
        );
        let first = append(
            &mut session,
            HistoryItem::user_command(Content::text("expanded prompt"), "/review"),
        );
        append(&mut session, HistoryItem::user(Content::text("second")));

        assert!(first.session_dirty);
        assert_eq!(session.first_user_message.as_deref(), Some("/review"));
        let named_at: Vec<usize> = session
            .metadata_snapshots
            .iter()
            .map(|(idx, _)| *idx)
            .collect();
        assert_eq!(named_at, [2]);
    }

    #[test]
    fn title_mutation_updates_metadata_snapshot_and_reports_dirty() {
        let mut session = session();

        let result = apply_metadata(
            &mut session,
            MetadataMutation::SetTitle {
                title: "New title".into(),
                slug: "new-title".into(),
                snapshot_history_len: 2,
            },
        );

        assert!(result.session_dirty);
        assert_eq!(session.title.as_deref(), Some("New title"));
        assert_eq!(session.slug.as_deref(), Some("new-title"));
        assert!(session.metadata_snapshots.iter().any(|(idx, _)| *idx == 2));
    }

    #[test]
    fn restore_metadata_after_rewind_mutation_restores_snapshot() {
        let mut session = session();
        apply_metadata(
            &mut session,
            MetadataMutation::SetTitle {
                title: "First".into(),
                slug: "first".into(),
                snapshot_history_len: 1,
            },
        );
        apply_metadata(
            &mut session,
            MetadataMutation::SetTitle {
                title: "Second".into(),
                slug: "second".into(),
                snapshot_history_len: 2,
            },
        );

        let result = apply_metadata(
            &mut session,
            MetadataMutation::RestoreAfterRewind { history_len: 1 },
        );

        assert!(result.session_dirty);
        assert_eq!(session.title.as_deref(), Some("First"));
        assert_eq!(session.slug.as_deref(), Some("first"));
    }

    #[test]
    fn rewind_to_start_mutation_clears_history_snapshots_and_tokens() {
        let identity = token_identity();
        let mut session = session();
        session
            .history
            .push(HistoryItem::user(Content::text("prompt")));
        session.record_context_tokens(500, 1, identity.clone());
        session.snapshot_context_at(1);
        apply_metadata(
            &mut session,
            MetadataMutation::SetTitle {
                title: "Title".into(),
                slug: "title".into(),
                snapshot_history_len: 1,
            },
        );
        session.turn_metas.push((
            1,
            TurnMeta {
                elapsed_ms: 10,
                avg_tps: None,
                display_tps: None,
                interrupted: false,
            },
        ));

        let result = apply_history(
            &mut session,
            None,
            HistoryMutation::RewindTo {
                index: 0,
                user_turn_count: None,
                keep_checkpoint_at_boundary: false,
                identity,
            },
        );

        assert!(result.session_dirty);
        assert!(session.history.is_empty());
        assert!(session.turn_metas.is_empty());
        assert!(session.context_snapshots.is_empty());
        assert_eq!(session.current_context_tokens(session.history.len()), None);
        assert_eq!(session.title, None);
        assert_eq!(session.slug, None);
    }

    #[test]
    fn runtime_metadata_mutation_updates_save_metadata_and_reports_dirty() {
        let mut session = session();

        let result = apply_metadata(
            &mut session,
            MetadataMutation::UpdateRuntime {
                updated_at_ms: 42,
                mode: "agent".into(),
                reasoning_effort: ReasoningEffort::High,
                model: Some("provider/model".into()),
                fast_mode: true,
            },
        );

        assert!(result.session_dirty);
        assert_eq!(session.updated_at_ms, 42);
        assert_eq!(session.mode.as_deref(), Some("agent"));
        assert_eq!(session.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(session.model.as_deref(), Some("provider/model"));
        assert_eq!(session.fast_mode, Some(true));
    }

    #[test]
    fn cwd_mutation_updates_session_metadata_and_reports_dirty() {
        let mut session = session();

        let result = apply_metadata(
            &mut session,
            MetadataMutation::SetCwd {
                cwd: "/repo".into(),
            },
        );

        assert!(result.session_dirty);
        assert_eq!(session.cwd.as_deref(), Some("/repo"));
    }

    #[test]
    fn checkpoint_mutation_installs_checkpoint_and_reports_dirty() {
        let mut session = session();
        session.history = vec![
            HistoryItem::user(Content::text("old")),
            protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("old reply")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(Content::text("recent")),
        ];

        let result = apply_turn_state(
            &mut session,
            TurnStateMutation::InstallCheckpoint {
                kind: "compaction".into(),
                summary: "summary".into(),
                first_live_message_index: 2,
                tokens_before: Some(100),
            },
        );

        assert!(result.applied);
        assert!(result.session_dirty);
        assert_eq!(session.checkpoint.as_ref().unwrap().first_live_index, 2);
    }

    #[test]
    fn finish_turn_state_mutation_appends_meta_and_snapshots_context() {
        let mut session = session();
        session.context_tokens = Some(123);
        session.history = vec![HistoryItem::user(Content::text("hello"))];
        let meta = TurnMeta {
            elapsed_ms: 10,
            avg_tps: Some(2.0),
            display_tps: Some(2.0),
            interrupted: false,
        };

        let result = apply_turn_state(
            &mut session,
            TurnStateMutation::Finish {
                history_len: 7,
                meta,
                update_context_token_history_len: true,
            },
        );

        assert!(result.session_dirty);
        assert!(result.applied);
        assert_eq!(session.turn_metas.len(), 1);
        assert_eq!(session.turn_metas[0].0, 7);
        assert_eq!(session.context_tokens_history_len, Some(7));
        assert!(session.context_snapshots.iter().any(|(idx, _)| *idx == 7));
    }

    #[test]
    fn prune_rewindable_state_mutation_truncates_snapshots_and_reports_dirty() {
        let mut session = session();
        let meta = TurnMeta {
            elapsed_ms: 10,
            avg_tps: None,
            display_tps: None,
            interrupted: false,
        };
        session.turn_metas.push((2, meta.clone()));
        session.turn_metas.push((4, meta));
        session.snapshot_metadata_at(2);
        session.snapshot_metadata_at(4);

        let result = apply_turn_state(
            &mut session,
            TurnStateMutation::PruneRewindable {
                history_len: 2,
                identity: token_identity(),
            },
        );

        assert!(result.session_dirty);
        assert!(result.turn_meta.is_some());
        assert_eq!(session.turn_metas.len(), 1);
        assert_eq!(session.metadata_snapshots.len(), 1);
    }

    #[test]
    fn append_history_item_mutation_updates_history_and_reports_dirty_range() {
        let mut session = session();
        session
            .history
            .push(HistoryItem::user(Content::text("existing")));

        let result = apply_history(
            &mut session,
            None,
            HistoryMutation::AppendItem {
                item: HistoryItem::user(Content::text("new")),
            },
        );

        assert!(result.session_dirty);
        assert_eq!(result.history_idx, Some(1));
        assert_eq!(result.history_dirty_from, Some(1));
        assert_eq!(session.history.len(), 2);
    }

    #[test]
    fn truncate_history_mutation_updates_history_and_reports_dirty_range() {
        let mut session = session();
        session.history = vec![
            HistoryItem::user(Content::text("one")),
            HistoryItem::user(Content::text("two")),
            HistoryItem::user(Content::text("three")),
        ];

        session.snapshot_context_at(3);
        let result = apply_history(
            &mut session,
            None,
            HistoryMutation::TruncateFrom {
                index: 1,
                user_turn_count: None,
                identity: token_identity(),
            },
        );

        assert!(result.session_dirty);
        assert_eq!(result.history_dirty_from, Some(1));
        assert_eq!(session.history.len(), 1);
        assert!(session.context_snapshots.is_empty());
    }

    #[test]
    fn history_append_goes_to_the_live_session() {
        let mut document = SessionDocument::new(session(), NoRecords::default(), None);
        document.install_live_session_for_test(LiveSession::from_parts(
            document.session().id.clone(),
            std::path::PathBuf::new(),
            None,
            0,
            0,
        ));

        let result = document.apply_history(HistoryMutation::AppendItem {
            item: HistoryItem::user(Content::text("live")),
        });

        assert_eq!(result.history_idx, Some(0));
        assert!(document.session().history.is_empty());
        assert_eq!(document.live_session().unwrap().history_len(), 1);
        assert_eq!(document.revision(), 1);
        assert_eq!(document.dirty_history_from_for_test(), Some(0));
    }

    #[test]
    fn read_only_document_tracks_no_changes() {
        let mut document = SessionDocument::new(session(), NoRecords::default(), None);
        document.set_change_tracking(false);

        document.apply_history(HistoryMutation::AppendItem {
            item: HistoryItem::user(Content::text("ignored")),
        });

        assert_eq!(document.revision(), 0);
        assert!(!document.has_unsaved_work());
    }

    #[test]
    fn saving_history_without_records_drops_the_stored_records() {
        let root = tempfile::tempdir().unwrap();
        let store = smelt_store::Store::new(root.path());
        let mut session = session();
        session
            .history
            .push(HistoryItem::user(Content::text("hello")));
        let record = smelt_store::StoredTranscriptBlock {
            block_idx: 1,
            history_idx: Some(0),
            kind: "text".into(),
            tool_call_id: None,
            tool_name: None,
            content_hash: "0".into(),
            estimated_text_bytes: 5,
            indexed_text: "hello".into(),
            block_json: r#"{"Text":{"content":"hello"}}"#.into(),
            origin_json: Some(r#"{"History":0}"#.into()),
            tool_state_json: None,
            tool_render_revision: 0,
        };
        let mut commit = crate::full_commit(&session).unwrap();
        commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
            0,
            vec![record],
        ));
        let identity = crate::store_identity(&session);
        let head = store
            .writer(&session.id)
            .unwrap()
            .commit(&identity, &commit)
            .unwrap();
        assert_eq!(head.transcript_record_count.get(), 1);
        let mut document = SessionDocument::new(session, NoRecords::stored(1), None);
        document.install_stored_history(None, head);
        let metadata = || RuntimeSessionMetadata {
            updated_at_ms: 1,
            mode: "agent".into(),
            reasoning_effort: ReasoningEffort::Low,
            model: None,
            fast_mode: false,
        };

        let save_and_commit = |document: &mut SessionDocument<NoRecords>| {
            let save = document.capture_save(metadata()).unwrap().unwrap();
            let head = store
                .writer(&save.identity.id)
                .unwrap()
                .commit(&save.identity, &save.commit)
                .unwrap();
            assert!(document.acknowledge(crate::writer::DurableSave {
                seq: save.seq,
                head
            }));
            head
        };

        document.apply_metadata(MetadataMutation::SetCwd {
            cwd: "/repo".into(),
        });
        let head = save_and_commit(&mut document);
        assert_eq!(head.transcript_record_count.get(), 1, "metadata keeps them");

        document.apply_history(HistoryMutation::AppendItem {
            item: HistoryItem::user(Content::text("more")),
        });
        let head = save_and_commit(&mut document);
        assert_eq!(head.transcript_record_count.get(), 0);
        assert_eq!(head.history_len.get(), 2);
        assert!(!document.has_unsaved_work());
    }
}
