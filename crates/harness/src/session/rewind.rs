//! Rewinding a session to an earlier user message: the pages of messages to
//! choose from, the reads it prepares in the background, and the cut.

use super::history::{HistoryDeltaKind, HistoryStamp};
use super::sender::Sender;
use super::Session;
use crate::transcript::RESIDENT_BYTES;
use protocol::history::ImagePlacement;
use protocol::{AgentMode, Content, HistoryItem};
use smelt_buffer::attached::AttachedText;
use smelt_control::Actor;
use smelt_core::busy::BusyToken;
use smelt_core::host::TurnPause;
use smelt_core::lua::index::LuaIndex;
use smelt_core::part::Part;
use smelt_transcript::transcript_model::BlockHistory;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RewindTurn {
    pub history_idx: usize,
    pub label: String,
}

pub const REWIND_PAGE_SIZE: usize = 128;

pub struct RewindPageRequest {
    store: Option<smelt_session::SessionStoreAddress>,
    stored_end: usize,
    before: usize,
    live_turns: Vec<RewindTurn>,
}

pub struct RewindPage {
    pub turns: Vec<RewindTurn>,
    pub next_before: Option<usize>,
}

impl RewindPage {
    /// The page as `smelt.session.rewind_points` returns it, with positions from 1.
    pub fn to_json(&self) -> serde_json::Value {
        let turns: Vec<_> = self
            .turns
            .iter()
            .map(|turn| {
                serde_json::json!({
                    "history_index": LuaIndex(turn.history_idx),
                    "label": turn.label,
                })
            })
            .collect();
        serde_json::json!({
            "turns": turns,
            "next_before": self.next_before.map(LuaIndex),
        })
    }
}

impl RewindPageRequest {
    pub fn needs_storage(&self) -> bool {
        self.live_turns.len() <= REWIND_PAGE_SIZE
            && self.store.is_some()
            && self.before.min(self.stored_end) > 0
    }

    pub fn read(self) -> Result<RewindPage, String> {
        self.read_cancellable(&|| false)
    }

    pub(crate) fn read_cancellable(
        self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RewindPage, String> {
        if cancelled() {
            return Err("rewind page cancelled".into());
        }
        let mut turns = self.live_turns;
        if turns.len() <= REWIND_PAGE_SIZE {
            if let Some(store) = self.store.filter(|_| self.before.min(self.stored_end) > 0) {
                let reader = store
                    .reader()
                    .map_err(|error| format!("open rewind index: {error}"))?;
                let end = self.before.min(self.stored_end);
                let records = reader
                    .first_lines_before("user", end as u64, REWIND_PAGE_SIZE + 1 - turns.len())
                    .map_err(|error| format!("read rewind index: {error}"))?;
                turns.extend(records.into_iter().map(|(history_idx, first_line)| {
                    RewindTurn {
                        history_idx: history_idx as usize,
                        label: smelt_buffer::text::slice(
                            &first_line,
                            0..smelt_session::history::REWIND_LABEL_BYTES,
                        )
                        .to_owned(),
                    }
                }));
            }
        }
        let has_more = turns.len() > REWIND_PAGE_SIZE;
        turns.truncate(REWIND_PAGE_SIZE);
        turns.reverse();
        let next_before =
            has_more.then(|| turns.first().expect("nonempty rewind page").history_idx);
        Ok(RewindPage { turns, next_before })
    }
}

enum TranscriptRewindTarget {
    /// The record of a resident block: the records from it on go.
    LoadedRecord(usize),
    StoredPrefix(Box<BlockHistory>),
}

pub struct PreparedRewind {
    history_idx: usize,
    pub user_turn_count: usize,
    input: AttachedText,
    transcript: TranscriptRewindTarget,
    mode: AgentMode,
}

pub(super) enum RewindPreparation {
    Ready(PreparedRewind),
    Stored(StoredRewindRequest),
}

pub(super) struct StoredRewindRequest {
    store: smelt_session::SessionStoreAddress,
    history_idx: usize,
    user_turn_count: Option<usize>,
    input: Option<AttachedText>,
    transcript: Option<TranscriptRewindTarget>,
    mode: smelt_session::history::EffectiveModePlan,
}

impl StoredRewindRequest {
    pub(super) fn prepare(
        mut self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PreparedRewind, String> {
        let check = || {
            if cancelled() {
                Err("rewind cancelled".to_string())
            } else {
                Ok(())
            }
        };
        check()?;
        let reader = self
            .store
            .reader()
            .map_err(|error| format!("open rewind history: {error}"))?;
        reader
            .read_snapshot(|reader| {
                Ok((|| {
                    check()?;
                    let item = if self.input.is_none() {
                        reader
                            .history_range(
                                self.history_idx as u64,
                                self.history_idx.saturating_add(1) as u64,
                            )
                            .map_err(|error| format!("read rewind input: {error}"))?
                            .into_iter()
                            .next()
                    } else {
                        None
                    };
                    check()?;
                    let transcript = match self.transcript.take() {
                        Some(transcript) => transcript,
                        None => stored_transcript_rewind_target(reader, &self)?,
                    };
                    check()?;
                    let input = match self.input {
                        Some(input) => input,
                        None => item
                            .as_ref()
                            .and_then(rewind_input)
                            .ok_or_else(|| "cannot rewind to this history item".to_string())?,
                    };
                    check()?;
                    let mode = self.mode.resolve(reader)?;
                    check()?;
                    let user_turn_count = match self.user_turn_count {
                        Some(count) => count,
                        None => usize::try_from(
                            reader
                                .history_user_turn_count_before(self.history_idx as u64)
                                .map_err(|error| format!("read rewind user count: {error}"))?,
                        )
                        .map_err(|_| "rewind user count exceeds platform limits".to_string())?,
                    };
                    check()?;
                    Ok(PreparedRewind {
                        history_idx: self.history_idx,
                        user_turn_count,
                        input,
                        transcript,
                        mode: AgentMode::parse(&mode).unwrap_or_else(AgentMode::read),
                    })
                })())
            })
            .map_err(|error| format!("read rewind snapshot: {error}"))?
    }
}

pub(super) struct PendingRewind {
    pub(super) stage: RewindStage,
    history_idx: usize,
    busy: BusyToken,
    session_id: String,
    history: HistoryStamp,
    cancel_generation: u64,
    /// Takes the message that the rewind removes.
    sender: Option<Sender>,
}

/// A stored rewind reads the store's records by index, so it reads only while
/// they line up with memory.
pub(super) enum RewindStage {
    /// Waits for record shifts in flight to become durable.
    Settling(Box<StoredRewindRequest>),
    /// Reads under the stored record layout `layout`.
    Reading { request_id: u64, layout: u64 },
}

pub struct RewindWorkerResult {
    request_id: u64,
    outcome: Result<PreparedRewind, String>,
}

impl std::fmt::Debug for RewindWorkerResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RewindWorkerResult")
            .field("request_id", &self.request_id)
            .field("outcome", &self.outcome.as_ref().map(|_| "prepared"))
            .finish()
    }
}

fn stored_transcript_rewind_target(
    reader: &smelt_store::SessionReader,
    request: &StoredRewindRequest,
) -> Result<TranscriptRewindTarget, String> {
    let record_count = reader
        .transcript_record_index_for_history_idx(request.history_idx as u64)
        .map_err(|error| format!("find transcript rewind boundary: {error}"))?
        .ok_or_else(|| "transcript has no record for this history item".to_string())?;
    let transcript = reader
        .transcript_before(record_count, RESIDENT_BYTES)
        .and_then(|latest| BlockHistory::from_stored(record_count, latest))
        .map_err(|error| format!("read transcript rewind prefix: {error}"))?;
    Ok(TranscriptRewindTarget::StoredPrefix(Box::new(transcript)))
}

fn rewindable_user(item: &HistoryItem) -> Option<(&Content, Option<&str>)> {
    let HistoryItem::User {
        content, display, ..
    } = item
    else {
        return None;
    };
    matches!(
        protocol::classify_user_history_content(content),
        protocol::UserHistoryContent::Plain
    )
    .then_some((content, display.as_deref()))
}

fn rewind_input(item: &HistoryItem) -> Option<AttachedText> {
    let (content, display) = rewindable_user(item)?;
    let HistoryItem::User {
        image_placement, ..
    } = item
    else {
        return None;
    };
    Some(typed_input(content, display, image_placement.as_ref()))
}

/// A sent message as its user typed it.
pub(super) fn typed_input(
    content: &Content,
    display: Option<&str>,
    placement: Option<&ImagePlacement>,
) -> AttachedText {
    let text = display.map_or_else(|| content.text_content(), Into::into);
    smelt_core::typed::typed(&text, content, placement)
}

impl Session {
    pub(crate) fn restore_session_metadata_after_rewind(&mut self, hist_idx: usize) {
        self.conversation.restore_metadata_after_rewind(hist_idx);
    }

    pub(crate) fn rewind_session_history_to(
        &mut self,
        hist_idx: usize,
        user_turn_count: usize,
        keep_checkpoint_at_boundary: bool,
    ) {
        let identity = self.active_context_token_identity();
        let turn_meta = self.conversation.rewind_history_with_count(
            hist_idx,
            user_turn_count,
            keep_checkpoint_at_boundary,
            identity,
        );
        self.apply_rewindable_session_state(turn_meta);
    }

    /// Stops the background jobs the removed turns wait for, such as a test
    /// run, since no turn is left to take their result. Jobs that do not
    /// notify, such as servers, keep running.
    fn stop_rewound_background_jobs(&mut self, hist_idx: usize) {
        let stopped = self.core.jobs.dismiss_awaited_after(hist_idx);
        self.notify_rewind_stopped(stopped);
    }

    pub(super) fn notify_rewind_stopped(&mut self, stopped: usize) {
        if stopped > 0 {
            let tasks = if stopped == 1 { "task" } else { "tasks" };
            self.notify(format!("rewind stopped {stopped} background {tasks}"));
        }
    }

    pub fn rewind_page_request(&self, before: Option<usize>) -> RewindPageRequest {
        let before = before
            .unwrap_or(self.session_history_len())
            .min(self.session_history_len());
        let history = self.conversation.document().history();
        let live_turns = history
            .navigation()
            .user_turns_before(before, REWIND_PAGE_SIZE + 1)
            .map(|turn| RewindTurn {
                history_idx: turn.history_idx,
                label: turn.label.clone(),
            })
            .collect();
        RewindPageRequest {
            store: history.store().cloned(),
            stored_end: history.start(),
            before,
            live_turns,
        }
    }

    /// The record of the resident block that starts history item
    /// `history_idx`, when the records before it are resident too.
    fn loaded_transcript_rewind_record(&self, history_idx: usize) -> Option<usize> {
        let transcript = self.conversation.records().history();
        transcript
            .first_block_index_for_history_origin_at_or_after(history_idx)
            .filter(|block_idx| {
                transcript.block_origin_at(*block_idx)
                    == Some(smelt_core::BlockOrigin::History(history_idx))
                    && (*block_idx > 0 || transcript.first_record() == 0)
            })
            .map(|block_idx| transcript.record_at(block_idx))
    }

    pub(super) fn prepare_rewind(&self, history_idx: usize) -> Result<RewindPreparation, String> {
        if history_idx >= self.session_history_len() {
            return Err("cannot rewind to this history item".into());
        }
        let fallback = self
            .conversation
            .session()
            .mode
            .as_deref()
            .unwrap_or("read");
        let document = self.conversation.document();
        let history = document.history();
        let input = if history_idx >= history.start() {
            let input = history.item(history_idx).and_then(rewind_input);
            Some(input.ok_or("cannot rewind to this history item")?)
        } else {
            None
        };
        let mode = history.effective_mode_plan(history_idx, fallback);
        let user_turn_count = history.local_user_turn_count_before(history_idx);
        let transcript = input
            .as_ref()
            .and_then(|_| self.loaded_transcript_rewind_record(history_idx))
            .map(TranscriptRewindTarget::LoadedRecord);
        match (input, transcript, mode, user_turn_count) {
            (
                Some(input),
                Some(transcript),
                smelt_session::history::EffectiveModePlan::Ready(mode),
                Some(user_turn_count),
            ) => Ok(RewindPreparation::Ready(PreparedRewind {
                history_idx,
                user_turn_count,
                input,
                transcript,
                mode: AgentMode::parse(&mode).unwrap_or_else(AgentMode::read),
            })),
            (input, transcript, mode, user_turn_count) => {
                Ok(RewindPreparation::Stored(StoredRewindRequest {
                    store: history
                        .store()
                        .filter(|_| document.is_stored())
                        .cloned()
                        .ok_or("transcript has no block for this history item")?,
                    history_idx,
                    user_turn_count,
                    input,
                    transcript,
                    mode,
                }))
            }
        }
    }

    pub(super) fn cancel_pending_rewind(&mut self) {
        self.rewind_work.cancel();
        if let Some(pending) = self.pending_rewind.take() {
            pending.busy.release();
        }
    }

    /// Rewinds to the message at `history_idx`, which goes back to the user who
    /// asked for it. The turn under way ends because of `by`.
    pub fn rewind_to_history_index(&mut self, history_idx: usize, by: Actor) {
        let sender = self.sender.take();
        self.cancel_pending_rewind();
        self.abandon_turn(by);
        // A rewind restarts the native agent, which stops its background work.
        let native_stopped = self.core.native_background_work_count();
        self.cancel_native_session();
        self.notify_rewind_stopped(native_stopped);
        self.request_rewind(history_idx, sender);
    }

    fn request_rewind(&mut self, history_idx: usize, sender: Option<Sender>) {
        let request = match self.prepare_rewind(history_idx) {
            Ok(RewindPreparation::Ready(prepared)) => {
                let input = self.apply_prepared_rewind(prepared);
                self.finish_rewind(input, sender);
                return;
            }
            Ok(RewindPreparation::Stored(request)) => request,
            Err(error) => {
                self.notify_session_error_sticky(format!("cannot rewind session: {error}"));
                return;
            }
        };
        self.cancel_pending_rewind();
        let busy = self.core.busy.push_token("preparing rewind".into());
        self.pending_rewind = Some(PendingRewind {
            stage: RewindStage::Settling(Box::new(request)),
            history_idx,
            busy,
            session_id: self.conversation.id().to_owned(),
            history: self.history_stamp(),
            cancel_generation: self.conversation.turns.cancel_generation(),
            sender,
        });
        self.poll_pending_rewind();
    }

    /// Starts the read of a settling rewind once the store's records line up
    /// with memory.
    pub(super) fn poll_pending_rewind(&mut self) {
        let Some(pending) = self
            .pending_rewind
            .as_ref()
            .filter(|pending| matches!(pending.stage, RewindStage::Settling(_)))
        else {
            return;
        };
        if !self.pending_rewind_is_current(pending) {
            self.cancel_pending_rewind();
            return;
        }
        if self.conversation.open().automatic_save_blocked() {
            self.cancel_pending_rewind();
            self.notify_session_error_sticky(
                "cannot rewind session: transcript changes failed to save".into(),
            );
            return;
        }
        let Some(layout) = self.conversation.records().history().stored_layout() else {
            return;
        };
        let mut pending = self.pending_rewind.take().expect("settling rewind");
        let RewindStage::Settling(request) = pending.stage else {
            unreachable!("only a settling rewind starts its read");
        };
        let events = self.platform.event_sender();
        let started = self.rewind_work.start(move |token| {
            let outcome = request.prepare(&|| token.cancelled());
            if token.cancelled() {
                return;
            }
            let _ = events.send(super::Event::RewindPrepared(Box::new(RewindWorkerResult {
                request_id: token.id,
                outcome,
            })));
        });
        match started {
            Ok(request_id) => {
                pending.stage = RewindStage::Reading { request_id, layout };
                self.pending_rewind = Some(pending);
            }
            Err(error) => {
                pending.busy.release();
                self.notify_session_error_sticky(error);
            }
        }
    }

    fn pending_rewind_is_current(&self, pending: &PendingRewind) -> bool {
        pending.busy.is_active()
            && pending.session_id == self.conversation.id()
            && pending.history == self.history_stamp()
            && pending.cancel_generation == self.conversation.turns.cancel_generation()
            && !self.turn_lifecycle_is_active()
    }

    pub(super) fn handle_rewind_worker_result(&mut self, result: RewindWorkerResult) {
        let layout = match self.pending_rewind.as_ref().map(|pending| &pending.stage) {
            Some(RewindStage::Reading { request_id, layout })
                if *request_id == result.request_id =>
            {
                *layout
            }
            _ => return,
        };
        let pending = self.pending_rewind.take().expect("matching rewind request");
        let current = self.pending_rewind_is_current(&pending);
        pending.busy.release();
        if !current {
            return;
        }
        // Records moved while the store was read: read again.
        if self.conversation.records().history().stored_layout() != Some(layout) {
            self.request_rewind(pending.history_idx, pending.sender);
            return;
        }
        match result.outcome {
            Ok(prepared) => {
                let input = self.apply_prepared_rewind(prepared);
                self.finish_rewind(input, pending.sender);
            }
            Err(error) => {
                self.notify_session_error_sticky(format!("cannot rewind session: {error}"))
            }
        }
    }

    pub(super) fn apply_prepared_rewind(&mut self, prepared: PreparedRewind) -> AttachedText {
        let PreparedRewind {
            history_idx,
            user_turn_count,
            input,
            transcript,
            mode,
        } = prepared;
        let keep_checkpoint_at_boundary = self.conversation.keep_checkpoint_at(history_idx);
        self.rewind_session_history_to(history_idx, user_turn_count, keep_checkpoint_at_boundary);
        self.stop_rewound_background_jobs(history_idx);
        match transcript {
            TranscriptRewindTarget::LoadedRecord(record) => {
                self.truncate_transcript_records(record)
            }
            TranscriptRewindTarget::StoredPrefix(transcript) => {
                self.conversation.install_rewind_prefix(*transcript)
            }
        }
        // Output still streaming, such as a reply Claude Code started on its
        // own, belongs to the discarded tail.
        self.conversation.clear_stream_parser();
        self.restore_mode_after_rewind(mode);
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::Rewound);

        input
    }

    /// The history ends before `text`, which goes back to its user.
    pub(super) fn finish_rewind(&mut self, text: AttachedText, sender: Option<Sender>) {
        if let Some(sender) = sender {
            sender.give_back(&text, &mut self.clients.feed);
        }
        self.conversation.turns.invalidate_callbacks();
        self.conversation.turns.history_replaced();
        // What is queued waits until the user sends it to the shorter history.
        let queued = self.queue().has_waiting();
        self.conversation.turns.pause = queued.then_some(TurnPause {
            kind: Some(protocol::ModelErrorKind::Cancelled),
            retry_at_ms: None,
        });
        self.discard_stale_engine_events();
        self.save_session();
    }
}
