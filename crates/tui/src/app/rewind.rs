//! Rewinding a session to an earlier user message: the pages of messages to
//! choose from, the reads it prepares in the background, and the cut.

use crate::app::history::{HistoryDeltaKind, HistoryStamp};
use crate::app::transcript::LoadedTranscript;
use crate::app::TuiApp;

use protocol::{AgentMode, Content, HistoryItem};
use smelt_core::lua::index::LuaIndex;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RewindTurn {
    pub(crate) history_idx: usize,
    pub(crate) label: String,
}

const REWIND_PAGE_SIZE: usize = 128;

pub(crate) struct RewindPageRequest {
    store: Option<smelt_session::SessionStoreAddress>,
    stored_end: usize,
    before: usize,
    live_turns: Vec<RewindTurn>,
}

pub(crate) struct RewindPage {
    turns: Vec<RewindTurn>,
    next_before: Option<usize>,
}

impl RewindPage {
    /// The page as `smelt.session.rewind_points` returns it, with positions from 1.
    pub(crate) fn to_json(&self) -> serde_json::Value {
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
    pub(crate) fn needs_storage(&self) -> bool {
        self.live_turns.len() <= REWIND_PAGE_SIZE
            && self.store.is_some()
            && self.before.min(self.stored_end) > 0
    }

    pub(crate) fn read(self) -> Result<RewindPage, String> {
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
                    .transcript_records_before_kind(
                        "user",
                        end as u64,
                        REWIND_PAGE_SIZE + 1 - turns.len(),
                    )
                    .map_err(|error| format!("read rewind index: {error}"))?;
                turns.extend(records.into_iter().map(|record| {
                    RewindTurn {
                        history_idx: record
                            .profile
                            .history_idx
                            .expect("indexed history coordinate")
                            as usize,
                        label: smelt_buffer::text::slice(
                            &record.profile.first_line,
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RewindInput {
    pub(crate) text: String,
    pub(crate) images: Vec<(String, String)>,
    pub(crate) placement: Option<protocol::history::ImagePlacement>,
}

enum TranscriptRewindTarget {
    /// The record of a resident block: the records from it on go.
    LoadedRecord(usize),
    StoredPrefix(Box<LoadedTranscript>),
}

struct PreparedRewind {
    history_idx: usize,
    user_turn_count: usize,
    input: RewindInput,
    transcript: TranscriptRewindTarget,
    mode: AgentMode,
}

enum RewindPreparation {
    Ready(PreparedRewind),
    Stored(StoredRewindRequest),
}

struct StoredRewindRequest {
    store: smelt_session::SessionStoreAddress,
    history_idx: usize,
    user_turn_count: Option<usize>,
    input: Option<RewindInput>,
    transcript: Option<TranscriptRewindTarget>,
    mode: smelt_session::history::EffectiveModePlan,
    width: u16,
    target_rows: u16,
}

impl StoredRewindRequest {
    fn prepare(mut self, cancelled: &dyn Fn() -> bool) -> Result<PreparedRewind, String> {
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
    stage: RewindStage,
    history_idx: usize,
    busy: super::BusyToken,
    session_id: String,
    history: HistoryStamp,
    cancel_generation: u64,
    prompt_id: smelt_buffer::buffer::BufId,
    prompt_tick: u64,
    restore_vim_insert: bool,
    /// Who asked for it from elsewhere. The prompt here does not matter then.
    sender: Option<super::remote_input::Sender>,
}

/// A stored rewind reads the store's records by index, so it reads only while
/// they line up with memory.
enum RewindStage {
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
    let address = request.store.clone();
    let transcript = if record_count == 0 {
        LoadedTranscript::empty_from_store(address)
    } else {
        let slice = reader
            .transcript_tail_for_rows_with_total(
                record_count,
                request.width.max(1),
                request.target_rows,
            )
            .map_err(|error| format!("read transcript rewind prefix: {error}"))?;
        LoadedTranscript::from_record_slice(slice, address)
            .ok_or_else(|| "transcript rewind prefix is empty".to_string())?
    };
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

fn rewind_text<'a>(content: &'a Content, display: Option<&'a str>) -> std::borrow::Cow<'a, str> {
    display
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| content.text_content())
}

pub(super) fn rewind_input(item: &HistoryItem) -> Option<RewindInput> {
    let (content, display) = rewindable_user(item)?;
    let images = content
        .images()
        .map(|(label, url)| (label.to_owned(), url.to_owned()))
        .collect();
    let placement = match item {
        HistoryItem::User {
            image_placement, ..
        } => image_placement.clone(),
        _ => None,
    };
    Some(RewindInput {
        text: rewind_text(content, display).into_owned(),
        images,
        placement,
    })
}

impl TuiApp {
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

    pub(crate) fn rewind_page_request(&self, before: Option<usize>) -> RewindPageRequest {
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

    #[cfg(test)]
    pub(crate) fn rewind_turns(&self) -> Result<Vec<RewindTurn>, String> {
        let mut turns = Vec::new();
        let mut before = None;
        loop {
            let page = self.rewind_page_request(before).read()?;
            turns.splice(0..0, page.turns);
            match page.next_before {
                Some(cursor) => before = Some(cursor),
                None => return Ok(turns),
            }
        }
    }

    /// The record of the resident block that starts history item
    /// `history_idx`, when the records before it are resident too.
    fn loaded_transcript_rewind_record(&self, history_idx: usize) -> Option<usize> {
        let transcript = self.conversation.transcript().history();
        transcript
            .first_block_index_for_history_origin_at_or_after(history_idx)
            .filter(|block_idx| {
                transcript.block_origin_at(*block_idx)
                    == Some(smelt_core::BlockOrigin::History(history_idx))
                    && !self
                        .conversation
                        .transcript()
                        .has_unloaded_records_before_block(*block_idx)
            })
            .map(|block_idx| transcript.record_index_for_order_index(block_idx))
    }

    fn prepare_rewind(&self, history_idx: usize) -> Result<RewindPreparation, String> {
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
        // Stored targets rebuild the prefix, independent of the current loaded window.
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
                    width: self.last_width,
                    target_rows: crate::app::transcript::record_tail_target_rows(self.last_height),
                }))
            }
        }
    }

    pub(super) fn cancel_pending_rewind(&mut self) {
        self.rewind_operations.cancel();
        if let Some(pending) = self.pending_rewind.take() {
            pending.busy.release();
        }
    }

    pub(super) fn request_rewind(&mut self, history_idx: usize, restore_vim_insert: bool) {
        let request = match self.prepare_rewind(history_idx) {
            Ok(RewindPreparation::Ready(prepared)) => {
                let input = self.apply_prepared_rewind(prepared);
                self.restore_rewind_input(input, restore_vim_insert, None);
                return;
            }
            Ok(RewindPreparation::Stored(request)) => request,
            Err(error) => {
                self.notify_session_error_sticky(format!("cannot rewind session: {error}"));
                return;
            }
        };
        self.cancel_pending_rewind();
        let busy = self.busy_stack.push_token("preparing rewind".into());
        self.pending_rewind = Some(PendingRewind {
            stage: RewindStage::Settling(Box::new(request)),
            history_idx,
            busy,
            session_id: self.conversation.session().id.clone(),
            history: self.history_stamp(),
            cancel_generation: self.conversation.runtime.turns.cancel_generation(),
            prompt_id: self.prompt_buf().id(),
            prompt_tick: self.prompt_buf().source_tick(),
            restore_vim_insert,
            sender: self.prompt.sender.take(),
        });
        self.poll_pending_rewind();
        self.request_urgent_render();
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
        let Some(layout) = self.conversation.transcript().history().stored_layout() else {
            return;
        };
        let mut pending = self.pending_rewind.take().expect("settling rewind");
        let RewindStage::Settling(request) = pending.stage else {
            unreachable!("only a settling rewind starts its read");
        };
        let events = self.platform.app_event_sender();
        let started = self.rewind_operations.request(move |token| {
            let outcome = request.prepare(&|| token.cancelled());
            if token.cancelled() {
                return;
            }
            let _ = events.send(super::AppEvent::RewindPrepared(Box::new(
                RewindWorkerResult {
                    request_id: token.generation,
                    outcome,
                },
            )));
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
            && pending.session_id == self.conversation.session().id
            && pending.history == self.history_stamp()
            && pending.cancel_generation == self.conversation.runtime.turns.cancel_generation()
            && (pending.sender.is_some()
                || (pending.prompt_id == self.prompt_buf().id()
                    && pending.prompt_tick == self.prompt_buf().source_tick()))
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
        self.request_urgent_render();
        if !current {
            return;
        }
        // Records moved while the store was read: read again.
        if self.conversation.transcript().history().stored_layout() != Some(layout) {
            self.prompt.sender = pending.sender;
            self.request_rewind(pending.history_idx, pending.restore_vim_insert);
            self.prompt.sender = None;
            return;
        }
        match result.outcome {
            Ok(prepared) => {
                let input = self.apply_prepared_rewind(prepared);
                self.restore_rewind_input(input, pending.restore_vim_insert, pending.sender);
            }
            Err(error) => {
                self.notify_session_error_sticky(format!("cannot rewind session: {error}"))
            }
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn rewind_to_history(
        &mut self,
        history_idx: usize,
    ) -> Option<(String, Vec<(String, String)>)> {
        self.rewind_to_history_with_placement(history_idx)
            .map(|input| (input.text, input.images))
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn rewind_to_history_with_placement(
        &mut self,
        history_idx: usize,
    ) -> Option<RewindInput> {
        let prepared = self
            .prepare_rewind(history_idx)
            .and_then(|preparation| match preparation {
                RewindPreparation::Ready(prepared) => Ok(prepared),
                RewindPreparation::Stored(request) => request.prepare(&|| false),
            });
        match prepared {
            Ok(prepared) => Some(self.apply_prepared_rewind(prepared)),
            Err(error) => {
                self.notify_session_error_sticky(format!("cannot rewind session: {error}"));
                None
            }
        }
    }

    fn apply_prepared_rewind(&mut self, prepared: PreparedRewind) -> RewindInput {
        let PreparedRewind {
            history_idx,
            user_turn_count,
            input,
            transcript,
            mode,
        } = prepared;
        let keep_checkpoint_at_boundary = self.conversation.runtime.keep_checkpoint_at(history_idx);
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

    pub(crate) fn rewind_to_start(&mut self) {
        self.rewind_session_history_to(0, 0, false);
        self.stop_rewound_background_jobs(0);
        self.working.clear();
        self.clear_transcript();
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::Rewound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::history::tests::*;
    use protocol::Content;
    use smelt_core::Block;
    use smelt_session::ContextCheckpoint;
    use std::time::Duration;

    #[test]
    fn sparse_live_rewind_page_visits_only_indexed_users() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut history = vec![user(&"α".repeat(4_096))];
        history.extend((0..16_384).map(|_| assistant("tool and assistant history")));
        history.push(user("last user"));
        app.tui.conversation.replace_history_for_harness(history);
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let request = app.tui.rewind_page_request(None);
        assert!(!request.needs_storage());
        let page = request.read().unwrap();
        smelt_perf::perf::set_enabled(false);
        assert_eq!(page.turns.len(), 2);
        assert_eq!(page.turns[1].history_idx, 16_385);
        assert!(page.turns[0].label.len() <= smelt_session::history::REWIND_LABEL_BYTES);
        assert_eq!(
            smelt_perf::perf::snapshot()
                .values
                .into_iter()
                .find(|row| row.label == "session:navigation:user_rows")
                .unwrap()
                .total,
            2
        );
    }

    #[test]
    fn full_live_rewind_page_does_not_read_the_stored_prefix() {
        let mut app = large_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.ensure_writer_ready();
        for index in 0..=REWIND_PAGE_SIZE {
            app.session_append_history(user(&format!("live user {index}")));
            app.session_append_history(assistant("live assistant"));
        }
        let request = app.tui.rewind_page_request(None);
        assert!(!request.needs_storage());
        let page = request.read().unwrap();
        assert_eq!(page.turns.len(), REWIND_PAGE_SIZE);
        assert_eq!(page.turns[0].label, "live user 1");
        assert_eq!(page.next_before, Some(130));
        let request = app.tui.rewind_page_request(Some(0));
        assert!(!request.needs_storage());
        assert!(request.read().unwrap().turns.is_empty());
    }

    #[test]
    fn stalled_rewind_keeps_spinner_and_debug_panels_responsive() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        // The harness freezes animation for snapshots. Animate against the virtual
        // wall clock for this frame-progress assertion.
        app.animate_with_virtual_clock();
        let mut releases = Vec::new();
        for _ in 0..2 {
            let (started, start) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            app.tui
                .rewind_operations
                .request(move |_| {
                    let _ = started.send(());
                    let _ = wait.recv_timeout(Duration::from_secs(10));
                })
                .unwrap();
            start.recv_timeout(Duration::from_secs(5)).unwrap();
            releases.push(release);
        }
        app.run_prompt_command("/rewind");
        app.wait_for_lua_dialog();
        app.press(crossterm::event::KeyCode::Up);
        app.press(crossterm::event::KeyCode::Enter);
        app.drive_lua_tasks();
        assert!(app.tui.pending_rewind.is_some());
        let mut dots = std::collections::HashSet::new();
        let mut last_frame = String::new();
        for _ in 0..8 {
            let frame_started = std::time::Instant::now();
            let rendered = app.advance_animation(150);
            let frame = rendered.text();
            let dot = app
                .working_dot_style(&rendered)
                .expect("styled working dot");
            assert!(frame.contains('●'), "{frame}");
            dots.insert(dot);
            assert!(frame_started.elapsed() < Duration::from_millis(250));
            last_frame = frame;
        }
        assert!(last_frame.contains("preparing rewind"), "{last_frame}");
        assert!(
            dots.len() >= 4,
            "the coal must keep breathing while preparation waits"
        );
        for key in [
            crossterm::event::KeyCode::F(12),
            crossterm::event::KeyCode::Tab,
        ] {
            let started = std::time::Instant::now();
            app.press(key);
            assert!(app
                .render_unsettled_silent()
                .text()
                .contains("─ inspector  session  timing"));
            assert!(started.elapsed() < Duration::from_millis(250));
        }
        app.press(crossterm::event::KeyCode::F(12));
        assert!(app.tui.pending_rewind.is_some());
        assert_eq!(app.prompt_source(), "");
        for release in releases {
            release.send(()).unwrap();
        }
        app.wait_for_rewind();
        assert_eq!(app.prompt_source(), "old user 126");
    }

    #[test]
    fn live_rewind_with_stored_dependencies_prepares_off_ui() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.tui.stage_request_history_item(
            user("live user"),
            Some(Block::User {
                text: "live user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );
        app.run_prompt_command("/rewind");
        app.wait_for_lua_dialog();
        app.press(crossterm::event::KeyCode::Up);
        app.press(crossterm::event::KeyCode::Enter);
        app.drive_lua_tasks();
        assert_eq!(
            app.prompt_source(),
            "",
            "stored dependencies must prepare off UI"
        );
        assert!(app.tui.pending_rewind.is_some());
        app.wait_for_rewind();
        assert_eq!(app.prompt_source(), "live user");
        assert_eq!(app.session_message_count(), 128);
    }

    #[test]
    fn stored_rewind_installs_prepared_counts_without_ui_history_reads() {
        let mut app = large_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.ensure_writer_ready();
        let prepared = match app.tui.prepare_rewind(64).unwrap() {
            RewindPreparation::Stored(request) => request.prepare(&|| false).unwrap(),
            RewindPreparation::Ready(_) => panic!("stored target requires worker preparation"),
        };
        assert_eq!(prepared.user_turn_count, 32);
        let enabled = smelt_perf::perf::enabled();
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let started = std::time::Instant::now();
        let input = app.tui.apply_prepared_rewind(prepared);
        assert_eq!(input.text, "old user 64");
        for _ in 0..8 {
            assert_eq!(
                app.eval_lua::<usize>("return smelt.session.info().turn_count")
                    .unwrap(),
                32
            );
        }
        assert!(started.elapsed() < Duration::from_millis(250));
        let opens = smelt_perf::perf::snapshot()
            .durations
            .iter()
            .filter(|row| row.label == "session:live_store:open")
            .map(|row| row.count)
            .sum::<usize>();
        smelt_perf::perf::set_enabled(enabled);
        assert_eq!(opens, 0);
        app.save_session_and_flush();
        assert_eq!(
            app.eval_lua::<usize>("return smelt.session.info().turn_count")
                .unwrap(),
            32
        );
        assert!(app.load_session_by_id(&id));
        assert_eq!(
            app.eval_lua::<usize>("return smelt.session.info().turn_count")
                .unwrap(),
            32
        );
    }

    #[test]
    fn rewind_before_checkpoint_preserves_stored_model_context() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.ensure_writer_ready();
        let prepared = match app.tui.prepare_rewind(64).unwrap() {
            RewindPreparation::Stored(request) => request.prepare(&|| false).unwrap(),
            RewindPreparation::Ready(_) => panic!("stored target requires worker preparation"),
        };
        app.tui.apply_prepared_rewind(prepared);
        let read = app.tui.conversation.document().model_history_read();
        assert!(read.needs_storage(smelt_session::history::TurnHistoryForm::Items));
        let identity = read.identity().unwrap();
        let history = read.read().unwrap().items;
        assert_eq!(history.len(), 64);
        assert_eq!(identity, protocol::HistoryIdentity::of(&history));
        assert_eq!(history[0], user("old user 0"));
        assert_eq!(app.tui.conversation.document().history().items().len(), 0);
    }

    #[test]
    fn failed_stored_count_preparation_leaves_history_and_navigation_unchanged() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.ensure_writer_ready();
        let mut missing = app.tui.conversation.open().store_address().unwrap();
        missing.session_id = "0".repeat(64);
        app.tui.conversation.document_mut().set_history_for_test(
            smelt_session::history::SessionHistory::stored(missing, 128, 64, []),
        );
        assert!(app.tui.session_truncate_from(64).is_err());
        assert_eq!(app.session_message_count(), 128);
        assert_eq!(
            app.eval_lua::<usize>("return smelt.session.info().turn_count")
                .unwrap(),
            64
        );
    }

    #[test]
    fn rewind_pages_preserve_history_coordinates_without_decoding_assistant_output() {
        const HISTORY_LEN: usize = 1_024;
        let mut app = large_saved_session_app(HISTORY_LEN);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.session_append_history(user("live user"));
        app.ensure_writer_ready();
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let mut before = None;
        let mut indices = Vec::new();
        loop {
            let page = app.tui.rewind_page_request(before).read().unwrap();
            assert!(page.turns.len() <= REWIND_PAGE_SIZE);
            assert!(page
                .turns
                .windows(2)
                .all(|pair| pair[0].history_idx < pair[1].history_idx));
            if before.is_none() {
                assert_eq!(page.turns.last().unwrap().label, "live user");
                assert_eq!(page.turns.last().unwrap().history_idx, HISTORY_LEN);
            }
            indices.extend(page.turns.iter().rev().map(|turn| turn.history_idx));
            match page.next_before {
                Some(cursor) => {
                    assert!(before.is_none_or(|previous| cursor < previous));
                    before = Some(cursor);
                }
                None => break,
            }
        }
        smelt_perf::perf::set_enabled(false);
        assert_perf_value_absent("store:history:decoded_rows");
        assert_eq!(
            indices,
            (0..=HISTORY_LEN)
                .rev()
                .filter(|index| index % 2 == 0)
                .collect::<Vec<_>>()
        );
        assert_eq!(app.tui.conversation.document().history().items().len(), 1);
    }

    #[test]
    fn resumed_session_keeps_every_user_turn_rewindable() {
        const HISTORY_LEN: usize = 1_024;
        let mut app = large_saved_session_app(HISTORY_LEN);
        let id = app.session_id();

        assert!(app.load_session_by_id(&id));
        assert!(app.tui.conversation.document().is_stored());
        assert!(app.tui.conversation.document().history().items().is_empty());

        let turns = app.tui.rewind_turns().unwrap();
        assert_eq!(turns.len(), HISTORY_LEN / 2);
        assert_eq!(
            turns.first(),
            Some(&RewindTurn {
                history_idx: 0,
                label: "old user 0".into(),
            })
        );
        assert_eq!(turns.last().map(|turn| turn.history_idx), Some(1_022));

        app.rewind_to_history_index(Some(0), false);
        app.wait_for_rewind();
        assert_eq!(app.prompt_source(), "old user 0");
        app.flush_persist();

        let snapshot = session_reader(&app, &id)
            .state()
            .expect("read rewound session");
        assert_eq!(snapshot.head.history_len.get(), 0);
        assert_eq!(snapshot.head.transcript_record_count.get(), 0);

        assert!(app.load_session_by_id(&id));
        assert_eq!(app.session_message_count(), 0);
        assert!(app.model_history().is_empty());
        assert!(app.tui.rewind_turns().unwrap().is_empty());
    }

    #[test]
    fn stored_rewind_selection_keeps_input_responsive_and_preserves_a_new_draft() {
        let mut app = compacted_saved_session_app(128);
        let session_id = app.session_id();
        assert!(app.load_session_by_id(&session_id));
        app.run_prompt_command("/rewind");
        app.wait_for_lua_dialog();
        app.press(crossterm::event::KeyCode::Up);
        app.press(crossterm::event::KeyCode::Enter);
        app.drive_lua_tasks();
        assert!(app.state().active_modal.is_none());
        assert_eq!(app.prompt_source(), "", "stored rewind must prepare off UI");
        app.type_text("new draft");
        assert_eq!(app.prompt_source(), "new draft");
        app.wait_for_rewind();
        assert_eq!(app.prompt_source(), "new draft");
        assert_eq!(app.session_message_count(), 128);
        assert!(!app.tui.busy_stack.is_busy());
    }

    #[test]
    fn stored_rewind_reads_once_record_shifts_are_durable() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.ensure_writer_ready();
        let release = app.pause_persistence();
        let records = app.tui.conversation.transcript().history().record_count();
        app.tui.truncate_transcript_records(records - 1);
        app.save_session();
        assert_eq!(
            app.tui.conversation.transcript().history().stored_layout(),
            None
        );

        app.rewind_to_history_index(Some(50), false);
        assert!(matches!(
            app.tui
                .pending_rewind
                .as_ref()
                .map(|pending| &pending.stage),
            Some(RewindStage::Settling(_))
        ));
        app.tui.drain_persist_reports();
        assert!(matches!(
            app.tui
                .pending_rewind
                .as_ref()
                .map(|pending| &pending.stage),
            Some(RewindStage::Settling(_))
        ));

        release.send(()).unwrap();
        app.wait_for_rewind();
        assert_eq!(app.session_message_count(), 50);
        assert_eq!(app.prompt_source(), "old user 50");
        assert!(!app.tui.busy_stack.is_busy());
    }

    fn take_rewind_result(app: &mut crate::app::test_harness::TestApp) -> RewindWorkerResult {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = app.tui.platform.try_recv_app_event() {
                match event {
                    super::super::AppEvent::RewindPrepared(result) => return *result,
                    event => app.handle_app_event(event),
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rewind worker timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn double_escape_cancels_stored_rewind_without_applying_a_late_result() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.rewind_to_history_index(Some(100), false);
        let result = take_rewind_result(&mut app);
        app.press(crossterm::event::KeyCode::Esc);
        app.press(crossterm::event::KeyCode::Esc);
        app.drive_lua_tasks();
        assert!(app.tui.pending_rewind.is_none());
        app.tui.handle_rewind_worker_result(result);
        assert_eq!(app.session_message_count(), 128);
        assert_eq!(app.prompt_source(), "");
        assert!(!app.tui.busy_stack.is_busy());
    }

    #[test]
    fn stored_rewind_result_cannot_replace_a_newer_selection() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.rewind_to_history_index(Some(100), false);
        let result = take_rewind_result(&mut app);
        app.rewind_to_history_index(Some(50), false);
        app.tui.handle_rewind_worker_result(result);
        assert!(app.tui.pending_rewind.is_some());
        assert_eq!(app.session_message_count(), 128);
        app.wait_for_rewind();
        assert_eq!(app.session_message_count(), 50);
        assert_eq!(app.prompt_source(), "old user 50");
        assert!(!app.tui.busy_stack.is_busy());
    }

    #[test]
    fn session_replacement_rejects_a_late_stored_rewind_result() {
        let mut app = compacted_saved_session_app(128);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        app.rewind_to_history_index(Some(100), false);
        let result = take_rewind_result(&mut app);
        app.run_prompt_command("/clear");
        assert_ne!(app.tui.conversation.session().id, id);
        app.tui.handle_rewind_worker_result(result);
        assert_eq!(app.session_message_count(), 0);
        assert_eq!(app.prompt_source(), "");
        assert!(!app.tui.busy_stack.is_busy());
    }

    #[test]
    fn repeated_rewind_dialog_keeps_older_sparse_turn_rewindable() {
        const HISTORY_LEN: usize = 128;
        const TARGET_HISTORY_INDEX: usize = 100;
        const PREVIOUS_USER_INDEX: usize = TARGET_HISTORY_INDEX - 2;
        let mut app = large_saved_session_app(HISTORY_LEN);
        let session_id = app.session_id();

        assert!(app.load_session_by_id(&session_id));
        let slice = session_reader(&app, &session_id)
            .transcript_record_slice_with_total(
                smelt_store::TranscriptRecordRange::from(
                    TARGET_HISTORY_INDEX..TARGET_HISTORY_INDEX + 12,
                ),
                HISTORY_LEN,
            )
            .expect("load deterministic sparse window");
        let address = {
            let store = app
                .tui
                .conversation
                .document()
                .history()
                .store()
                .expect("loaded session store address");
            store.clone()
        };
        let loaded = LoadedTranscript::from_record_slice(slice, address)
            .expect("install deterministic sparse window");
        app.tui
            .conversation
            .transcript_mut()
            .replace_loaded_transcript(loaded);
        assert_eq!(
            app.tui
                .conversation
                .transcript()
                .history()
                .block_origin_at(0),
            Some(smelt_core::BlockOrigin::History(TARGET_HISTORY_INDEX))
        );

        app.run_prompt_command("/rewind");
        app.wait_for_lua_dialog();
        assert!(app.state().active_modal.is_some());
        for _ in 0..HISTORY_LEN / 2 - TARGET_HISTORY_INDEX / 2 {
            app.press(crossterm::event::KeyCode::Up);
        }
        app.press(crossterm::event::KeyCode::Enter);
        app.drive_lua_tasks();
        app.wait_for_rewind();
        assert_eq!(
            app.prompt_source(),
            format!("old user {TARGET_HISTORY_INDEX}")
        );
        let retained_origins = {
            let transcript = app.tui.conversation.transcript().history();
            transcript
                .window()
                .iter()
                .filter_map(|id| transcript.block_origin(*id))
                .collect::<Vec<_>>()
        };
        assert!(!retained_origins.is_empty());
        assert!(retained_origins.iter().all(|origin| {
            !matches!(origin, smelt_core::BlockOrigin::History(index) if *index >= TARGET_HISTORY_INDEX)
        }));
        app.flush_persist();
        let rewound = session_reader(&app, &session_id)
            .state()
            .expect("read first rewind");
        assert_eq!(
            rewound.head.history_len.get() as usize,
            TARGET_HISTORY_INDEX
        );
        assert_eq!(
            rewound.head.transcript_record_count.get() as usize,
            TARGET_HISTORY_INDEX
        );

        app.run_prompt_command("/rewind");
        app.wait_for_lua_dialog();
        assert!(app.state().active_modal.is_some());
        app.press(crossterm::event::KeyCode::Up);
        app.press(crossterm::event::KeyCode::Enter);
        app.drive_lua_tasks();
        app.wait_for_rewind();

        assert_eq!(
            app.prompt_source(),
            format!("old user {PREVIOUS_USER_INDEX}\nold user {TARGET_HISTORY_INDEX}"),
            "the second rewind keeps the first rewound prompt below"
        );
        assert!(
            app.toast().is_none(),
            "repeated rewind should not report an error: {:?}",
            app.toast()
        );
    }

    #[test]
    fn rewind_turn_enumeration_reports_store_failure_without_partial_results() {
        let mut app = compacted_saved_session_app(1_024);
        let id = app.session_id();
        assert!(app.load_session_by_id(&id));
        std::fs::remove_file(app.tui.core.sessions.store().database_path())
            .expect("remove session database");

        app.run_lua_result(
            r#"
            smelt.spawn(function()
                local page, err = smelt.session.rewind_points()
                turns_read = { page == nil, err or "" }
            end)
            "#,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app
            .eval_lua::<Option<mlua::Table>>("return turns_read")
            .unwrap()
            .is_none()
        {
            app.advance_lua(deadline, "turn enumeration");
        }
        let (no_page, error): (bool, String) =
            app.eval_lua("return turns_read[1], turns_read[2]").unwrap();

        assert!(no_page, "turn enumeration must fail as one operation");
        assert!(error.contains("open rewind index"), "{error}");
    }

    #[test]
    fn sparse_resumed_rewind_persists_replacement_history_and_transcript_suffix() {
        const HISTORY_LEN: usize = 1_024;
        const INITIAL_HISTORY_INDEX: usize = 100;
        const TARGET_HISTORY_INDEX: usize = 98;
        let mut app = large_saved_session_app(HISTORY_LEN);
        let id = app.session_id();
        let expected_record_prefix = stored_transcript(&session_reader(&app, &id))
            .into_iter()
            .take(TARGET_HISTORY_INDEX)
            .collect::<Vec<_>>();

        assert!(app.load_session_by_id(&id));
        assert!(app.tui.conversation.document().history().items().is_empty());
        assert_eq!(
            app.rewind_to_history(INITIAL_HISTORY_INDEX),
            Some(("old user 100".into(), Vec::new()))
        );
        assert!(app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .any(|id| {
                app.tui
                    .conversation
                    .transcript()
                    .history()
                    .block_origin(*id)
                    == Some(smelt_core::BlockOrigin::History(TARGET_HISTORY_INDEX))
            }));
        assert_eq!(
            app.rewind_to_history(TARGET_HISTORY_INDEX),
            Some(("old user 98".into(), Vec::new()))
        );

        let replacement_user_idx = app.tui.conversation.commit_request_history_item(
            user("replacement user"),
            Some(Block::User {
                text: "replacement user".into(),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            }),
        );
        let replacement_assistant_idx = app.tui.conversation.commit_request_history_item(
            assistant("replacement assistant"),
            Some(Block::Text {
                content: "replacement assistant".into(),
            }),
        );
        assert_eq!(replacement_user_idx, TARGET_HISTORY_INDEX);
        assert_eq!(replacement_assistant_idx, TARGET_HISTORY_INDEX + 1);
        app.tui.sync_session_snapshot();
        app.tui.save_session_and_flush();

        let reader = session_reader(&app, &id);
        let snapshot = reader.state().expect("read replaced session");
        assert_eq!(
            snapshot.head.history_len.get() as usize,
            TARGET_HISTORY_INDEX + 2
        );
        assert_eq!(
            snapshot.head.transcript_record_count.get() as usize,
            TARGET_HISTORY_INDEX + 2
        );
        let records = stored_transcript(&reader);
        assert_eq!(
            &records[..TARGET_HISTORY_INDEX],
            expected_record_prefix.as_slice()
        );
        assert_eq!(
            records[TARGET_HISTORY_INDEX].history_idx,
            Some(TARGET_HISTORY_INDEX as u64)
        );
        assert_eq!(
            records[TARGET_HISTORY_INDEX].preview_text(),
            "replacement user"
        );
        assert_eq!(
            records[TARGET_HISTORY_INDEX + 1].history_idx,
            Some(TARGET_HISTORY_INDEX as u64 + 1)
        );
        assert_eq!(
            records[TARGET_HISTORY_INDEX + 1].preview_text(),
            "replacement assistant"
        );

        assert!(app.load_session_by_id(&id));
        assert_eq!(
            app.tui
                .session_history_range(TARGET_HISTORY_INDEX..TARGET_HISTORY_INDEX + 2)
                .unwrap(),
            vec![user("replacement user"), assistant("replacement assistant")]
        );
    }

    #[test]
    fn rewind_turns_use_history_identity_and_restore_original_user_input() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.tui.conversation.session().clone();
        session.history = vec![
            HistoryItem::user(protocol::compaction_summary_content("compacted context")),
            HistoryItem::User {
                content: Content::Parts(vec![
                    protocol::ContentPart::Text {
                        text: "expanded command".into(),
                    },
                    protocol::ContentPart::ImageUrl {
                        url: "data:image/png;base64,AAAA".into(),
                        label: Some("diagram".into()),
                    },
                ]),
                display: Some("/inspect".into()),
                command: true,
                sent_at_ms: None,
                image_placement: None,
            },
            assistant("done"),
        ];
        app.tui
            .conversation
            .document_mut()
            .replace_session(session, None);
        app.show_history();

        assert_eq!(
            app.tui.rewind_turns().unwrap(),
            vec![RewindTurn {
                history_idx: 1,
                label: "/inspect [diagram]".into(),
            }]
        );
        assert_eq!(
            app.rewind_to_history(1),
            Some((
                "/inspect".into(),
                vec![("diagram".into(), "data:image/png;base64,AAAA".into())],
            ))
        );
    }

    #[test]
    fn rewind_to_start_persists_empty_history_and_record_delete() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.first_user_message = Some("old user".into());
        session.history = vec![user("old user"), assistant("old assistant")];

        app.load_session(session);
        app.tui
            .shutdown_persist()
            .expect("persist and close loaded fixture actor");

        let id = app.session_id();
        app.rewind_to_start();
        app.save_session();
        app.flush_persist();

        let reader = session_reader(&app, &id);
        let state = reader.state().expect("read rewound state");
        assert!(stored_history(&reader).is_empty());
        assert!(stored_transcript(&reader).is_empty());
        assert_eq!(state.head.history_len.get(), 0);
        assert_eq!(state.head.transcript_record_count.get(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_stops_awaited_jobs_of_removed_turns_and_keeps_servers() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.history = vec![user("one"), assistant("a1"), user("two"), assistant("a2")];
        app.load_session(session);
        let spawn = |app: &crate::app::test_harness::TestApp, notify: bool| {
            let jobs = app.tui.core.jobs.clone();
            let cwd = app.tui.core.env.cwd().to_path_buf();
            async move {
                jobs.spawn_background_with_notification(
                    "sleep 30",
                    None,
                    &smelt_tools::process::ShellSpec::default(),
                    &cwd,
                    std::time::Instant::now(),
                    notify,
                )
                .await
                .expect("spawn background job")
            }
        };
        spawn(&app, true).await;
        let server = spawn(&app, false).await;

        app.rewind_to_history(2).expect("rewind to second turn");

        let running: Vec<String> = app.tui.core.jobs.list().into_iter().map(|j| j.id).collect();
        assert_eq!(running, vec![server]);
        assert_eq!(
            app.toast().map(|n| n.summary).as_deref(),
            Some("rewind stopped 1 background task")
        );
        app.tui.stop_shell_jobs();
    }

    #[test]
    fn rewind_reports_native_background_work_it_stops() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.history = vec![user("one"), assistant("a1"), user("two"), assistant("a2")];
        app.load_session(session);
        app.tui.core.native_session = Some(app.session_id());
        app.tui
            .core
            .set_native_processes(vec![protocol::NativeProcess {
                id: "claude-code:task".into(),
                command: "npm run dev".into(),
                description: None,
                started_at_ms: 0,
                background: true,
                agent_id: None,
                call_id: Some("bash-1".into()),
                output: String::new(),
            }]);

        app.rewind_to_history_index(Some(2), false);
        app.wait_for_rewind();

        assert_eq!(
            app.toast().map(|n| n.summary).as_deref(),
            Some("rewind stopped 1 background task")
        );
    }

    #[test]
    fn rewind_restores_context_snapshot_without_rewinding_cumulative_spend() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![user("a"), assistant("b")];
        session.session_usage.prompt_tokens = Some(10);
        session.session_usage.completion_tokens = Some(1);
        session.context_tokens = Some(50);
        session.context_tokens_history_len = Some(2);
        session.session_cost_usd = 0.5;
        session.snapshot_context_at(session.history.len());

        session.history.extend([user("c"), assistant("d")]);
        session.session_usage.prompt_tokens = Some(30);
        session.session_usage.completion_tokens = Some(3);
        session.context_tokens = Some(100);
        session.context_tokens_history_len = Some(4);
        session.session_cost_usd = 1.0;
        session.snapshot_context_at(session.history.len());

        let hist_idx = 2;
        session.history.truncate(hist_idx);
        session.restore_context_after_rewind(hist_idx, false);

        assert_eq!(session.history.len(), 2);
        assert_eq!(session.session_usage.prompt_tokens, Some(30));
        assert_eq!(session.session_usage.completion_tokens, Some(3));
        assert_eq!(session.context_tokens, Some(50));
        assert_eq!(session.context_tokens_history_len, Some(2));
        assert_eq!(session.session_cost_usd, 1.0);
    }

    #[test]
    fn sparse_rewind_race_rejects_stale_window_and_persists_new_tail() {
        const TARGET_HISTORY_INDEX: usize = 13;
        const FAR_HISTORY_INDEX: usize = 1_000;
        let expected = "exact first line\nexact second line\nexact final line";
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(
            (0usize..1_200)
                .map(|index| {
                    if index == TARGET_HISTORY_INDEX || index.is_multiple_of(2) {
                        user(if index == TARGET_HISTORY_INDEX {
                            expected
                        } else {
                            "ordinary user turn"
                        })
                    } else {
                        assistant("ordinary assistant turn")
                    }
                })
                .collect(),
        );
        app.show_history();
        let target_id = app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .copied()
            .find(|id| {
                app.tui
                    .conversation
                    .transcript()
                    .history()
                    .block_origin(*id)
                    == Some(smelt_core::BlockOrigin::History(TARGET_HISTORY_INDEX))
                    && app.tui.conversation.transcript().history().block_kind(*id) == Some("user")
            })
            .expect("rewind target block");
        let far_id = app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .copied()
            .find(|id| {
                app.tui
                    .conversation
                    .transcript()
                    .history()
                    .block_origin(*id)
                    == Some(smelt_core::BlockOrigin::History(FAR_HISTORY_INDEX))
            })
            .expect("far sparse block");
        app.save_session_and_flush();

        let session_id = app.session_id();
        let expected_record_prefix = stored_transcript(&session_reader(&app, &session_id))
            .into_iter()
            .take(TARGET_HISTORY_INDEX)
            .collect::<Vec<_>>();
        assert_eq!(expected_record_prefix.len(), TARGET_HISTORY_INDEX);
        let loaded = crate::app::transcript::LoadedTranscript::stored_tail(
            app.tui.core.sessions.address(session_id.clone()),
            100,
            32,
        )
        .expect("load sparse transcript");
        app.clear_transcript();
        app.tui
            .conversation
            .transcript_mut()
            .replace_loaded_transcript(loaded);
        assert!(!app
            .tui
            .conversation
            .transcript_mut()
            .activate_record_window_for_block_idx(100, target_id.get(), 32));
        assert!(app
            .tui
            .conversation
            .transcript_mut()
            .service_pending_window_load_for_test());
        assert!(app
            .tui
            .conversation
            .transcript()
            .history()
            .contains(target_id));
        let release_commit = app.pause_persistence();
        app.rewind_to_history_index(Some(TARGET_HISTORY_INDEX), false);
        app.wait_for_rewind();
        app.render_silent();
        assert_eq!(app.prompt_source(), expected);
        let remaining_origins = app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .filter_map(|id| {
                app.tui
                    .conversation
                    .transcript()
                    .history()
                    .block_origin(*id)
            })
            .collect::<Vec<_>>();
        assert!(
            remaining_origins.iter().all(|origin| {
                !matches!(origin, smelt_core::BlockOrigin::History(index) if *index >= TARGET_HISTORY_INDEX)
            }),
            "rewind retained stale transcript origins: {remaining_origins:?}"
        );

        assert!(!app
            .tui
            .conversation
            .transcript_mut()
            .activate_record_window_for_block_idx(100, far_id.get(), 32));
        app.push_transcript_block(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "newer generation while truncation is in flight".into(),
        });
        app.save_session();
        release_commit.send(()).expect("release truncating save");
        let outcome = app.flush_persist();
        assert!(
            matches!(
                outcome,
                smelt_session::writer::PersistenceFlushOutcome::Durable
            ),
            "newer save should converge after truncation: {outcome:?}"
        );
        assert!(
            app.toast().is_none(),
            "save race should not surface a persistence failure: {:?}",
            app.toast()
        );
        let reader = session_reader(&app, &session_id);
        let state = reader.state().expect("read rewound session state");
        assert_eq!(state.head.history_len.get() as usize, TARGET_HISTORY_INDEX);
        assert_eq!(
            state.head.transcript_record_count.get() as usize,
            TARGET_HISTORY_INDEX + 1
        );
        let records = stored_transcript(&reader);
        assert_eq!(records.len(), TARGET_HISTORY_INDEX + 1);
        assert_eq!(
            &records[..TARGET_HISTORY_INDEX],
            expected_record_prefix.as_slice()
        );
        let tail = records.last().expect("new transcript tail");
        assert_eq!(tail.history_idx, None);
        assert!(
            tail.preview_text()
                .contains("newer generation while truncation is in flight"),
            "unexpected transcript tail: {tail:#?}"
        );
    }

    #[test]
    fn app_rewind_marks_context_tokens_stale_for_different_model() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let old_identity = smelt_session::ContextTokenIdentity {
            model: Some("old-model".into()),
            api_base: Some("https://old.example".into()),
            provider_type: Some("old-provider".into()),
        };
        let mut session = app.tui.conversation.session().clone();
        session.history = vec![user("a"), assistant("b")];
        session.context_tokens = Some(50);
        session.context_tokens_history_len = Some(2);
        session.context_token_identity = Some(old_identity.clone());
        session.display_context_tokens = Some(50);
        session.display_context_token_identity = Some(old_identity);
        session.snapshot_context_at(session.history.len());
        session.history.extend([user("c"), assistant("d")]);
        app.load_session(session);

        let restored = app.rewind_to_history(2).expect("second user turn");

        assert_eq!(restored.0, "c");
        assert_eq!(
            app.tui.conversation.session().display_context_tokens(),
            Some(50)
        );
        assert!(app
            .tui
            .conversation
            .session()
            .display_context_tokens_stale(&app.active_context_token_identity()));
        assert!(app.tui.conversation.session().context_tokens.is_none());
    }

    #[test]
    fn app_rewind_restores_turn_tps_snapshot() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.tui.conversation.session().clone();
        session.history = vec![user("a"), assistant("b")];
        session.turn_metas.push((
            2,
            protocol::TurnMeta {
                elapsed_ms: 10,
                avg_tps: Some(20.0),
                display_tps: Some(20.0),
                interrupted: false,
            },
        ));
        session.history.extend([user("c"), assistant("d")]);
        session.turn_metas.push((
            4,
            protocol::TurnMeta {
                elapsed_ms: 20,
                avg_tps: Some(50.0),
                display_tps: Some(50.0),
                interrupted: false,
            },
        ));
        app.load_session(session);

        let restored = app.rewind_to_history(2).expect("second user turn");

        assert_eq!(restored.0, "c");
        assert_eq!(app.session_message_count(), 2);
        assert_eq!(app.tui.conversation.session().turn_metas.len(), 1);
        assert_eq!(app.tui.working.display_tps(), Some(20.0));
    }

    #[test]
    fn app_rewind_restores_carried_tps_snapshot_without_turn_samples() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.tui.conversation.session().clone();
        session.history = vec![user("a"), assistant("b")];
        session.turn_metas.push((
            2,
            protocol::TurnMeta {
                elapsed_ms: 10,
                avg_tps: Some(20.0),
                display_tps: Some(20.0),
                interrupted: false,
            },
        ));
        session.history.extend([user("c"), assistant("d")]);
        session.turn_metas.push((
            4,
            protocol::TurnMeta {
                elapsed_ms: 20,
                avg_tps: None,
                display_tps: Some(20.0),
                interrupted: false,
            },
        ));
        session.history.extend([user("e"), assistant("f")]);
        session.turn_metas.push((
            6,
            protocol::TurnMeta {
                elapsed_ms: 30,
                avg_tps: Some(50.0),
                display_tps: Some(50.0),
                interrupted: false,
            },
        ));
        app.load_session(session);

        let restored = app.rewind_to_history(4).expect("third user turn");

        assert_eq!(restored.0, "e");
        assert_eq!(app.session_message_count(), 4);
        assert_eq!(app.tui.conversation.session().turn_metas.len(), 2);
        assert_eq!(app.tui.working.turn_meta().unwrap().avg_tps, None);
        assert_eq!(app.tui.working.display_tps(), Some(20.0));
    }

    #[test]
    fn rewind_past_all_context_snapshots_clears_context_not_cumulative_usage() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![user("a"), assistant("b")];
        session.session_usage.prompt_tokens = Some(10);
        session.context_tokens = Some(50);
        session.context_tokens_history_len = Some(2);
        session.snapshot_context_at(session.history.len());

        session.history.clear();
        session.restore_context_after_rewind(0, false);

        assert_eq!(session.session_usage.prompt_tokens, Some(10));
        assert!(session.context_tokens.is_none());
        assert!(session.context_tokens_history_len.is_none());
    }

    #[test]
    fn rewind_past_checkpoint_restores_pre_checkpoint_snapshot() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![user("old"), assistant("old reply")];
        session.session_usage.prompt_tokens = Some(10);
        session.context_tokens = Some(50);
        session.context_tokens_history_len = Some(2);
        session.snapshot_context_at(session.history.len());

        session
            .history
            .extend([user("recent"), assistant("recent reply")]);
        session.context_tokens = Some(100);
        session.context_tokens_history_len = Some(4);
        session.checkpoint = Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "summary".into(),
            first_live_index: 2,
            created_at_ms: 7,
            tokens_before: Some(100),
            tokens_after_estimate: None,
            tokens_after_estimate_history_len: None,
            pre_checkpoint_context_tokens: Some(100),
            pre_checkpoint_context_history_len: Some(4),
        });
        session.clear_context_tokens_baseline();
        session.snapshot_context_at(session.history.len());
        session.context_tokens = Some(80);
        session.context_tokens_history_len = Some(4);
        session.snapshot_context_at(session.history.len());

        let hist_idx = 2;
        session.history.truncate(hist_idx);
        session.restore_context_after_rewind(hist_idx, false);

        assert!(session.checkpoint.is_none());
        assert_eq!(session.session_usage.prompt_tokens, Some(10));
        assert_eq!(session.context_tokens, Some(50));
        assert_eq!(session.context_tokens_history_len, Some(2));
    }

    #[test]
    fn rewind_past_checkpoint_without_snapshot_clears_context_tokens() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            user("old"),
            assistant("old reply"),
            user("recent"),
            assistant("recent reply"),
        ];
        session.session_usage.prompt_tokens = Some(30);
        session.session_cost_usd = 1.0;
        session.context_tokens = None;
        session.context_tokens_history_len = None;
        session.checkpoint = Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "summary".into(),
            first_live_index: 2,
            created_at_ms: 7,
            tokens_before: Some(100),
            tokens_after_estimate: None,
            tokens_after_estimate_history_len: None,
            pre_checkpoint_context_tokens: Some(100),
            pre_checkpoint_context_history_len: Some(4),
        });

        let hist_idx = 2;
        session.history.truncate(hist_idx);
        session.restore_context_after_rewind(hist_idx, false);

        assert!(session.checkpoint.is_none());
        assert!(session.context_snapshots.is_empty());
        assert_eq!(session.session_usage.prompt_tokens, Some(30));
        assert_eq!(session.session_cost_usd, 1.0);
        assert!(session.context_tokens.is_none());
        assert!(session.context_tokens_history_len.is_none());
    }

    #[test]
    fn rewind_keeps_checkpoint_clears_incompatible_context_snapshot() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            user("old"),
            assistant("old reply"),
            user("recent"),
            assistant("recent reply"),
            user("newest"),
        ];
        session.checkpoint = Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "summary".into(),
            first_live_index: 2,
            created_at_ms: 7,
            tokens_before: Some(100),
            tokens_after_estimate: None,
            tokens_after_estimate_history_len: None,
            pre_checkpoint_context_tokens: Some(100),
            pre_checkpoint_context_history_len: Some(4),
        });
        session.context_tokens = Some(80);
        session.context_tokens_history_len = Some(5);
        session.snapshot_context_at(session.history.len());

        let hist_idx = 2;
        session.history.truncate(hist_idx);
        session.restore_context_after_rewind(hist_idx, true);

        assert!(session.checkpoint.is_some());
        assert!(session.context_tokens.is_none());
        assert!(session.context_tokens_history_len.is_none());
    }
}
