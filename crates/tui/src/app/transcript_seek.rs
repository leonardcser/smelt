//! Going to a part of a transcript that this UI does not have yet. It gets the
//! latest entries first and asks for the ones before them, page by page; a
//! preview of a saved session reads what comes next to what it shows. A command
//! that needs those waits here and goes on with each page. Keys typed meanwhile
//! wait too, since they build on where it ends up.

use std::collections::VecDeque;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};

use super::search::TranscriptSearch;
use super::transcript::{TranscriptNavigationDirection, TranscriptNavigationOrigin};
use super::transcript_scroll::TranscriptScrollIntent;
use super::{AppFocus, TuiApp, TRANSCRIPT_WIN};
use smelt_edit::{tail_scroll_top, DocumentCommand, Motion, RowIndex, WinId};
use smelt_transcript::transcript_model::BlockId;

/// A side of the entries that are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Before,
    After,
}

/// What waits for entries.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TranscriptSeek {
    Command {
        window: WinId,
        side: Side,
        command: DocumentCommand,
        register: Option<char>,
    },
    /// A search in the main window.
    Search(TranscriptSearch),
    /// The scrollbar of the main window, pressed at a part above the entries
    /// that are known.
    Scrollbar { numerator: u64, denominator: u64 },
    /// The message of the user right above the known entries of the main window,
    /// to put at the top of the view.
    Message {
        block_id: BlockId,
        top_padding: RowIndex,
        move_cursor: bool,
    },
}

impl TranscriptSeek {
    fn window(&self) -> WinId {
        match self {
            Self::Command { window, .. } => *window,
            Self::Search(_) | Self::Scrollbar { .. } | Self::Message { .. } => TRANSCRIPT_WIN,
        }
    }

    fn side(&self) -> Side {
        match self {
            Self::Command { side, .. } => *side,
            Self::Search(_) | Self::Scrollbar { .. } | Self::Message { .. } => Side::Before,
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
            .take_if(|seek| matches!(seek, TranscriptSeek::Search(_)));
    }

    /// Stops seeking in `window`. The keys that waited are still to be
    /// dispatched.
    pub(super) fn give_up_in(&mut self, window: WinId) {
        self.seek.take_if(|seek| seek.window() == window);
    }

    /// The side on which the seek in `window` needs entries.
    pub(super) fn side_in(&self, window: WinId) -> Option<Side> {
        let seek = self.seek.as_ref().filter(|seek| seek.window() == window);
        seek.map(TranscriptSeek::side)
    }

    /// The message that the user goes to, above the known entries.
    pub(super) fn message_above(&self) -> Option<BlockId> {
        match self.seek {
            Some(TranscriptSeek::Message { block_id, .. }) => Some(block_id),
            _ => None,
        }
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.seek.is_some()
    }
}

impl TuiApp {
    /// Whether this UI can still get entries on `side` of the ones that
    /// `window` has.
    pub(super) fn more_entries_come(&self, window: WinId, side: Side) -> bool {
        if window == TRANSCRIPT_WIN {
            let history = self.transcript.history();
            let viewer = self.viewer();
            return side == Side::Before
                && viewer.is_some_and(|viewer| viewer.earliest(history).is_some());
        }
        self.session_preview_has_more(window, side)
    }

    pub(super) fn seek_in_transcript(&mut self, seek: TranscriptSeek) {
        self.transcript.seek.seek = Some(seek);
        if seek.window() == TRANSCRIPT_WIN {
            self.fetch_earlier_entries();
        } else {
            self.extend_session_preview();
        }
    }

    /// The side on which `command` in `window` needs entries that this UI gets
    /// only later.
    pub(super) fn needed_entries(
        &mut self,
        window: WinId,
        command: DocumentCommand,
    ) -> Option<Side> {
        let (DocumentCommand::Move { motion, count }
        | DocumentCommand::YankMotion { motion, count }) = command
        else {
            return None;
        };
        let side = match motion {
            Motion::Block(motion) if motion.forward => Side::After,
            Motion::Block(_) => Side::Before,
            _ if motion.counts_from_start(count) => Side::Before,
            Motion::BufferEnd => Side::After,
            _ => return None,
        };
        if !self.more_entries_come(window, side) {
            return None;
        }
        let Motion::Block(motion) = motion else {
            return Some(side);
        };
        let count = count.unwrap_or(1);
        let lands = if window == TRANSCRIPT_WIN {
            let roles = self.lua.shared().transcript_block_roles(motion.kind)?;
            let from = self.transcript_block_motion_origin()?;
            let width = self.transcript_width() as u16;
            let direction = TranscriptNavigationDirection::from_forward(motion.forward);
            self.transcript
                .block_jump(&self.lua, width, from, &roles, direction, count)
                .is_some()
        } else {
            let shown = self.ui.win(window)?;
            let from = shown.viewer_doc_cursor(self.ui.buf(shown.buf)?)?;
            self.with_display_document_for_win(window, |document| {
                document.block_landing(from, motion.kind, motion.forward, count)
            })?
            .is_some()
        };
        (!lands).then_some(side)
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

    /// Shows what is `numerator / denominator` of the way down the transcript,
    /// or the first known entry until the ones there come.
    pub(super) fn scroll_transcript_to(&mut self, numerator: u64, denominator: u64) {
        self.transcript.seek.give_up_in(TRANSCRIPT_WIN);
        let width = self.transcript_width() as u16;
        let rows = self.transcript.total_rows(&self.lua, width);
        let last_top = tail_scroll_top(rows, self.layout.viewport_rows());
        let above = self.rows_above_transcript(rows);
        let all = u128::from(last_top.saturating_add(above));
        let row = u128::from(numerator.min(denominator)) * all / u128::from(denominator.max(1));
        let row = row as RowIndex;
        let scroll_top = self.transcript_scroll_top();
        self.record_transcript_scroll_intent(
            "scrollbar",
            TranscriptScrollIntent::ScrollbarFraction {
                numerator: row.saturating_sub(above),
                denominator: last_top.max(1),
            },
            scroll_top,
        );
        if row < above {
            self.seek_in_transcript(TranscriptSeek::Scrollbar {
                numerator,
                denominator,
            });
        }
    }

    /// Goes on with what waited for entries, now that there are some.
    pub(super) fn resume_transcript_seek(&mut self) {
        match self.transcript.seek.seek.take() {
            Some(TranscriptSeek::Command {
                window,
                command,
                register,
                ..
            }) => {
                if let Some(side) = self.needed_entries(window, command) {
                    self.seek_in_transcript(TranscriptSeek::Command {
                        window,
                        side,
                        command,
                        register,
                    });
                    return;
                }
                self.run_viewer_command(window, command, register);
            }
            Some(TranscriptSeek::Search(search)) => {
                self.search_transcript(search);
            }
            Some(TranscriptSeek::Scrollbar {
                numerator,
                denominator,
            }) => self.scroll_transcript_to(numerator, denominator),
            Some(TranscriptSeek::Message {
                block_id,
                top_padding,
                move_cursor,
            }) => {
                self.reveal_transcript_block(block_id, top_padding, move_cursor);
            }
            None => return,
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
        let takes_keys = self.takes_keys(seek.window());
        match event {
            Event::Key(KeyEvent {
                code: KeyCode::Esc, ..
            })
            | Event::Key(KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::CONTROL,
                ..
            }) if takes_keys => {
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
                self.transcript.seek = SeekState::default();
                false
            }
            _ => false,
        }
    }

    /// Dispatches the keys that waited for a seek that ended. Returns `true` if
    /// the app should quit.
    pub(crate) fn dispatch_held_keys<W: std::io::Write>(&mut self, out: &mut W) -> bool {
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
