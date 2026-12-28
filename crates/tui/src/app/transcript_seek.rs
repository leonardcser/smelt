//! Going to a part of a transcript that this UI does not have yet. It has some
//! entries that follow each other, at first the latest ones, and asks for the
//! ones next to them or for those at another place, which replace them. A preview
//! of a saved session reads them from the store. A command that
//! needs those waits here and goes on with each page. Keys typed meanwhile wait
//! too, since they build on where it ends up. So does a command in another
//! window that reads rows whose text comes later.

use std::collections::VecDeque;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use protocol::feed::Place;

use super::reveal::{target_screen_row_for_reveal, RevealOptions};
use super::search::{SearchDirection, TranscriptSearch};
use super::transcript::{
    TranscriptNavigationDirection, TranscriptNavigationOrigin, TranscriptPosition,
    TranscriptProjectionRestore,
};
use super::transcript_scroll::{
    TranscriptRevealCursor, TranscriptScrollIntent, WindowScrollCommand,
};
use super::{AppFocus, TuiApp, TRANSCRIPT_WIN};
use smelt_buffer::document::{TextSeek, TextStatus};
use smelt_core::part::Part;
use smelt_edit::{
    tail_scroll_top, DocPosition, DocumentCommand, DocumentSearch, JumpMove, Motion, RowIndex,
    RowsCopy, WinId,
};
use smelt_transcript::transcript_model::BlockId;
use tokio_util::sync::DropGuard;

/// A side of the entries that are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Before,
    After,
}

/// Which entries something waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Needs {
    /// Some right before the known ones.
    Before,
    /// Some right after the known ones.
    After,
    /// Those at a place, instead of the known ones.
    At(Place),
    /// The one that the session finds.
    Found,
    /// The text of rows of another document.
    Text,
}

impl Needs {
    pub(super) fn next_to(side: Side) -> Self {
        match side {
            Side::Before => Self::Before,
            Side::After => Self::After,
        }
    }

    fn side(self) -> Option<Side> {
        match self {
            Self::Before => Some(Side::Before),
            Self::After => Some(Side::After),
            Self::At(_) | Self::Found | Self::Text => None,
        }
    }
}

/// What waits for entries.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Goal {
    Command {
        command: DocumentCommand,
        register: Option<char>,
    },
    Search(TranscriptSearch),
    /// A search in a document other than the transcript.
    DocumentSearch(DocumentSearch),
    /// A search for the word under the cursor.
    SearchWord(SearchDirection),
    /// Rows that the mouse selected, to copy.
    Copy(RowsCopy),
    /// The scrollbar, pressed at a part that is not known.
    Scrollbar {
        numerator: u64,
        denominator: u64,
    },
    /// A block to put at the top of the view.
    Block {
        block_id: BlockId,
        top_padding: RowIndex,
        move_cursor: bool,
    },
    /// A position to put the cursor at.
    Position {
        to: TranscriptPosition,
        /// The row of the screen for it, or else one that moves the view little.
        screen_row: Option<RowIndex>,
    },
    /// Following the end of the transcript.
    Tail,
}

#[derive(Debug)]
pub(crate) struct TranscriptSeek {
    window: WinId,
    needs: Needs,
    goal: Goal,
    /// Has the session look for as long as this waits.
    _search: Option<DropGuard>,
    /// The text that this waits for.
    text: Option<TextSeek>,
}

impl TranscriptSeek {
    /// A seek in the main window.
    pub(super) fn new(needs: Needs, goal: Goal) -> Self {
        Self {
            window: TRANSCRIPT_WIN,
            needs,
            goal,
            _search: None,
            text: None,
        }
    }

    /// Goes on with `goal` once the session finds the entry that `search` is
    /// about.
    pub(super) fn found(search: DropGuard, goal: Goal) -> Self {
        Self {
            _search: Some(search),
            ..Self::new(Needs::Found, goal)
        }
    }
}

#[derive(Default)]
pub(crate) struct SeekState {
    seek: Option<TranscriptSeek>,
    typed: VecDeque<Event>,
}

impl SeekState {
    pub(super) fn drop_search(&mut self) {
        self.seek
            .take_if(|seek| matches!(seek.goal, Goal::Search(_) | Goal::DocumentSearch(_)));
    }

    /// The search that waits for what the session finds, which no longer does.
    pub(super) fn take_found(&mut self) -> Option<TranscriptSearch> {
        let waits = self.seek.take_if(|seek| seek.needs == Needs::Found);
        match waits?.goal {
            Goal::Search(search) => Some(search),
            _ => None,
        }
    }

    /// Stops seeking in `window`. The keys that waited are still to be
    /// dispatched.
    pub(super) fn give_up_in(&mut self, window: WinId) {
        self.seek.take_if(|seek| seek.window == window);
    }

    /// What the seek in `window` needs.
    pub(super) fn needs_in(&self, window: WinId) -> Option<Needs> {
        let seek = self.seek.as_ref().filter(|seek| seek.window == window);
        seek.map(|seek| seek.needs)
    }

    /// The side on which the seek in `window` needs entries.
    pub(super) fn side_in(&self, window: WinId) -> Option<Side> {
        self.needs_in(window)?.side()
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.seek.is_some()
    }
}

impl TuiApp {
    /// How `window` gets to `place`: at once, or with every entry up to there for a
    /// selection, which `walk` needs. `None` when it can't now.
    fn way_to(&self, window: WinId, place: Place, walk: Option<Needs>) -> Option<Needs> {
        if self.is_selected_in(window) {
            return walk;
        }
        let (pages, _) = self.pages_in(window)?;
        pages.reads(place).then_some(Needs::At(place))
    }

    /// What the main window needs to show entry `id`, which it lacks.
    pub(super) fn way_to_entry(&self, id: BlockId) -> Option<Needs> {
        let sides = [Side::Before, Side::After];
        let mut sides = sides.into_iter();
        let side = sides.find(|side| self.more_entries_come(TRANSCRIPT_WIN, *side))?;
        let walk = Some(Needs::next_to(side));
        self.way_to(TRANSCRIPT_WIN, Place::Entry(id.get()), walk)
    }

    pub(super) fn seek_in_transcript(&mut self, seek: TranscriptSeek) {
        let window = seek.window;
        self.transcript.seek.seek = Some(seek);
        self.fetch_entries(window);
    }

    /// Has `command` in `window` wait for the entries it needs. Returns false
    /// when it can run now.
    pub(super) fn command_waits(
        &mut self,
        window: WinId,
        command: DocumentCommand,
        register: Option<char>,
    ) -> bool {
        let Some(needs) = self.needed_entries(window, command) else {
            return false;
        };
        self.seek_in_transcript(TranscriptSeek {
            window,
            ..TranscriptSeek::new(needs, Goal::Command { command, register })
        });
        true
    }

    /// Has `goal` in `window` wait for the text of `rows`.
    pub(super) fn wait_for_text(
        &mut self,
        window: WinId,
        rows: std::ops::Range<RowIndex>,
        goal: Goal,
    ) {
        let Some(source) = self.ui.win(window).and_then(|win| win.row_source()) else {
            return;
        };
        let text = TextSeek::new(source.clone(), rows);
        self.transcript.seek.seek = Some(TranscriptSeek {
            window,
            text: Some(text),
            ..TranscriptSeek::new(Needs::Text, goal)
        });
    }

    /// Goes on with what waited for text, now that it is here or can't be read.
    fn resume_text_seek(&mut self) {
        let seek = self.transcript.seek.seek.as_ref();
        let Some((window, text)) = seek.and_then(|seek| Some((seek.window, seek.text.as_ref()?)))
        else {
            return;
        };
        let source = self.ui.win(window).and_then(|win| win.row_source());
        if !source.is_some_and(|source| std::sync::Arc::ptr_eq(source, text.source())) {
            self.transcript.seek.give_up_in(window);
            return;
        }
        match text.status() {
            TextStatus::Coming => {}
            TextStatus::Here => self.resume_transcript_seek(),
            TextStatus::Unavailable => {
                let failed = match self.abandon_seek() {
                    Some(Goal::DocumentSearch(_) | Goal::SearchWord(_)) => "search all lines",
                    Some(Goal::Command { command, .. }) if !command.copies() => "move the cursor",
                    _ => "copy the selection",
                };
                self.notify_error(format!("Could not {failed}: the text cannot be read now"));
            }
        }
    }

    /// Ends the seek without what it was for, which it returns. The key that
    /// yanks a selection has left visual mode, so the selection goes too.
    fn abandon_seek(&mut self) -> Option<Goal> {
        let TranscriptSeek { window, goal, .. } = self.transcript.seek.seek.take()?;
        if let Goal::Command {
            command: DocumentCommand::YankSelection | DocumentCommand::YankSelectionLinewise,
            ..
        } = goal
        {
            if let Some(win) = self.ui.win_mut(window) {
                let mut state = win.document_view_state();
                state.selection_anchor = None;
                win.set_document_view_state(state);
            }
            self.request_urgent_render();
        }
        Some(goal)
    }

    /// The entries that `command` in `window` needs and that this UI gets only
    /// later.
    fn needed_entries(&mut self, window: WinId, command: DocumentCommand) -> Option<Needs> {
        let (motion, count, yanks) = match command {
            DocumentCommand::Move { motion, count } => (motion, count, false),
            DocumentCommand::YankMotion { motion, count } => (motion, count, true),
            _ => return None,
        };
        let before = self.more_entries_come(window, Side::Before);
        let after = self.more_entries_come(window, Side::After);
        if !before && !after {
            return None;
        }
        // What is yanked has to be there whole.
        let way_to = |place, walk| match yanks {
            true => walk,
            false => self.way_to(window, place, walk),
        };
        let start = before.then_some(Needs::Before);
        match motion {
            Motion::Block(motion) => {
                let side = match motion.forward {
                    true => Side::After,
                    false => Side::Before,
                };
                let comes = if motion.forward { after } else { before };
                let lands = !comes || self.block_motion_lands(window, motion, count)?;
                (!lands).then_some(Needs::next_to(side))
            }
            Motion::BufferEnd if count.is_none() => {
                let walk = after.then_some(Needs::After)?;
                way_to(Place::End, Some(walk))
            }
            // `50%` goes to a part of the whole, not to a row.
            Motion::MatchBracket => {
                let part = count?.min(100) as u64;
                let (pages, _) = self.pages_in(window)?;
                let records = pages.records();
                let walk = start.or(after.then_some(Needs::After));
                way_to(Place::Record(records * part / 100), walk)
            }
            _ if !motion.counts_from_start(count) => None,
            _ if before => way_to(Place::Start, start),
            Motion::ByteOffset => Some(Needs::After),
            _ => {
                let row = count.unwrap_or(1) as RowIndex;
                let rows = self.with_display_document_for_win(window, |document| {
                    document.snapshot().total_rows
                })?;
                (rows < row).then_some(Needs::After)
            }
        }
    }

    /// Whether the block that `motion` goes to is known. `None` if there is none
    /// to look for.
    fn block_motion_lands(
        &mut self,
        window: WinId,
        motion: smelt_edit::BlockMotion,
        count: Option<usize>,
    ) -> Option<bool> {
        let count = count.unwrap_or(1);
        if window == TRANSCRIPT_WIN {
            let roles = self.lua.shared().transcript_block_roles(motion.kind)?;
            let from = self.transcript_block_motion_origin()?;
            let width = self.transcript_width() as u16;
            let direction = TranscriptNavigationDirection::from_forward(motion.forward);
            let block = self
                .transcript
                .block_jump(&self.lua, width, from, &roles, direction, count);
            return Some(block.is_some());
        }
        let shown = self.ui.win(window)?;
        let from = shown.viewer_doc_cursor(self.ui.buf(shown.buf)?)?;
        let landing = self.with_display_document_for_win(window, |document| {
            document.block_landing(from, motion.kind, motion.forward, count)
        })?;
        Some(landing.is_some())
    }

    /// Where a block motion starts: at the block that a reveal is about to put
    /// the cursor on, else at the cursor.
    pub(super) fn transcript_block_motion_origin(&self) -> Option<TranscriptNavigationOrigin> {
        if let Some(anchor) = self.transcript.pending_cursor_block() {
            return Some(TranscriptNavigationOrigin::BlockText(anchor));
        }
        let win = self.transcript_win();
        let cursor = win.viewer_doc_cursor(self.ui.buf(win.buf)?)?;
        Some(TranscriptNavigationOrigin::Position(cursor))
    }

    /// Shows what is `numerator / denominator` of the way down the transcript. What
    /// is not known shows once it comes.
    pub(super) fn scroll_transcript_to(&mut self, numerator: u64, denominator: u64) {
        let goal = Goal::Scrollbar {
            numerator,
            denominator,
        };
        let after = self.more_entries_come(TRANSCRIPT_WIN, Side::After);
        if numerator >= denominator && after {
            self.scroll_window(TRANSCRIPT_WIN, WindowScrollCommand::Tail);
            return;
        }
        let width = self.transcript_width() as u16;
        let rows = self.transcript.total_rows(&self.lua, width);
        let last_top = tail_scroll_top(rows, self.layout.viewport_rows());
        let (above, below) = self.rows_outside_transcript(rows);
        let all = u128::from(last_top.saturating_add(above).saturating_add(below));
        let part = |all: u128| {
            let part = u128::from(numerator.min(denominator)) * all;
            (part / u128::from(denominator.max(1))) as u64
        };
        let row: RowIndex = part(all);
        let side = if row < above {
            Some(Side::Before)
        } else {
            (row > above.saturating_add(last_top)).then_some(Side::After)
        };
        if side.is_some() {
            let pages = self.pages_in(TRANSCRIPT_WIN);
            let records = pages.map_or(0, |(pages, _)| pages.records());
            let place = match part(records.into()) {
                0 => Place::Start,
                record => Place::Record(record),
            };
            if let Some(needs) = self.way_to(TRANSCRIPT_WIN, place, None) {
                self.seek_in_transcript(TranscriptSeek::new(needs, goal));
                return;
            }
        }
        let scroll_top = self.transcript_scroll_top();
        self.record_transcript_scroll_intent(
            "scrollbar",
            TranscriptScrollIntent::ScrollbarFraction {
                numerator: row.saturating_sub(above).min(last_top),
                denominator: last_top.max(1),
            },
            scroll_top,
        );
        if let Some(side) = side.filter(|side| self.more_entries_come(TRANSCRIPT_WIN, *side)) {
            self.seek_in_transcript(TranscriptSeek::new(Needs::next_to(side), goal));
        }
    }

    /// Goes to the end of the transcript if that is not known. Returns false when
    /// it is, or can't be read now.
    pub(super) fn seek_transcript_tail(&mut self) -> bool {
        if !self.more_entries_come(TRANSCRIPT_WIN, Side::After) {
            return false;
        }
        let way = self.way_to(TRANSCRIPT_WIN, Place::End, Some(Needs::After));
        if let Some(needs) = way {
            self.seek_in_transcript(TranscriptSeek::new(needs, Goal::Tail));
        }
        way.is_some()
    }

    /// Leaves the cursor of the main window in its jump list.
    pub(super) fn record_transcript_jump(&mut self) {
        if let Some(from) = self.transcript_cursor_position() {
            self.transcript.jumps.record(from);
        }
    }

    /// `m{name}` in the main window.
    pub(super) fn set_transcript_mark(&mut self, name: char) {
        if let Some(at) = self.transcript_cursor_position() {
            self.transcript.jumps.set_mark(name, at);
        }
    }

    /// Goes through the jump list of the main window. Returns whether there is
    /// somewhere to go.
    pub(super) fn jump_in_transcript(&mut self, jump: JumpMove) -> bool {
        let from = self.transcript_cursor_position();
        let to = from.and_then(|from| self.transcript.jumps.resolve(from, jump));
        to.is_some_and(|to| self.go_to_transcript_position(to, None))
    }

    /// What the user reads and its row of the screen, unless the view follows the
    /// end of the transcript.
    pub(super) fn reading_position(&mut self) -> Option<(TranscriptPosition, RowIndex)> {
        let win = self.transcript_win();
        if win.is_following_tail() {
            return None;
        }
        let top = win.scroll_top();
        let cursor = win.viewer_doc_cursor(self.ui.buf(win.buf)?)?;
        let shows = top..top + RowIndex::from(self.layout.viewport_rows());
        let at = match shows.contains(&cursor.row) {
            true => cursor,
            false => DocPosition {
                row: top,
                byte_col: 0,
            },
        };
        Some((self.transcript_position_at(at)?, at.row - top))
    }

    fn transcript_cursor_position(&mut self) -> Option<TranscriptPosition> {
        let win = self.transcript_win();
        let cursor = win.viewer_doc_cursor(self.ui.buf(win.buf)?)?;
        self.transcript_position_at(cursor)
    }

    /// Puts the cursor at `to`, now or once this UI has the entry there. That
    /// shows at `screen_row`, or where it moves the view little. Returns false when
    /// it can't.
    pub(super) fn go_to_transcript_position(
        &mut self,
        to: TranscriptPosition,
        screen_row: Option<RowIndex>,
    ) -> bool {
        let block_id = to.at.block_id();
        if !self.transcript.history().contains(block_id) {
            let way = self.way_to_entry(block_id);
            if let Some(needs) = way {
                let goal = Goal::Position { to, screen_row };
                self.seek_in_transcript(TranscriptSeek::new(needs, goal));
            }
            return way.is_some();
        }
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let Some(row) = self.transcript.measured_row(&self.lua, width, to.at) else {
            return false;
        };
        let scroll_top = self.transcript_scroll_top();
        let target_screen_row = screen_row.unwrap_or_else(|| {
            target_screen_row_for_reveal(
                self.transcript.local_command_scroll_top(scroll_top),
                self.layout.viewport_rows().max(1),
                row,
                RevealOptions::default(),
            )
        });
        self.record_transcript_scroll_intent(
            "jump",
            TranscriptScrollIntent::SearchJump {
                anchor: to.at,
                target_screen_row,
                match_start_byte_col: to.byte_col,
                match_end_byte_col: to.byte_col,
            },
            scroll_top,
        );
        let win = self.transcript_win_mut();
        let mut state = win.document_view_state();
        state.cursor = DocPosition {
            row,
            byte_col: to.byte_col,
        };
        state.preferred_cell_col = None;
        win.set_document_view_state(state);
        true
    }

    /// Shows the known entry of `window` that is closest to being behind `record`
    /// others.
    fn show_record(&mut self, window: WinId, record: u64, cursor: Option<TranscriptRevealCursor>) {
        let Some(block_id) = self.closest_known_entry(window, record) else {
            return;
        };
        let intent = TranscriptScrollIntent::RevealBlock {
            block_id,
            screen_padding_top: 0,
            cursor,
        };
        if window != TRANSCRIPT_WIN {
            self.navigate_session_preview(window, intent);
            return;
        }
        let scroll_top = self.transcript_scroll_top();
        self.record_transcript_scroll_intent_for_projection(
            "record",
            intent,
            scroll_top,
            TranscriptProjectionRestore::default(),
            None,
        );
    }

    /// Goes on with what waited for entries, now that there are some, or that
    /// they can't be read.
    pub(super) fn resume_transcript_seek(&mut self) {
        let seek = &self.transcript.seek.seek;
        let awaited = seek.as_ref().is_none_or(|seek| match seek.needs {
            Needs::At(place) => {
                let pages = self.pages_in(seek.window);
                pages.is_some_and(|(pages, _)| pages.awaits(place))
            }
            Needs::Found => true,
            Needs::Text => {
                let text = seek.text.as_ref();
                text.is_some_and(|text| text.status() == TextStatus::Coming)
            }
            Needs::Before | Needs::After => false,
        });
        if awaited {
            return;
        }
        let Some(seek) = self.transcript.seek.seek.take() else {
            return;
        };
        let TranscriptSeek {
            window,
            needs,
            goal,
            ..
        } = seek;
        let record = match needs {
            Needs::At(Place::Record(record)) => Some(record),
            _ => None,
        };
        match (goal, record) {
            (Goal::Command { .. }, Some(record)) => {
                self.show_record(window, record, Some(TranscriptRevealCursor::TextStart));
            }
            (Goal::Command { command, register }, None) => {
                if self.command_waits(window, command, register) {
                    return;
                }
                self.run_viewer_command(window, command, register);
            }
            (Goal::Search(search), _) => self.search_found_entry(search),
            (Goal::DocumentSearch(search), _) => {
                self.search_document(window, search);
            }
            (Goal::SearchWord(direction), _) => {
                self.search_word_under_cursor(window, direction);
            }
            (Goal::Copy(copy), _) => self.copy_document_rows(window, copy),
            (Goal::Scrollbar { .. }, Some(record)) => self.show_record(window, record, None),
            (
                Goal::Scrollbar {
                    numerator,
                    denominator,
                },
                None,
            ) => self.scroll_transcript_to(numerator, denominator),
            (
                Goal::Block {
                    block_id,
                    top_padding,
                    move_cursor,
                },
                _,
            ) => {
                // The cursor keeps its place only among entries that stay.
                let keep_cursor = !move_cursor && !matches!(needs, Needs::At(_));
                self.show_transcript_block(block_id, top_padding, move_cursor, keep_cursor);
            }
            (Goal::Position { to, screen_row }, _) => {
                self.go_to_transcript_position(to, screen_row);
            }
            (Goal::Tail, _) => self.scroll_window(TRANSCRIPT_WIN, WindowScrollCommand::Tail),
        }
        self.request_urgent_render();
    }

    /// Whether keys go to `window`.
    fn takes_keys(&self, window: WinId) -> bool {
        if window == TRANSCRIPT_WIN {
            self.focused_pane() == Some(AppFocus::Content)
        } else {
            self.ui.focus() == Some(window)
        }
    }

    /// Keeps `event` for when the seek ends, or ends it if the user wants
    /// something else. Returns whether that is all there is to do with it.
    pub(super) fn hold_while_seeking(&mut self, event: &Event) -> bool {
        let Some(seek) = &self.transcript.seek.seek else {
            return false;
        };
        let takes_keys = self.takes_keys(seek.window);
        match event {
            Event::Key(KeyEvent {
                code: KeyCode::Esc, ..
            })
            | Event::Key(KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::CONTROL,
                ..
            }) if takes_keys => {
                self.abandon_seek();
                self.transcript.seek = SeekState::default();
                true
            }
            Event::Key(_) | Event::Paste(_) if takes_keys => {
                self.transcript.seek.typed.push_back(event.clone());
                true
            }
            Event::Mouse(mouse)
                if !matches!(
                    mouse.kind,
                    MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
                ) =>
            {
                self.abandon_seek();
                self.transcript.seek = SeekState::default();
                false
            }
            _ => false,
        }
    }

    /// Dispatches the keys that waited for a seek that ended. Returns `true` if
    /// the app should quit.
    pub(crate) fn dispatch_held_keys<W: std::io::Write>(&mut self, out: &mut W) -> bool {
        self.resume_text_seek();
        let mut any = false;
        while !self.transcript.seek.is_waiting() {
            let Some(event) = self.transcript.seek.typed.pop_front() else {
                break;
            };
            any = true;
            if self.dispatch_batched_terminal_event(event, out) {
                return true;
            }
        }
        if any {
            self.dispatch_ui_window_events(false);
            self.request_urgent_render();
        }
        false
    }
}
