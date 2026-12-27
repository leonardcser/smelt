use crate::app::transcript::{
    TranscriptPosition, TranscriptSearchCurrent, TranscriptSearchMatch, TranscriptSearchStart,
    TranscriptSearchStep, TranscriptSearchTexts,
};
use crate::app::transcript_seek::{Goal, Needs, Side, TranscriptSeek};
use crate::app::TuiApp;
use protocol::feed::{Find, Found};
use smelt_control::SessionError;
use smelt_edit::{BufId, Buffer, DisplayRow, DocPosition, DocRange, RowIndex, WinId, Window};
use smelt_transcript::transcript_model::BlockId;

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

/// A search in the transcript that goes on once this UI knows more entries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TranscriptSearch {
    start: TranscriptSearchStart,
    direction: SearchDirection,
    /// The block that it ends with, once it left the entries where it began.
    until: Option<BlockId>,
    /// Where it began.
    origin: TranscriptPosition,
}

impl TranscriptSearch {
    fn new(origin: TranscriptPosition, direction: SearchDirection) -> Self {
        Self {
            start: TranscriptSearchStart::Position(origin),
            direction,
            until: None,
            origin,
        }
    }
}

enum DocumentSearchRefresh {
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
    /// Every document but the transcript finds one match at a time.
    Document {
        current: Option<DocRange>,
        /// The buffer's tick when `current` was last known to hold the query.
        changedtick: u64,
    },
    Transcript {
        current: Option<TranscriptSearchMatch>,
    },
}

pub(super) struct SearchRenderSession<'a> {
    pub(super) target: WinId,
    pub(super) query: RowSearch<'a>,
}

#[derive(Clone, Copy)]
pub(super) enum RowSearch<'a> {
    Interactive(&'a str),
    Literal(&'a smelt_transcript::code_search::Pattern),
}

impl RowSearch<'_> {
    pub(super) fn matches(self, row: &DisplayRow, index: RowIndex) -> Vec<DocRange> {
        match self {
            Self::Interactive(query) => {
                smelt_edit::display_row_matches(row, index, query).collect()
            }
            Self::Literal(pattern) => pattern
                .find_graphemes(&row.text)
                .into_iter()
                .filter(|hit| smelt_edit::row_match_is_selectable(row, hit.start, hit.end))
                .map(|hit| smelt_edit::doc_range_for_match(index, hit.start, hit.end))
                .collect(),
        }
    }
}

impl<'a> From<&'a SearchSession> for SearchRenderSession<'a> {
    fn from(session: &'a SearchSession) -> Self {
        Self {
            target: session.target,
            query: RowSearch::Interactive(&session.query),
        }
    }
}

impl SearchRenderSession<'_> {
    pub(crate) fn apply_to_window(&self, win: &mut Window, buf: &Buffer, visible_rows: u16) {
        let ranges = win.doc_ranges_to_row_ranges(
            buf,
            visible_rows,
            visible_buffer_matches(win, buf, visible_rows, self.query),
        );
        win.set_search_ranges(ranges);
    }
}

impl SearchSession {
    /// The match in the transcript that the search is at.
    pub(super) fn transcript_match(&self) -> Option<TranscriptSearchCurrent> {
        let SearchBackend::Transcript { current } = self.backend else {
            return None;
        };
        Some(TranscriptSearchCurrent {
            matched: current?,
            query: self.query.clone(),
        })
    }

    pub(crate) fn current_range(&self) -> Option<DocRange> {
        match &self.backend {
            SearchBackend::Document { current, .. } => *current,
            SearchBackend::Transcript { current } => current.map(|matched| matched.range),
        }
    }
}

/// Where a window was when a live search started in it.
#[derive(Clone, Copy, Debug)]
struct SearchOrigin {
    target: WinId,
    target_buf: BufId,
    cursor: DocPosition,
    scroll_top: RowIndex,
    /// The cursor by its content, in the transcript.
    transcript: Option<TranscriptPosition>,
}

/// A search that shows its first match while the user types it.
#[derive(Clone, Debug)]
struct LiveSearch {
    id: u64,
    direction: SearchDirection,
    session_id: String,
    query: String,
    origin: SearchOrigin,
}

#[derive(Default)]
pub(crate) struct SearchState {
    pub(crate) session: Option<SearchSession>,
    live: Option<LiveSearch>,
    lives: u64,
    texts: TranscriptSearchTexts,
}

impl TuiApp {
    pub(crate) fn clear_search(&mut self) {
        self.transcript.seek.drop_search();
        let search = self.overlays.search_state_mut();
        if search.live.is_none() {
            search.texts = TranscriptSearchTexts::default();
        }
        let Some(session) = search.session.take() else {
            return;
        };
        if let Some(win) = self.ui.win_mut(session.target) {
            win.clear_search_ranges();
        }
    }

    fn search_origin_of(&mut self, target: WinId) -> Option<SearchOrigin> {
        let window = self.ui.win(target)?;
        let (target_buf, scroll_top) = (window.buf, window.scroll_top());
        let cursor = self.search_cursor(target)?;
        let transcript = self
            .transcript_document_is_attached_to(target)
            .then(|| self.transcript_position_at(cursor))
            .flatten();
        Some(SearchOrigin {
            target,
            target_buf,
            cursor,
            scroll_top,
            transcript,
        })
    }

    pub(super) fn transcript_position_at(&mut self, at: DocPosition) -> Option<TranscriptPosition> {
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        self.transcript.content_at(&self.lua, width, at)
    }

    /// Where the cursor was when a live search started, in the current rows.
    fn cursor_of(&mut self, origin: SearchOrigin) -> DocPosition {
        let width = self.transcript_width() as u16;
        let row = origin
            .transcript
            .and_then(|start| self.transcript.row_for_node_row(&self.lua, width, start.at));
        DocPosition {
            row: row.unwrap_or(origin.cursor.row),
            ..origin.cursor
        }
    }

    /// The top row of the view a live search started from, in the current
    /// rows, so each preview scrolls from that view rather than from where the
    /// previous keystroke's preview left it.
    /// `None` while that is not there.
    fn view_top_of(&mut self, origin: SearchOrigin) -> Option<RowIndex> {
        if !self.knows(origin) {
            return None;
        }
        // Rows that got measured since the search began shift both alike.
        let row = self.cursor_of(origin).row;
        Some((origin.scroll_top.saturating_add(row)).saturating_sub(origin.cursor.row))
    }

    fn return_to(&mut self, origin: SearchOrigin) {
        let window = self.ui.win(origin.target);
        if window.is_none_or(|window| window.buf != origin.target_buf) {
            return;
        }
        if let Some(start) = origin.transcript {
            let screen_row = origin.cursor.row.saturating_sub(origin.scroll_top);
            self.go_to_transcript_position(start, Some(screen_row));
            return;
        }
        self.reveal_position(
            origin.target,
            origin.cursor,
            crate::app::reveal::RevealOptions::default(),
        );
        if let Some(window) = self.ui.win_mut(origin.target) {
            window.pin_scroll(origin.scroll_top);
        }
    }

    pub(crate) fn start_search_preview(&mut self, backward: bool) -> Option<u64> {
        let target = self.search_target()?;
        let direction = if backward {
            SearchDirection::Backward
        } else {
            SearchDirection::Forward
        };
        let origin = self.search_origin_of(target)?;
        self.clear_search();
        let session_id = self.session_id().to_owned();
        let search = self.overlays.search_state_mut();
        search.lives += 1;
        search.live = Some(LiveSearch {
            id: search.lives,
            direction,
            session_id,
            query: String::new(),
            origin,
        });
        Some(search.lives)
    }

    /// Live search `id`, while what it searches is still there.
    fn live_search(&self, id: u64) -> Option<&LiveSearch> {
        let live = self.overlays.search_state().live.as_ref()?;
        let window = self.ui.win(live.origin.target)?;
        (live.id == id
            && window.buf == live.origin.target_buf
            && live.session_id == self.session_id())
        .then_some(live)
    }

    pub(crate) fn search_preview_is_live(&self, id: u64) -> bool {
        self.live_search(id).is_some()
    }

    /// Shows the first match for `query`. Returns false once the search ended.
    pub(crate) fn preview_search(&mut self, id: u64, query: String) -> bool {
        let Some(live) = self.live_search(id) else {
            return false;
        };
        if live.query == query {
            return true;
        }
        let (origin, direction) = (live.origin, live.direction);
        if let Some(live) = &mut self.overlays.search_state_mut().live {
            live.query.clone_from(&query);
        }
        if query.is_empty() || query.contains('\n') {
            self.clear_search();
            self.return_to(origin);
        } else {
            self.submit_live_search(origin, direction, query);
        }
        true
    }

    fn submit_live_search(
        &mut self,
        origin: SearchOrigin,
        direction: SearchDirection,
        query: String,
    ) {
        if let Some(start) = origin.transcript {
            let DocPosition { byte_col, .. } = search_origin_at(origin.cursor, direction);
            let start = TranscriptPosition { byte_col, ..start };
            self.start_transcript_search(direction, query, Some(start));
            return;
        }
        let from = search_origin_at(origin.cursor, direction);
        self.submit_search(origin.target, direction, query, from);
    }

    /// Ends live search `id`, at the match for `query` or, without one, where
    /// it started.
    pub(crate) fn finish_search_preview(&mut self, id: u64, query: Option<String>) -> bool {
        if !self.search_preview_is_live(id) {
            return false;
        }
        let Some(query) = query.filter(|query| !query.is_empty() && !query.contains('\n')) else {
            self.cancel_live_search(true);
            return true;
        };
        let live = self.overlays.search_state_mut().live.take();
        let Some(live) = live else { return false };
        // The cursor already moved to the match, so the jump list takes the
        // position the search began at.
        if let Some(origin) = live.origin.transcript {
            self.transcript.jumps.record(origin);
        } else if let Some(win) = self.ui.win_mut(live.origin.target) {
            win.record_jump(live.origin.cursor);
        }
        if live.query != query {
            let (origin, direction) = (live.origin, live.direction);
            self.submit_live_search(origin, direction, query);
        }
        true
    }

    pub(super) fn cancel_search_preview(&mut self) {
        if self.overlays.search_state().live.is_some() {
            self.cancel_live_search(true);
        }
    }

    pub(crate) fn cancel_live_search(&mut self, restore_original: bool) {
        let live = self.overlays.search_state_mut().live.take();
        self.clear_search();
        if let Some(live) = live.filter(|_| restore_original) {
            self.return_to(live.origin);
        }
    }

    pub(crate) fn search_active(&self, target: WinId) -> bool {
        self.overlays
            .search_session()
            .is_some_and(|session| session.target == target)
    }

    /// Vim `*` / `#`: search for the word under the cursor as a whole word, or
    /// the next one on its row, and move to its next (`*`) or previous (`#`) occurrence.
    pub(crate) fn search_word_under_cursor(
        &mut self,
        target: WinId,
        direction: SearchDirection,
    ) -> bool {
        let Some(cursor) = self.search_cursor(target) else {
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
        let Some((start, end)) = smelt_edit::text::word_range_at_transparent(&line, col, &[])
            .or_else(|| {
                let next = line[col..]
                    .char_indices()
                    .find(|(_, c)| c.is_alphanumeric() || *c == '_')
                    .map(|(i, _)| col + i)?;
                smelt_edit::text::word_range_at_transparent(&line, next, &[])
            })
        else {
            return false;
        };
        self.record_viewer_jump(target);
        let from = match direction {
            SearchDirection::Forward => DocPosition {
                row: cursor.row,
                byte_col: end,
            },
            SearchDirection::Backward => DocPosition {
                row: cursor.row,
                byte_col: start,
            },
        };
        let query = smelt_edit::SearchPattern::whole_word(&line[start..end]);
        self.submit_search(target, direction, query, from);
        true
    }

    /// Searches `target` for `query`, for a match that starts at `origin` or
    /// after it, or before it going backward.
    pub(crate) fn submit_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
        query: String,
        origin: DocPosition,
    ) {
        self.transcript.seek.drop_search();
        if query.is_empty() || query.contains('\n') {
            self.clear_search();
            return;
        }
        let Some(target_buf) = self.ui.win(target).map(|win| win.buf) else {
            self.clear_search();
            return;
        };
        if self.transcript_document_is_attached_to(target) {
            let start = self.transcript_position_at(origin);
            self.start_transcript_search(direction, query, start);
            return;
        }

        let current = self.search_next_match(target, &query, origin, direction);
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
            backend: SearchBackend::Document {
                current,
                changedtick,
            },
        });
        if let Some(range) = current {
            self.jump_to_search_range(range);
        }
    }

    /// Searches the transcript for `query`, which is one line, from `start` on.
    fn start_transcript_search(
        &mut self,
        direction: SearchDirection,
        query: String,
        start: Option<TranscriptPosition>,
    ) {
        self.transcript.seek.drop_search();
        self.overlays.install_search_session(SearchSession {
            target: crate::app::TRANSCRIPT_WIN,
            target_buf: self.transcript_win().buf,
            query,
            direction,
            backend: SearchBackend::Transcript { current: None },
        });
        if let Some(start) = start {
            self.search_transcript(TranscriptSearch::new(start, direction));
        }
    }

    pub(crate) fn repeat_search(&mut self, target: WinId, reverse: bool) -> bool {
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
        let in_transcript = matches!(session.backend, SearchBackend::Transcript { .. });
        if !in_transcript || session.current_range().is_some() {
            self.record_viewer_jump(target);
        }
        if in_transcript {
            return self.repeat_transcript_search(target, direction);
        }

        match self.sync_document_search(target, direction) {
            DocumentSearchRefresh::Unchanged => {}
            DocumentSearchRefresh::Changed(Some(range)) => {
                self.jump_to_search_range(range);
                return true;
            }
            DocumentSearchRefresh::Changed(None) => return false,
        }

        let Some(session) = self.overlays.search_session() else {
            return false;
        };
        let origin = match (session.current_range(), direction) {
            (Some(range), SearchDirection::Forward) => range.end,
            (Some(range), SearchDirection::Backward) => range.start,
            (None, _) => self.search_origin_here(target, direction),
        };
        let query = session.query.clone();
        let Some(range) = self.search_next_match(target, &query, origin, direction) else {
            return false;
        };
        if let Some((current, _)) = self.overlays.document_search_mut() {
            *current = Some(range);
        }
        self.jump_to_search_range(range);
        true
    }

    fn sync_document_search(
        &mut self,
        target: WinId,
        direction: SearchDirection,
    ) -> DocumentSearchRefresh {
        let Some(session) = self.overlays.search_session() else {
            return DocumentSearchRefresh::Unchanged;
        };
        let SearchBackend::Document {
            current,
            changedtick,
        } = session.backend
        else {
            return DocumentSearchRefresh::Unchanged;
        };
        let Some(buf_tick) = self.ui.buf(session.target_buf).map(Buffer::changedtick) else {
            return DocumentSearchRefresh::Unchanged;
        };
        if buf_tick == changedtick {
            return DocumentSearchRefresh::Unchanged;
        }

        let query = session.query.clone();
        // Native documents reinstall their viewport projection on every scroll,
        // so the tick alone cannot tell a rewrite from movement. A current match
        // that still holds the query means the text it was found in is intact.
        let intact =
            current.is_some_and(|range| self.search_match_is_intact(target, &query, range));
        let found = if intact {
            current
        } else {
            let origin = self.search_origin_here(target, direction);
            self.search_next_match(target, &query, origin, direction)
        };
        if let Some((current, changedtick)) = self.overlays.document_search_mut() {
            *current = found;
            *changedtick = buf_tick;
        }
        if intact {
            DocumentSearchRefresh::Unchanged
        } else {
            DocumentSearchRefresh::Changed(found)
        }
    }

    fn search_match_is_intact(&mut self, target: WinId, query: &str, range: DocRange) -> bool {
        self.with_display_document_for_win(target, |document| {
            let row = range.start.row;
            document
                .materialize(row..row.saturating_add(1))
                .rows
                .first()
                .is_some_and(|display| {
                    smelt_edit::display_row_matches(display, row, query).any(|found| found == range)
                })
        })
        .unwrap_or(false)
    }

    fn search_target(&self) -> Option<WinId> {
        self.ui
            .focus()
            .filter(|&win| self.ui.win(win).is_some_and(Window::supports_search))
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

    fn search_cursor(&self, win: WinId) -> Option<DocPosition> {
        let window = self.ui.win(win)?;
        window.viewer_doc_cursor(self.ui.buf(window.buf)?)
    }

    /// Where a search from the cursor starts, which a match at it counts for.
    pub(crate) fn search_origin_here(
        &self,
        target: WinId,
        direction: SearchDirection,
    ) -> DocPosition {
        search_origin_at(self.search_cursor(target).unwrap_or_default(), direction)
    }

    /// Moves on from the match that the search in the transcript is at, or from
    /// the cursor.
    fn repeat_transcript_search(&mut self, target: WinId, direction: SearchDirection) -> bool {
        let current = self
            .overlays
            .search_session()
            .and_then(SearchSession::transcript_match);
        let theme = self.ui.theme().clone();
        let width = self.transcript_width() as u16;
        self.sync_transcript_renderer_generation();
        let current = current.and_then(|current| {
            self.transcript
                .current_search_match(&self.lua, width, &theme, &current)
        });
        let start = match (current, direction) {
            (Some(matched), SearchDirection::Forward) => TranscriptPosition {
                at: matched.anchor,
                byte_col: matched.range.end.byte_col,
            },
            (Some(matched), SearchDirection::Backward) => TranscriptPosition {
                at: matched.anchor,
                byte_col: matched.range.start.byte_col,
            },
            (None, _) => {
                let origin = self.search_origin_here(target, direction);
                return self.search_transcript_from(origin, direction);
            }
        };
        self.search_transcript(TranscriptSearch::new(start, direction))
    }

    fn search_transcript_from(&mut self, at: DocPosition, direction: SearchDirection) -> bool {
        match self.transcript_position_at(at) {
            Some(start) => self.search_transcript(TranscriptSearch::new(start, direction)),
            None => false,
        }
    }

    /// Goes to the next match from where `search` is, now or once this UI knows
    /// the entry that holds it. Returns false without one.
    pub(super) fn search_transcript(&mut self, search: TranscriptSearch) -> bool {
        let Some(query) = self.overlays.search_session().map(|it| it.query.clone()) else {
            return false;
        };
        let from = search.start.block_id();
        if !self.transcript.history().contains(from) {
            return self.search_in_session(search, from, true);
        }
        let [before, after] = [Side::Before, Side::After]
            .map(|side| self.more_entries_come(crate::app::TRANSCRIPT_WIN, side));
        let theme = self.ui.theme().clone();
        let width = self.transcript_width() as u16;
        self.sync_transcript_renderer_generation();
        let step = self.transcript.search_step(
            &self.lua,
            width,
            &theme,
            &query,
            &mut self.overlays.search_state_mut().texts,
            search.start,
            search.until,
            search.direction == SearchDirection::Forward,
            |side| match side {
                Side::Before => before,
                Side::After => after,
            },
        );
        match step {
            TranscriptSearchStep::Found(matched) => {
                self.overlays.set_transcript_search_match(matched);
                let live = self.live_search_origin();
                let view_top = live.and_then(|origin| self.view_top_of(origin));
                self.jump_to_transcript_search_match(matched, view_top);
                true
            }
            TranscriptSearchStep::Unknown { side, start, until } => {
                if let Some(origin) = self.live_search_origin() {
                    if self.knows(origin) {
                        self.return_to(origin);
                    }
                }
                let search = TranscriptSearch {
                    start: TranscriptSearchStart::Position(start),
                    until: Some(until),
                    ..search
                };
                if !self.goes_to_places() {
                    let goal = Goal::Search(search);
                    self.seek_in_transcript(TranscriptSeek::new(Needs::next_to(side), goal));
                    return true;
                }
                let blocks = self.transcript.history().blocks();
                let last = match search.direction {
                    SearchDirection::Forward => blocks.last(),
                    SearchDirection::Backward => blocks.first(),
                };
                let last = last.copied().unwrap_or(until);
                self.search_in_session(search, last, false)
            }
            TranscriptSearchStep::Missing => {
                self.end_transcript_search(search);
                false
            }
        }
    }

    /// Has the session find the entry where `search` goes on: the next one after
    /// `from` that may show a match, or that one if it is `included`.
    fn search_in_session(
        &mut self,
        search: TranscriptSearch,
        from: BlockId,
        included: bool,
    ) -> bool {
        let query = self.overlays.search_session().map(|it| it.query.as_str());
        let text = query.map(|query| smelt_edit::SearchPattern::parse(query).needle.to_owned());
        let Some(text) = text else {
            return false;
        };
        let until = search.until.unwrap_or(from);
        let find = Find {
            text,
            from: from.get(),
            included,
            until: until.get(),
            backward: search.direction == SearchDirection::Backward,
        };
        let goal = Goal::Search(TranscriptSearch {
            until: Some(until),
            ..search
        });
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        let search = viewer.find(find);
        self.seek_in_transcript(TranscriptSeek::found(search, goal));
        true
    }

    /// Goes on with the search that waits for the session, which `found` where.
    pub(super) fn show_found(&mut self, found: Result<Found, SessionError>) {
        let Some(search) = self.transcript.seek.take_found() else {
            return;
        };
        self.request_urgent_render();
        let from = search.start.block_id();
        let known = self.transcript.history().contains(from);
        let found = match found {
            Ok(Found { entry: Some(entry) }) => BlockId::new(entry),
            Ok(Found { entry: None }) => return self.end_transcript_search(search),
            // The entries themselves may tell.
            Err(_) => {
                let sides = [Side::After, Side::Before];
                let side = sides
                    .into_iter()
                    .find(|side| self.more_entries_come(crate::app::TRANSCRIPT_WIN, *side));
                let Some(side) = side.filter(|_| known) else {
                    return self.end_transcript_search(search);
                };
                let goal = Goal::Search(search);
                return self.seek_in_transcript(TranscriptSeek::new(Needs::next_to(side), goal));
            }
        };
        let start = match !known && found == from {
            true => search.start,
            false => TranscriptSearchStart::Block(found),
        };
        let search = TranscriptSearch { start, ..search };
        if self.transcript.history().contains(found) {
            self.search_transcript(search);
        } else if let Some(needs) = self.way_to_entry(found) {
            self.seek_in_transcript(TranscriptSeek::new(needs, Goal::Search(search)));
        } else {
            self.end_transcript_search(search);
        }
    }

    /// Goes on with `search` now that the entry is there that the session found.
    pub(super) fn search_found_entry(&mut self, search: TranscriptSearch) {
        match self.transcript.history().contains(search.start.block_id()) {
            true => drop(self.search_transcript(search)),
            false => self.end_transcript_search(search),
        }
    }

    /// Goes back to where `search` began, which found nothing.
    fn end_transcript_search(&mut self, search: TranscriptSearch) {
        if let Some(origin) = self.live_search_origin() {
            self.return_to(origin);
        } else if !self
            .transcript
            .history()
            .contains(search.origin.at.block_id())
        {
            self.go_to_transcript_position(search.origin, None);
        }
    }

    fn live_search_origin(&self) -> Option<SearchOrigin> {
        let live = self.overlays.search_state().live.as_ref();
        live.map(|live| live.origin)
    }

    /// Whether the entry that a live search started from is still there.
    fn knows(&self, origin: SearchOrigin) -> bool {
        let start = origin.transcript;
        start.is_none_or(|start| self.transcript.history().contains(start.at.block_id()))
    }

    /// Reveal `matched`, scrolling as little as needed from the view whose
    /// top is `view_top`, or the current view without one.
    fn jump_to_transcript_search_match(
        &mut self,
        matched: TranscriptSearchMatch,
        view_top: Option<RowIndex>,
    ) {
        let window_scroll_before = self.transcript_scroll_top();
        let row = matched.range.start.row;
        let scroll_top = view_top.unwrap_or_else(|| {
            self.transcript
                .local_command_scroll_top(window_scroll_before)
        });
        let viewport = self.transcript_win().viewport;
        let target_screen_row = crate::app::reveal::target_screen_row_for_reveal(
            scroll_top,
            viewport.map_or(1, |viewport| viewport.rect.height).max(1),
            row,
            crate::app::reveal::RevealOptions::avoid_edge_chrome(crate::app::TRANSCRIPT_WIN),
        );
        self.record_transcript_scroll_intent_for_projection(
            "search_jump",
            crate::app::transcript_scroll::TranscriptScrollIntent::SearchJump {
                anchor: matched.anchor,
                target_screen_row,
                match_start_byte_col: matched.range.start.byte_col,
                match_end_byte_col: matched.range.end.byte_col,
            },
            window_scroll_before,
            crate::app::transcript::TranscriptProjectionRestore::default(),
            Some(row.saturating_sub(target_screen_row)),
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

    pub(crate) fn search_word(&mut self, backward: bool) -> bool {
        use crate::app::search::SearchDirection;
        let direction = if backward {
            SearchDirection::Backward
        } else {
            SearchDirection::Forward
        };
        self.ui
            .focus()
            .is_some_and(|win| self.search_word_under_cursor(win, direction))
    }
}

fn buffer_search_row(buf: &Buffer, local_row: usize) -> DisplayRow {
    let line = &buf.lines()[local_row];
    DisplayRow::new(
        line.clone(),
        smelt_edit::selectable_byte_ranges_for_line(line, &buf.highlights_at(local_row)),
    )
}

pub(super) fn projected_match_is_intact(
    buf: &Buffer,
    rows: smelt_edit::MaterializedRows,
    range: DocRange,
    query: &str,
) -> bool {
    let row = range.start.row;
    if !rows.contains_abs_row(row) {
        return false;
    }
    let local = smelt_edit::row_to_usize(rows.local_row(row));
    let display = buffer_search_row(buf, local);
    let mut matches = smelt_edit::display_row_matches(&display, row, query);
    matches.any(|hit| hit == range)
}

fn visible_buffer_matches(
    win: &Window,
    buf: &Buffer,
    visible_rows: u16,
    query: RowSearch<'_>,
) -> Vec<DocRange> {
    let needle = match query {
        RowSearch::Interactive("") => return Vec::new(),
        RowSearch::Interactive(text) => Some(smelt_edit::SearchPattern::parse(text).needle),
        RowSearch::Literal(_) => None,
    };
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
        if needle.is_some_and(|needle| !line.contains(needle)) {
            continue;
        }
        let absolute_row = base + local_row as RowIndex;
        let row = buffer_search_row(buf, local_row);
        matches.extend(query.matches(&row, absolute_row));
    }
    matches
}

/// Where a search in `direction` starts that a match at `at` counts for.
fn search_origin_at(mut at: DocPosition, direction: SearchDirection) -> DocPosition {
    if direction == SearchDirection::Backward {
        at.byte_col = at.byte_col.saturating_add(1);
    }
    at
}
