use crate::app::transcript::{
    TranscriptProjectionHint, TranscriptSearchAnchor, TranscriptSearchBound,
};
use crate::app::transcript_search::{
    previous_search_position, SqliteTranscriptCandidateBlocks, TranscriptCandidateBlocks,
    TranscriptSearchContext, TranscriptSearchIndex, TranscriptSearchOrigin,
    TranscriptSearchSession, TranscriptSearchStore, TranscriptSearchWorker,
    TranscriptSearchWorkerRequest, TranscriptSearchWorkerResult,
};
use crate::app::TuiApp;
use crate::smelt_edit::{
    BufId, Buffer, DisplayRow, DocPosition, DocRange, RowIndex, TextRange, WinId, Window,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

// Search scans bounded display-row windows so large row-backed documents do not
// need to concatenate or materialize the whole transcript at once.
const SEARCH_SCAN_ROWS: RowIndex = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchDirection {
    Forward,
    Backward,
}

impl SearchDirection {
    fn reversed(self) -> Self {
        match self {
            Self::Forward => Self::Backward,
            Self::Backward => Self::Forward,
        }
    }
}

pub(super) enum PendingTranscriptSearch {
    /// A live search result that waits for a window load. Retrying re-applies it
    /// while its generation is still current, so a miss restores the preview.
    Live {
        generation: u64,
        candidates: SqliteTranscriptCandidateBlocks,
    },
    Submit {
        target: WinId,
        direction: SearchDirection,
        query: String,
    },
    /// Resume the installed session. Opposite repeats cancel each other,
    /// but cannot cancel the initial search while its first match loads.
    Advance {
        target: WinId,
        first: bool,
        repeats: isize,
    },
}

enum FullSearchRefresh {
    Unchanged,
    Changed(Option<DocRange>),
}

#[derive(Clone, Debug)]
pub(crate) struct SearchSession {
    pub(crate) target: WinId,
    pub(crate) target_buf: BufId,
    pub(crate) query: String,
    pub(crate) direction: SearchDirection,
    pub(crate) backend: SearchBackend,
}

#[derive(Clone, Debug)]
pub(crate) enum SearchBackend {
    Full {
        matches: Vec<TextRange>,
        current: Option<usize>,
        changedtick: u64,
    },
    Transcript(Box<TranscriptSearchSession>),
}

pub(crate) struct SearchRenderSession {
    pub(crate) target: WinId,
    query: String,
}

impl From<&SearchSession> for SearchRenderSession {
    fn from(session: &SearchSession) -> Self {
        Self {
            target: session.target,
            query: session.query.clone(),
        }
    }
}

impl SearchRenderSession {
    pub(crate) fn apply_to_window(&self, win: &mut Window, buf: &Buffer, visible_rows: u16) {
        let ranges = win.doc_ranges_to_row_ranges(
            buf,
            visible_rows,
            visible_buffer_matches(win, buf, visible_rows, &self.query),
        );
        win.set_search_ranges(ranges);
    }
}

impl SearchSession {
    pub(super) fn transcript_anchor(
        &self,
    ) -> Option<super::transcript::TranscriptSearchRangeAnchor> {
        let SearchBackend::Transcript(session) = &self.backend else {
            return None;
        };
        Some(super::transcript::TranscriptSearchRangeAnchor {
            matched: *session.matches.get(session.current?)?,
            query: self.query.clone(),
        })
    }

    pub(crate) fn current_range(&self) -> Option<TextRange> {
        match &self.backend {
            SearchBackend::Full {
                matches, current, ..
            } => current.and_then(|index| matches.get(index).cloned()),
            SearchBackend::Transcript(session) => session
                .current
                .and_then(|index| session.matches.get(index).copied())
                .map(|matched| TextRange::Rows(matched.range)),
        }
    }

    #[cfg(test)]
    pub(crate) fn full_matches(&self) -> &[TextRange] {
        match &self.backend {
            SearchBackend::Full { matches, .. } => matches,
            SearchBackend::Transcript(_) => &[],
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TranscriptSearchPreviewAnchor {
    anchor: TranscriptSearchAnchor,
    width: u16,
    target_screen_row: RowIndex,
    origin_block_idx: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct SearchPreviewAnchor {
    target: WinId,
    target_buf: BufId,
    origin: DocPosition,
    scroll_top: RowIndex,
    transcript: Option<TranscriptSearchPreviewAnchor>,
}

#[derive(Clone, Debug)]
struct LiveSearchState {
    generation: u64,
    target: WinId,
    target_buf: BufId,
    direction: SearchDirection,
    context: TranscriptSearchContext,
    query: String,
    awaiting_worker: bool,
    confirmed: bool,
    original: SearchPreviewAnchor,
}

pub(crate) struct SearchState {
    pub(crate) session: Option<SearchSession>,
    pub(super) transcript_index: Option<TranscriptSearchIndex>,
    pub(super) dirty_text: Option<super::transcript_search::DirtyTranscriptText>,
    pub(super) transcript_store: Option<TranscriptSearchStore>,
    live: Option<LiveSearchState>,
    worker: Option<TranscriptSearchWorker>,
    next_generation: u64,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            session: None,
            transcript_index: None,
            dirty_text: None,
            transcript_store: None,
            live: None,
            worker: None,
            next_generation: 1,
        }
    }
}

impl SearchState {
    #[cfg(test)]
    pub(crate) fn awaiting_worker(&self) -> bool {
        self.live.as_ref().is_some_and(|live| live.awaiting_worker)
    }

    fn advance_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("transcript search generation overflow");
        generation
    }

    fn cancel_worker(&mut self) -> u64 {
        let generation = self.advance_generation();
        if let Some(worker) = &self.worker {
            worker.cancel();
        }
        generation
    }

    fn request_worker(
        &mut self,
        event_tx: tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
        request: TranscriptSearchWorkerRequest,
    ) {
        let worker = self
            .worker
            .get_or_insert_with(|| TranscriptSearchWorker::spawn(event_tx));
        worker.request(request);
    }
}

impl TuiApp {
    pub(crate) fn open_search_input(&mut self, direction: SearchDirection) -> bool {
        let Some(target) = self.search_target() else {
            return false;
        };
        self.open_search_cmdline(target, direction);
        true
    }

    pub(crate) fn clear_search(&mut self) {
        self.pending_transcript_search = None;
        let Some(session) = self.overlays.take_search_session() else {
            return;
        };
        if let Some(win) = self.ui.win_mut(session.target) {
            win.clear_search_ranges();
        }
    }

    fn transcript_search_context(&self) -> TranscriptSearchContext {
        TranscriptSearchContext {
            session_id: self.conversation.session().id.clone(),
        }
    }

    fn capture_search_preview_anchor(&mut self, target: WinId) -> Option<SearchPreviewAnchor> {
        let target_buf = self.ui.win(target)?.buf;
        let origin = self.search_origin(target)?;
        let scroll_top = self.ui.win(target)?.scroll_top();
        let transcript = if self.transcript_document_is_attached_to(target) {
            let width = self.transcript_width() as u16;
            let anchor = self
                .conversation
                .transcript_search_anchor_at_row(&self.lua, width, origin.row);
            let origin_block_idx = anchor
                .block_id()
                .map(|block_id| block_id.get())
                .or_else(|| {
                    self.conversation
                        .transcript_search_block_at_row(&self.lua, width, origin.row, true)
                        .map(|block_id| block_id.get())
                });
            Some(TranscriptSearchPreviewAnchor {
                anchor,
                width,
                target_screen_row: origin.row.saturating_sub(scroll_top),
                origin_block_idx,
            })
        } else {
            None
        };
        Some(SearchPreviewAnchor {
            target,
            target_buf,
            origin,
            scroll_top,
            transcript,
        })
    }

    /// The top row of the view a live search started from, in the current
    /// row coordinates, so each preview scrolls from that view rather than
    /// from where the previous keystroke's preview left it.
    fn search_preview_view_top(&mut self, original: SearchPreviewAnchor) -> RowIndex {
        let Some(transcript) = original.transcript else {
            return original.scroll_top;
        };
        let viewport_rows = self
            .ui
            .win(original.target)
            .and_then(|win| win.viewport)
            .map_or(1, |viewport| viewport.rect.height.max(1));
        self.conversation
            .transcript_row_for_search_position(
                &self.lua,
                transcript.width,
                viewport_rows,
                transcript.anchor,
            )
            .map_or(original.scroll_top, |row| {
                // Window loads since the search began shift rows by as much
                // as they shifted the origin's.
                (original.scroll_top.saturating_add(row)).saturating_sub(original.origin.row)
            })
    }

    fn restore_search_preview_anchor(&mut self, original: SearchPreviewAnchor) {
        if self
            .ui
            .win(original.target)
            .is_none_or(|window| window.buf != original.target_buf)
        {
            return;
        }
        if let Some(transcript) = original.transcript {
            let window_scroll_before = self.transcript_scroll_top();
            let hint = TranscriptProjectionHint::SearchProjectedRow {
                width: transcript.width,
                anchor: transcript.anchor,
                start_byte_col: original.origin.byte_col,
                row: original.origin.row,
                prefer_projected_row: false,
            };
            self.record_transcript_scroll_intent_with_hint(
                "search_restore",
                crate::app::transcript_scroll_trace::TranscriptScrollIntent::SearchJump {
                    anchor: transcript.anchor,
                    target_screen_row: transcript.target_screen_row,
                    match_start_byte_col: original.origin.byte_col,
                    match_end_byte_col: original.origin.byte_col,
                },
                window_scroll_before,
                hint,
            );
            return;
        }
        self.reveal_position(
            original.target,
            original.origin,
            crate::app::reveal::RevealOptions::default(),
        );
        if let Some(window) = self.ui.win_mut(original.target) {
            window.pin_scroll(original.scroll_top);
        }
    }

    pub(crate) fn begin_live_search(&mut self, target: WinId, direction: SearchDirection) {
        let Some(original) = self.capture_search_preview_anchor(target) else {
            return;
        };
        self.clear_search();
        let context = self.transcript_search_context();
        let search = self.overlays.search_state_mut();
        let generation = search.cancel_worker();
        search.live = Some(LiveSearchState {
            generation,
            target,
            target_buf: original.target_buf,
            direction,
            context,
            query: String::new(),
            awaiting_worker: false,
            confirmed: false,
            original,
        });
    }

    pub(crate) fn update_live_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
    ) {
        let current_context = self.transcript_search_context();
        let original = {
            let Some(live) = self.overlays.search_state().live.as_ref() else {
                return;
            };
            if live.target != target
                || live.direction != direction
                || self.ui.win(target).map(|window| window.buf) != Some(live.target_buf)
                || live.context != current_context
                || live.query == query
            {
                return;
            }
            live.original
        };

        let generation = {
            let search = self.overlays.search_state_mut();
            let generation = search.cancel_worker();
            let live = search.live.as_mut().expect("live search exists");
            live.generation = generation;
            live.query.clone_from(&query);
            live.awaiting_worker = false;
            generation
        };

        if query.is_empty() || query.contains('\n') {
            self.clear_search();
            self.restore_search_preview_anchor(original);
            return;
        }
        if !self.transcript_document_is_attached_to(target) {
            self.submit_search(target, direction, query);
            return;
        }

        if !self.conversation.transcript_records_persisted() {
            // When no record is saved, the dirty scan is a complete candidate set.
            let complete = self
                .conversation
                .transcript()
                .history()
                .every_record_unsaved();
            self.apply_live_transcript_candidates(
                generation,
                current_context,
                query,
                direction,
                SqliteTranscriptCandidateBlocks {
                    available: complete,
                    candidates: if complete {
                        TranscriptCandidateBlocks::complete([])
                    } else {
                        TranscriptCandidateBlocks::default()
                    },
                },
            );
            return;
        }

        let Some(store_address) = self.conversation.transcript().store_address().cloned() else {
            return;
        };
        let request = TranscriptSearchWorkerRequest {
            generation,
            context: current_context,
            store_address,
            query,
            origin_block_idx: original
                .transcript
                .and_then(|anchor| anchor.origin_block_idx),
            direction,
        };
        let event_tx = self.platform.app_event_sender();
        let search = self.overlays.search_state_mut();
        if let Some(live) = search.live.as_mut() {
            live.awaiting_worker = true;
        }
        search.request_worker(event_tx, request);
    }

    fn apply_live_transcript_candidates(
        &mut self,
        generation: u64,
        context: TranscriptSearchContext,
        query: String,
        direction: SearchDirection,
        mut candidates: SqliteTranscriptCandidateBlocks,
    ) {
        let Some(live) = self.overlays.search_state().live.clone() else {
            return;
        };
        if live.generation != generation
            || live.context != context
            || live.query != query
            || live.direction != direction
            || context != self.transcript_search_context()
            || self
                .ui
                .win(live.target)
                .is_none_or(|window| window.buf != live.target_buf)
            || !self.transcript_document_is_attached_to(live.target)
        {
            return;
        }

        candidates
            .candidates
            .insert_blocks(self.dirty_transcript_candidate_blocks(&query));
        candidates.available |= !candidates.candidates.is_empty();
        let retry = candidates.clone();
        let mut deferred = false;
        if let Some(mut transcript_session) = self.new_transcript_search_session_with_candidates(
            &query,
            live.original.origin,
            direction,
            candidates,
            live.original
                .transcript
                .map(|anchor| TranscriptSearchOrigin {
                    anchor: anchor.anchor,
                    block_idx: anchor.origin_block_idx,
                }),
        ) {
            let current = self.advance_transcript_search(
                &mut transcript_session,
                &query,
                live.original.origin,
                direction,
                None,
            );
            deferred = current.is_none() && self.conversation.transcript_window_load_is_pending();
            self.overlays.install_search_session(SearchSession {
                target: live.target,
                target_buf: live.target_buf,
                query,
                direction,
                backend: SearchBackend::Transcript(Box::new(transcript_session)),
            });
            if let Some(matched) = current {
                let view_top = self.search_preview_view_top(live.original);
                self.jump_to_transcript_search_match(matched, Some(view_top));
            } else if !deferred {
                self.restore_search_preview_anchor(live.original);
            }
        } else if self.conversation.transcript_window_load_is_pending() {
            deferred = true;
        } else {
            self.clear_search();
            self.restore_search_preview_anchor(live.original);
        }
        if deferred {
            // Stay live, so a confirm during a window load waits for this result.
            self.defer_live_transcript_search(generation, retry);
            return;
        }

        let search = self.overlays.search_state_mut();
        if let Some(active) = search
            .live
            .as_mut()
            .filter(|active| active.generation == generation)
        {
            active.awaiting_worker = false;
            if active.confirmed {
                search.live = None;
                search.dirty_text = None;
            }
        }
    }

    pub(crate) fn handle_transcript_search_worker_result(
        &mut self,
        result: TranscriptSearchWorkerResult,
    ) {
        self.apply_live_transcript_candidates(
            result.generation,
            result.context,
            result.query,
            result.direction,
            result.candidates,
        );
    }

    pub(crate) fn confirm_live_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
    ) {
        if query.is_empty() || query.contains('\n') {
            self.cancel_live_search(true);
            return;
        }
        self.record_search_jump(target, true);
        let search = self.overlays.search_state_mut();
        let Some(live) = search.live.as_mut() else {
            self.submit_search(target, direction, query);
            return;
        };
        if live.target != target || live.direction != direction || live.query != query {
            self.submit_search(target, direction, query);
            return;
        }
        live.confirmed = true;
        if !live.awaiting_worker {
            search.live = None;
            search.dirty_text = None;
        }
    }

    pub(crate) fn cancel_live_search(&mut self, restore_original: bool) {
        let live = {
            let search = self.overlays.search_state_mut();
            let live = search.live.take();
            search.dirty_text = None;
            search.cancel_worker();
            live
        };
        self.clear_search();
        if restore_original {
            if let Some(live) = live {
                self.restore_search_preview_anchor(live.original);
            }
        }
    }

    pub(crate) fn handle_search_key_for_target(&mut self, target: WinId, k: KeyEvent) -> bool {
        if !self
            .ui
            .win(target)
            .is_some_and(Window::plain_keys_are_commands)
        {
            return false;
        }
        match (k.code, k.modifiers) {
            (KeyCode::Esc, _)
                if self
                    .overlays
                    .search_session()
                    .is_some_and(|session| session.target == target) =>
            {
                self.clear_search();
                true
            }
            (KeyCode::Char('n'), KeyModifiers::NONE) => self.repeat_search(target, false),
            (KeyCode::Char('N'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.repeat_search(target, true)
            }
            (KeyCode::Char('*'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.search_word_under_cursor(target, SearchDirection::Forward)
            }
            (KeyCode::Char('#'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.search_word_under_cursor(target, SearchDirection::Backward)
            }
            _ => false,
        }
    }

    fn defer_transcript_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
    ) {
        self.conversation.drop_pending_transcript_projection();
        self.pending_transcript_search = Some(PendingTranscriptSearch::Submit {
            target,
            direction,
            query,
        });
        self.request_urgent_render();
    }

    fn defer_live_transcript_search(
        &mut self,
        generation: u64,
        candidates: SqliteTranscriptCandidateBlocks,
    ) {
        self.conversation.drop_pending_transcript_projection();
        self.pending_transcript_search = Some(PendingTranscriptSearch::Live {
            generation,
            candidates,
        });
        self.request_urgent_render();
    }

    fn defer_transcript_search_advance(&mut self, target: WinId, repeats: isize) {
        self.conversation.drop_pending_transcript_projection();
        self.pending_transcript_search = Some(PendingTranscriptSearch::Advance {
            target,
            first: repeats == 0,
            repeats,
        });
        self.request_urgent_render();
    }

    pub(super) fn retry_pending_transcript_search(&mut self) {
        let Some(pending) = self.pending_transcript_search.take() else {
            return;
        };
        match pending {
            PendingTranscriptSearch::Live {
                generation,
                candidates,
            } => {
                let Some(live) = self
                    .overlays
                    .search_state()
                    .live
                    .as_ref()
                    .filter(|live| live.generation == generation)
                else {
                    return;
                };
                let (context, query, direction) =
                    (live.context.clone(), live.query.clone(), live.direction);
                self.apply_live_transcript_candidates(
                    generation, context, query, direction, candidates,
                );
            }
            PendingTranscriptSearch::Submit {
                target,
                direction,
                query,
            } => self.submit_search(target, direction, query),
            PendingTranscriptSearch::Advance {
                target,
                mut first,
                mut repeats,
            } => {
                while first || repeats != 0 {
                    let _ = self.repeat_search(target, !first && repeats < 0);
                    if self.pending_transcript_search.is_some() {
                        self.pending_transcript_search = Some(PendingTranscriptSearch::Advance {
                            target,
                            first,
                            repeats,
                        });
                        break;
                    }
                    if first {
                        first = false;
                    } else {
                        repeats -= repeats.signum();
                    }
                }
            }
        }
        self.request_urgent_render();
    }

    pub(crate) fn submit_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
    ) {
        self.submit_search_from(target, direction, query, None);
    }

    /// Vim `*` / `#`: search for the word under the cursor as a whole word, or
    /// the next one on its row, and move to its next (`*`) or previous (`#`) occurrence.
    fn search_word_under_cursor(&mut self, target: WinId, direction: SearchDirection) -> bool {
        let Some(cursor) = self.search_origin(target) else {
            return false;
        };
        let line = self
            .with_display_document_for_win(target, |document| {
                document
                    .materialize(cursor.row..cursor.row.saturating_add(1))
                    .rows
                    .into_iter()
                    .next()
                    .map(|row| row.text)
            })
            .flatten()
            .unwrap_or_default();
        let col = smelt_buffer::text::snap_grapheme(&line, cursor.byte_col.min(line.len()));
        let Some((start, end)) =
            crate::smelt_edit::text::word_range_at_transparent(&line, col, &[]).or_else(|| {
                let next = line[col..]
                    .char_indices()
                    .find(|(_, c)| c.is_alphanumeric() || *c == '_')
                    .map(|(i, _)| col + i)?;
                crate::smelt_edit::text::word_range_at_transparent(&line, next, &[])
            })
        else {
            return false;
        };
        self.record_search_jump(target, false);
        let from = match direction {
            SearchDirection::Forward => DocPosition {
                row: cursor.row,
                byte_col: end,
            },
            SearchDirection::Backward => backward_origin_before(DocPosition {
                row: cursor.row,
                byte_col: start,
            }),
        };
        let query = crate::smelt_edit::SearchPattern::whole_word(&line[start..end]);
        self.submit_search_from(target, direction, query, Some(from));
        true
    }

    /// `submit_search` starting from `origin` instead of the window's cursor.
    fn submit_search_from(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
        origin: Option<DocPosition>,
    ) {
        self.pending_transcript_search = None;
        if query.is_empty() || query.contains('\n') {
            self.clear_search();
            return;
        }
        let Some(target_buf) = self.ui.win(target).map(|win| win.buf) else {
            self.clear_search();
            return;
        };
        let transcript_target = self.transcript_document_is_attached_to(target);
        if transcript_target && self.conversation.transcript_window_load_is_pending() {
            self.defer_transcript_search(target, direction, query);
            return;
        }
        let origin = origin
            .or_else(|| self.search_origin(target))
            .unwrap_or_default();
        if transcript_target {
            let Some(mut transcript_session) =
                self.new_transcript_search_session(&query, origin, direction)
            else {
                if self.conversation.transcript_window_load_is_pending() {
                    self.defer_transcript_search(target, direction, query);
                } else {
                    self.clear_search();
                }
                return;
            };
            let current = self.advance_transcript_search(
                &mut transcript_session,
                &query,
                origin,
                direction,
                None,
            );
            let pending =
                current.is_none() && self.conversation.transcript_window_load_is_pending();
            self.overlays.install_search_session(SearchSession {
                target,
                target_buf,
                query,
                direction,
                backend: SearchBackend::Transcript(Box::new(transcript_session)),
            });
            if let Some(matched) = current {
                self.jump_to_transcript_search_match(matched, None);
            } else if pending {
                // The installed session already has the store page and the
                // original bound. Resume its walk when the candidate loads.
                self.defer_transcript_search_advance(target, 0);
            }
            return;
        }

        let current_range = self.search_next_match(target, &query, origin, direction);
        let matches = current_range
            .map(TextRange::Rows)
            .into_iter()
            .collect::<Vec<_>>();
        let current = (!matches.is_empty()).then_some(0);
        let changedtick = self
            .ui
            .buf(target_buf)
            .map(Buffer::changedtick)
            .unwrap_or_default();
        self.overlays.install_search_session(SearchSession {
            target,
            target_buf,
            query,
            direction,
            backend: SearchBackend::Full {
                matches,
                current,
                changedtick,
            },
        });
        if let Some(range) = self
            .overlays
            .search_session()
            .and_then(SearchSession::current_range)
            .and_then(|range| range.rows())
        {
            self.jump_to_search_range(range);
        }
    }

    fn repeat_search(&mut self, target: WinId, reverse: bool) -> bool {
        // A repeat still waiting on its match counts this press too, so each
        // press moves one match once the transcript loads.
        let step = if reverse { -1 } else { 1 };
        if let Some(PendingTranscriptSearch::Advance {
            target: pending_target,
            first,
            repeats,
        }) = self.pending_transcript_search.as_mut()
        {
            if *pending_target == target {
                *repeats += step;
                if !*first && *repeats == 0 {
                    self.pending_transcript_search = None;
                }
                return true;
            }
        }
        let Some(session) = self.overlays.search_session() else {
            return false;
        };
        if session.target != target || session.query.is_empty() {
            return false;
        }
        let direction = if reverse {
            session.direction.reversed()
        } else {
            session.direction
        };
        let transcript_backend = matches!(session.backend, SearchBackend::Transcript(_));
        if !transcript_backend || session.current_range().is_some() {
            self.record_search_jump(target, false);
        }

        if transcript_backend {
            let mut session = self
                .overlays
                .take_search_session()
                .expect("search session exists");
            let query = session.query.clone();
            let previous_match = match &session.backend {
                SearchBackend::Transcript(transcript) => transcript
                    .current
                    .and_then(|index| transcript.matches.get(index).copied()),
                SearchBackend::Full { .. } => None,
            };
            let matched = match &mut session.backend {
                SearchBackend::Transcript(transcript) => {
                    let current_match = transcript
                        .current
                        .and_then(|index| transcript.matches.get(index).copied());
                    let (origin, mut origin_bound) = match (current_match, direction) {
                        (Some(matched), SearchDirection::Forward) => (
                            matched.range.end,
                            Some(TranscriptSearchBound::inclusive(matched.end_key())),
                        ),
                        (Some(matched), SearchDirection::Backward) => (
                            previous_search_position(matched.range.start),
                            Some(TranscriptSearchBound::before(matched.start_key())),
                        ),
                        (None, _) => (self.search_origin(target).unwrap_or_default(), None),
                    };
                    if !self.sync_transcript_search_session(transcript, &query, origin, direction) {
                        let Some(new_session) =
                            self.new_transcript_search_session(&query, origin, direction)
                        else {
                            self.overlays.install_search_session(session);
                            if self.conversation.transcript_window_load_is_pending() {
                                self.defer_transcript_search_advance(target, step);
                                return true;
                            }
                            return false;
                        };
                        **transcript = new_session;
                        origin_bound = None;
                    }
                    self.advance_transcript_search(
                        transcript,
                        &query,
                        origin,
                        direction,
                        origin_bound,
                    )
                }
                SearchBackend::Full { .. } => None,
            };
            let Some(matched) = matched else {
                self.overlays.install_search_session(session);
                if self.conversation.transcript_window_load_is_pending() {
                    self.defer_transcript_search_advance(target, step);
                    return true;
                }
                return false;
            };
            if previous_match == Some(matched)
                && self.conversation.transcript_window_load_is_pending()
            {
                self.overlays.install_search_session(session);
                self.defer_transcript_search_advance(target, step);
                return true;
            }
            self.overlays.install_search_session(session);
            self.jump_to_transcript_search_match(matched, None);
            return true;
        }

        match self.sync_full_search_session(target, direction) {
            FullSearchRefresh::Unchanged => {}
            FullSearchRefresh::Changed(Some(range)) => {
                self.jump_to_search_range(range);
                return true;
            }
            FullSearchRefresh::Changed(None) => return false,
        }

        let Some((query, origin)) = self.overlays.search_session().and_then(|session| {
            let SearchBackend::Full {
                matches, current, ..
            } = &session.backend
            else {
                return None;
            };
            let current_range = current
                .and_then(|index| matches.get(index))
                .and_then(TextRange::rows);
            let origin = match (current_range, direction) {
                (Some(range), SearchDirection::Forward) => range.end,
                (Some(range), SearchDirection::Backward) => backward_origin_before(range.start),
                (None, _) => self.search_origin(target).unwrap_or_default(),
            };
            Some((session.query.clone(), origin))
        }) else {
            return false;
        };
        let Some(range) = self.search_next_match(target, &query, origin, direction) else {
            return false;
        };
        self.overlays.replace_full_search_match(range);
        self.jump_to_search_range(range);
        true
    }

    fn sync_full_search_session(
        &mut self,
        target: WinId,
        direction: SearchDirection,
    ) -> FullSearchRefresh {
        let Some(session) = self.overlays.search_session() else {
            return FullSearchRefresh::Unchanged;
        };
        let SearchBackend::Full {
            changedtick,
            matches,
            current,
        } = &session.backend
        else {
            return FullSearchRefresh::Unchanged;
        };
        let Some(buf_tick) = self.ui.buf(session.target_buf).map(Buffer::changedtick) else {
            return FullSearchRefresh::Unchanged;
        };
        if buf_tick == *changedtick {
            return FullSearchRefresh::Unchanged;
        }

        let query = session.query.clone();
        // Native documents reinstall their viewport projection on every scroll,
        // so the tick alone cannot tell a rewrite from movement. A current match
        // that still holds the query means the text it was found in is intact.
        let current_range = current
            .and_then(|index| matches.get(index))
            .and_then(TextRange::rows);
        if let Some(range) = current_range {
            let (matches, current) = (matches.clone(), *current);
            if self.search_match_is_intact(target, &query, range) {
                self.overlays
                    .refresh_full_search(matches, current, buf_tick);
                return FullSearchRefresh::Unchanged;
            }
        }
        let origin = self.search_origin(target).unwrap_or_default();
        let range = self.search_next_match(target, &query, origin, direction);
        let matches = range.map(TextRange::Rows).into_iter().collect::<Vec<_>>();
        let current = (!matches.is_empty()).then_some(0);
        self.overlays
            .refresh_full_search(matches, current, buf_tick);
        FullSearchRefresh::Changed(range)
    }

    fn search_match_is_intact(&mut self, target: WinId, query: &str, range: DocRange) -> bool {
        self.with_display_document_for_win(target, |document| {
            let row = range.start.row;
            document
                .materialize(row..row.saturating_add(1))
                .rows
                .first()
                .is_some_and(|display| {
                    crate::smelt_edit::display_row_matches(display, row, query)
                        .any(|found| found == range)
                })
        })
        .unwrap_or(false)
    }

    /// Leaves the position a search starts from in the window's jump list.
    /// While a live search previews matches the cursor has already moved, so
    /// `preview_origin` reads the position the search began at instead.
    fn record_search_jump(&mut self, target: WinId, preview_origin: bool) {
        let origin = if preview_origin {
            self.overlays
                .search_state()
                .live
                .as_ref()
                .map(|live| live.original.origin)
        } else {
            self.search_origin(target)
        };
        if let (Some(origin), Some(win)) = (origin, self.ui.win_mut(target)) {
            win.record_jump(origin);
        }
    }

    fn search_target(&self) -> Option<WinId> {
        let focused = self.ui.focus();
        let content =
            (self.app_focus == crate::app::AppFocus::Content).then_some(crate::app::TRANSCRIPT_WIN);
        [focused, content].into_iter().flatten().find(|&win| {
            self.ui
                .win(win)
                .is_some_and(|w| w.supports_search() && w.plain_keys_are_commands())
        })
    }

    /// Finds the next literal, display-row-local match. Queries containing `\n`
    /// are rejected by `submit_search`; multi-line display search would need
    /// row-break-aware scanning and match storage.
    fn search_next_match(
        &mut self,
        win: WinId,
        query: &str,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> Option<DocRange> {
        self.with_display_document_for_win(win, |document| {
            document.search_next_match(
                query,
                origin,
                matches!(direction, SearchDirection::Forward),
                SEARCH_SCAN_ROWS,
            )
        })
        .flatten()
    }

    fn search_origin(&self, win: WinId) -> Option<DocPosition> {
        let window = self.ui.win(win)?;
        if let Some(pos) = window.row_cursor() {
            return Some(pos);
        }
        let buf = self.ui.buf(window.buf)?;
        let (row, byte_col) = buf.display_byte_pos(window.cpos());
        Some(DocPosition {
            row: row as RowIndex,
            byte_col,
        })
    }

    pub(crate) fn update_current_transcript_search_range(
        &mut self,
        target: WinId,
        range: DocRange,
    ) {
        self.overlays
            .update_current_transcript_search_range(target, range);
    }

    /// Reveal `matched`, scrolling as little as needed from the view whose
    /// top is `view_top`, or the current view without one.
    fn jump_to_transcript_search_match(
        &mut self,
        matched: crate::app::transcript::TranscriptSearchMatch,
        view_top: Option<RowIndex>,
    ) {
        let Some(target) = self.overlays.search_session().map(|session| session.target) else {
            return;
        };
        let window_scroll_before = self.transcript_scroll_top();
        let transcript_width = self.transcript_width() as u16;
        let viewport_rows = self
            .ui
            .win(target)
            .and_then(|win| win.viewport)
            .map(|viewport| viewport.rect.height)
            .unwrap_or(1)
            .max(1);
        let projected_match_row = self
            .conversation
            .projected_transcript_search_match_row(
                &self.lua,
                transcript_width,
                viewport_rows,
                matched,
            )
            .unwrap_or(matched.range.start.row);
        let logical_scroll_top = view_top.unwrap_or_else(|| {
            self.conversation
                .transcript()
                .local_command_scroll_top(window_scroll_before)
        });
        let target_screen_row = self
            .ui
            .win(target)
            .map(|win| {
                crate::app::reveal::target_screen_row_for_reveal(
                    logical_scroll_top,
                    win.viewport.map(|v| v.rect.height).unwrap_or(1).max(1),
                    projected_match_row,
                    crate::app::reveal::RevealOptions::avoid_edge_chrome(target),
                )
            })
            .unwrap_or_default();
        let hint = TranscriptProjectionHint::SearchProjectedRow {
            width: transcript_width,
            anchor: matched.anchor,
            start_byte_col: matched.start_byte_col(),
            row: projected_match_row,
            prefer_projected_row: false,
        };
        self.record_transcript_scroll_intent_for_projection(
            "search_jump",
            crate::app::transcript_scroll_trace::TranscriptScrollIntent::SearchJump {
                anchor: matched.anchor,
                target_screen_row,
                match_start_byte_col: matched.start_byte_col(),
                match_end_byte_col: matched.end_byte_col(),
            },
            window_scroll_before,
            crate::app::transcript::TranscriptProjectionRestore::default(),
            Some(projected_match_row.saturating_sub(target_screen_row)),
            Some(hint),
        );
    }

    fn jump_to_search_range(&mut self, range: DocRange) {
        let Some(target) = self.overlays.search_session().map(|session| session.target) else {
            return;
        };
        self.reveal_position(
            target,
            range.start,
            crate::app::reveal::RevealOptions::avoid_edge_chrome(target),
        );
    }
}

fn visible_buffer_matches(
    win: &Window,
    buf: &Buffer,
    visible_rows: u16,
    query: &str,
) -> Vec<DocRange> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle = crate::smelt_edit::SearchPattern::parse(query).needle;
    let visible_start = win.scroll_top();
    let visible_end = visible_start.saturating_add(visible_rows.max(1) as RowIndex);
    let base = win
        .materialized_rows()
        .map_or(0, |rows| rows.absolute_row(0));
    let local =
        |row: RowIndex| row.saturating_sub(base).min(buf.lines().len() as RowIndex) as usize;
    let mut matches = Vec::new();
    for local_row in local(visible_start)..local(visible_end) {
        let line = &buf.lines()[local_row];
        if !line.contains(needle) {
            continue;
        }
        let absolute_row = base + local_row as RowIndex;
        let row = DisplayRow::new(
            line.clone(),
            crate::smelt_edit::selectable_byte_ranges_for_line(line, &buf.highlights_at(local_row)),
        );
        matches.extend(crate::smelt_edit::display_row_matches(
            &row,
            absolute_row,
            query,
        ));
    }
    matches
}

/// Origin for a backward search that must not re-find a match starting at `start`.
/// At the very top of the document it wraps to the end.
fn backward_origin_before(start: DocPosition) -> DocPosition {
    if start.row == 0 && start.byte_col == 0 {
        DocPosition {
            row: RowIndex::MAX,
            byte_col: usize::MAX,
        }
    } else {
        previous_search_position(start)
    }
}
