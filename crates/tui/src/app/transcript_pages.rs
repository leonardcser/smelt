//! Which entries of a transcript a window has. The main window and the preview of
//! a saved session both get more as the user comes near them, and forget the ones
//! that are far away.

use protocol::feed::{self, Prompt, Wanted};
use smelt_edit::{tail_scroll_top, RowIndex, WinId};
use smelt_transcript::transcript_model::{BlockHistory, BlockId};
use smelt_viewer::Pages;

use super::transcript::{TranscriptDocument, TranscriptNavigationDirection};
use super::transcript_seek::{Needs, Side};
use super::{TuiApp, TRANSCRIPT_WIN};

/// How many screens of known entries are left above or below the view when the
/// ones that come next are asked for.
const FETCH_AHEAD: RowIndex = 6;

/// How many screens around the view stay when others are forgotten. It is more
/// than [`FETCH_AHEAD`], or the same ones would come back right away.
const KEEP_AROUND: RowIndex = 9;

impl TuiApp {
    /// The part of a transcript that `window` has. `None` if it always has all of
    /// it.
    pub(super) fn pages_in(&self, window: WinId) -> Option<(&Pages, &BlockHistory)> {
        if window == TRANSCRIPT_WIN {
            return Some((self.viewer()?.pages(), self.transcript.history()));
        }
        self.session_preview_pages(window)
    }

    fn transcript_document_mut(&mut self, window: WinId) -> Option<&mut TranscriptDocument> {
        if window == TRANSCRIPT_WIN {
            return Some(&mut self.transcript);
        }
        self.session_preview_document_mut(window)
    }

    /// The columns and rows of the transcript that `window` shows.
    fn transcript_view_size(&self, window: WinId) -> Option<(u16, u16)> {
        if window == TRANSCRIPT_WIN {
            return Some((self.transcript_width() as u16, self.layout.viewport_rows()));
        }
        self.session_preview_size(window)
    }

    /// Whether `window` has a selection. The entries that it spans have to stay,
    /// so others only join them.
    pub(super) fn is_selected_in(&self, window: WinId) -> bool {
        let window = self.ui.win(window);
        window.is_some_and(|window| window.selection_active())
    }

    /// Whether `window` can still get entries on `side` of the ones that it has.
    pub(super) fn more_entries_come(&self, window: WinId, side: Side) -> bool {
        self.pages_in(window).is_some_and(|(pages, history)| {
            let more = match side {
                Side::Before => pages.before(history),
                Side::After => pages.after(history),
            };
            more.is_some()
        })
    }

    /// Rows of the entries that come before and after the known ones of the main
    /// window, which take `known_rows`, if all are as tall.
    pub(super) fn rows_outside_transcript(&self, known_rows: RowIndex) -> (RowIndex, RowIndex) {
        let Some((pages, history)) = self.pages_in(TRANSCRIPT_WIN) else {
            return (0, 0);
        };
        let known = history.record_count() as u64;
        let earlier = pages.earlier();
        let later = pages.records().saturating_sub(earlier + known);
        let rows = |records: u64| {
            (u128::from(records) * u128::from(known_rows))
                .checked_div(known.into())
                .map_or(0, |rows| rows as RowIndex)
        };
        let above = pages.before(history).map_or(0, |_| rows(earlier));
        let below = pages.after(history).map_or(0, |_| rows(later));
        (above, below)
    }

    /// The known entry of `window` that is closest to being behind `record` saved
    /// ones.
    pub(super) fn closest_known_entry(&self, window: WinId, record: u64) -> Option<BlockId> {
        let (pages, history) = self.pages_in(window)?;
        let last = history.record_count().checked_sub(1)?;
        let record = record.saturating_sub(pages.earlier());
        let record = usize::try_from(record).unwrap_or(last);
        history.block_at_record(record.min(last))
    }

    /// Whether the transcript has entries before the ones that this UI has.
    pub(super) fn lacks_transcript_start(&self) -> bool {
        let pages = self.pages_in(TRANSCRIPT_WIN);
        pages.is_some_and(|(pages, _)| pages.earlier() > 0)
    }

    /// The last message of the user before the entries that this UI has, if that
    /// is what a search for `roles` in `direction` finds there.
    pub(crate) fn prompt_above(
        &self,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
    ) -> Option<&Prompt> {
        let found = roles == ["user"] && direction == TranscriptNavigationDirection::Previous;
        let (pages, _) = self.pages_in(TRANSCRIPT_WIN).filter(|_| found)?;
        pages.prompt()
    }

    /// Whether `page` is of a place that nothing seeks in `window` any more. Its
    /// entries would take the place of the ones that the user looks at.
    pub(super) fn is_late(&self, window: WinId, page: &feed::Page) -> bool {
        let Wanted::At(place) = page.wanted else {
            return false;
        };
        let needs = self.transcript.seek.needs_in(window);
        needs != Some(Needs::At(place)) || self.is_selected_in(window)
    }

    /// Whether `update` replaces the known entries by those at another place.
    pub(super) fn moves_to_place(update: &feed::Update) -> bool {
        let page = update.page.as_ref();
        page.is_some_and(|page| matches!(page.wanted, Wanted::At(_)) && page.found.is_some())
    }

    /// Takes the view of `window` to the top of the entries that took the place of
    /// the ones before.
    pub(super) fn restart_transcript_view(&mut self, window: WinId) {
        let Some((width, _)) = self.transcript_view_size(window) else {
            return;
        };
        let lua = self.lua.execution();
        let Some(document) = self.transcript_document_mut(window) else {
            return;
        };
        document.forget_view();
        let rows = document.total_rows(&lua, width);
        if let Some(window) = self.ui.win_mut(window) {
            window.restart_document_view(rows);
        }
    }

    /// Keeps only the known entries near the view of `window` once there are too
    /// many of them. Scrolling and jumps bring the others back.
    pub(super) fn forget_distant_entries(&mut self, window: WinId) {
        let too_many = self
            .pages_in(window)
            .is_some_and(|(pages, history)| pages.knows_too_much(history));
        let Some(used) = too_many.then(|| self.entries_in_use(window)).flatten() else {
            return;
        };
        let known = self.pages_in(window);
        let Some(spare) = known.and_then(|(pages, history)| pages.spare(history, used)) else {
            return;
        };
        if window != TRANSCRIPT_WIN {
            self.forget_in_session_preview(window, spare);
            return;
        }
        let width = self.transcript_width() as u16;
        let follows = self.transcript_win().is_following_tail();
        let anchors = self.capture_transcript_view_anchors(width, follows);
        self.change_transcript(|viewer, history| viewer.pages_mut().forget(history, spare));
        self.restore_transcript_view_anchors(width, anchors);
    }

    /// The first and last entry that the view of `window` needs, with some around
    /// them. `None` while it is on its way to others.
    fn entries_in_use(&mut self, window: WinId) -> Option<(BlockId, BlockId)> {
        if self.transcript.seek.needs_in(window).is_some() {
            return None;
        }
        let (width, height) = self.transcript_view_size(window)?;
        let lua = self.lua.execution();
        let document = self.transcript_document_mut(window)?;
        if document.has_pending_projection() {
            return None;
        }
        let rows = document.total_rows(&lua, width);
        let shown = self.ui.win(window)?;
        let follows = shown.is_following_tail();
        // Entries may have come since the last frame, and the next one shows the
        // tail that is there by then.
        let top = match follows {
            true => tail_scroll_top(rows, height),
            false => shown.scroll_top(),
        };
        let marks = shown.document_view_state().marks();
        // Following the tail leaves the cursor behind, until a key brings it back.
        let left_behind = follows && !shown.selection_active();
        let cursor = (!left_behind).then_some(marks.cursor);
        let marked = [cursor, marks.selection_anchor, marks.press];
        let marked = marked.into_iter().flatten().map(|at| at.row);
        let screen = RowIndex::from(height);
        let (first, last) = marked.fold((top, top + screen), |(first, last), row| {
            (first.min(row), last.max(row))
        });
        let margin = screen * KEEP_AROUND;
        let (first, last) = (first.saturating_sub(margin), last + margin);
        let document = self.transcript_document_mut(window)?;
        let blocks = document.history().blocks();
        let (start, end) = (*blocks.first()?, *blocks.last()?);
        let mut at = |row| Some(document.node_row_at_row(&lua, width, row)?.block_id());
        let first = at(first).unwrap_or(start);
        let last = (last < rows).then(|| at(last)).flatten();
        Some((first, last.unwrap_or(end)))
    }

    /// Asks for the entries that the windows of a frame need. Only frames and new
    /// seeks ask, so a page that arrived is taken in, and what waited for it goes
    /// on, before anything is asked for again.
    pub(super) fn fetch_shown_entries(&mut self) {
        self.fetch_entries(TRANSCRIPT_WIN);
        if let Some(preview) = self.session_preview.window() {
            self.fetch_entries(preview);
        }
    }

    /// Asks for the entries that something seeks in `window`, or for the ones next
    /// to the known ones once the user comes near them, or to learn which message
    /// is above.
    pub(super) fn fetch_entries(&mut self, window: WinId) {
        let Some(wanted) = self.wanted_entries(window) else {
            return;
        };
        if window != TRANSCRIPT_WIN {
            self.read_session_preview_page(window, wanted);
        } else if let Some(viewer) = self.viewer_mut() {
            viewer.ask_for(wanted);
        }
    }

    fn wanted_entries(&self, window: WinId) -> Option<Wanted> {
        let (pages, history) = self.pages_in(window)?;
        match self.transcript.seek.needs_in(window) {
            Some(Needs::Before) => return pages.before(history),
            Some(Needs::After) => return pages.after(history),
            Some(Needs::At(place)) => return Some(Wanted::At(place)),
            Some(Needs::Found | Needs::Text) => return None,
            None if pages.waits() => return None,
            None => {}
        }
        let (_, height) = self.transcript_view_size(window)?;
        let shown = self.ui.win(window)?;
        let screen = RowIndex::from(height);
        let ahead = screen * FETCH_AHEAD;
        let top = shown.scroll_top();
        let rows = shown.materialized_rows().map_or(0, |rows| rows.total_rows);
        let near_start = top <= ahead || !pages.prompt_known();
        let near_end = top + screen + ahead >= rows;
        let start = near_start.then(|| pages.before(history)).flatten();
        start.or_else(|| near_end.then(|| pages.after(history)).flatten())
    }
}
