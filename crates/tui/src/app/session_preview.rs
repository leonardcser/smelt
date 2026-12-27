//! Previews of other sessions: a window that shows the transcript of a saved
//! session, or of an agent whose transcript the session shown here sends. A
//! preview of a saved session holds one run of its records and reads the ones
//! next to it as the view gets near them.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use protocol::feed::Place;
use smelt_core::history_blocks::build_transcript_from_session;
use smelt_core::part::Part as _;
use smelt_core::{Block, BlockId, BlockOrigin};
use smelt_session::{SessionStorage, SessionStoreAddress};
use smelt_store::SessionReader;
use smelt_transcript::code_search::Pattern;
use smelt_transcript::content::highlight::InlineOptions;
use smelt_transcript::transcript_model::{BlockHistory, TranscriptBlockRecordWithId};

use super::render_loop::project_transcript_window;
use super::search::{RowSearch, SearchRenderSession};
use super::transcript::TranscriptDocument;
use super::transcript_scroll::TranscriptScrollIntent;
use super::transcript_seek::{Needs, Side};
use super::viewer::FETCH_AHEAD;
use super::{AppEvent, TuiApp};
use smelt_edit::{MaterializeRequest, MaterializedRows, Rect, RowIndex, WinId};
use smelt_session::latest_work::LatestWork;

/// How much of a saved session one read takes.
const PAGE_BYTES: usize = 256 * 1024;
/// How much of what comes before a match the first read takes.
const LEAD_BYTES: usize = 32 * 1024;
/// How many previews stay laid out.
const PREVIEWS: usize = 6;
/// How large one may be to stay once another shows.
const KEPT_BYTES: usize = 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SessionPreviewRender {
    pub(crate) id: String,
    /// It is the session of an agent, whose transcript the session shown here
    /// sends.
    pub(crate) agent: bool,
    pub(crate) cache_key: String,
    pub(crate) search: Option<(usize, String)>,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) window: WinId,
}

pub(crate) enum SessionPreviewRenderOutcome {
    Ready(MaterializedRows),
    Pending,
    Unavailable,
}

/// Which records of a saved session a preview holds.
struct SavedRecords {
    address: SessionStoreAddress,
    known: Range<usize>,
    count: usize,
}

impl SavedRecords {
    fn has_more(&self, side: Side) -> bool {
        match side {
            Side::Before => self.known.start > 0,
            Side::After => self.known.end < self.count,
        }
    }
}

pub(crate) struct SessionPreview {
    pub(super) document: TranscriptDocument,
    /// `None` when it holds the whole session or an agent sends the rest.
    saved: Option<SavedRecords>,
}

impl SessionPreview {
    pub(super) fn whole(history: BlockHistory) -> Self {
        Self {
            document: history.into(),
            saved: None,
        }
    }

    fn has_more(&self, side: Side) -> bool {
        self.saved
            .as_ref()
            .is_some_and(|saved| saved.has_more(side))
    }

    /// Adds the records next to the ones it holds. False when they do not
    /// belong there, because the session changed since.
    fn extend(&mut self, side: Side, records: Vec<TranscriptBlockRecordWithId>) -> bool {
        let Some(saved) = &mut self.saved else {
            return false;
        };
        let history = self.document.history_mut();
        if records
            .iter()
            .any(|record| history.contains(record.block_id))
        {
            return false;
        }
        match side {
            Side::Before if records.is_empty() => saved.known.start = 0,
            Side::Before => saved.known.start = saved.known.start.saturating_sub(records.len()),
            Side::After if records.is_empty() => saved.count = saved.known.end,
            Side::After => {
                saved.known.end += records.len();
                saved.count = saved.count.max(saved.known.end);
            }
        }
        let after = match side {
            Side::Before => None,
            Side::After => history.resident_records().last().map(|(_, id)| id),
        };
        history.insert_records(after, records);
        true
    }
}

/// The latest previews, the last one used at the back.
#[derive(Default)]
pub(crate) struct SessionPreviews(VecDeque<(String, SessionPreview)>);

impl SessionPreviews {
    pub(super) fn get(&self, key: &str) -> Option<&SessionPreview> {
        self.0.iter().find(|(it, _)| it == key).map(|(_, it)| it)
    }

    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut SessionPreview> {
        self.0
            .iter_mut()
            .find(|(it, _)| it == key)
            .map(|(_, it)| it)
    }

    pub(super) fn store(&mut self, key: String, preview: SessionPreview) {
        self.remove(&key);
        self.0.push_back((key, preview));
        while self.0.len() > PREVIEWS {
            self.0.pop_front();
        }
        self.drop_large(1);
    }

    fn touch(&mut self, key: &str) {
        let at = self.0.iter().position(|(it, _)| it == key);
        if let Some(at) = at.filter(|at| at + 1 < self.0.len()) {
            let used = self.0.remove(at);
            self.0.extend(used);
            self.drop_large(1);
        }
    }

    /// Drops the previews that grew large as the user went through them, except
    /// the `latest` ones.
    fn drop_large(&mut self, latest: usize) {
        let kept = self.0.split_off(self.0.len().saturating_sub(latest));
        self.0.retain(|(_, preview)| {
            let history = preview.document.history();
            history.resident_retained_bytes() <= KEPT_BYTES
        });
        self.0.extend(kept);
    }

    fn remove(&mut self, key: &str) {
        self.0.retain(|(it, _)| it != key);
    }

    fn documents(&mut self) -> impl Iterator<Item = &mut TranscriptDocument> {
        self.0.iter_mut().map(|(_, preview)| &mut preview.document)
    }

    pub(crate) fn set_inline_options(&mut self, options: &InlineOptions) {
        self.documents()
            .for_each(|document| document.set_inline_options(options.clone()));
    }

    pub(crate) fn invalidate_theme(&mut self) {
        self.documents()
            .for_each(TranscriptDocument::invalidate_theme);
    }

    pub(crate) fn invalidate_renderer(&mut self, generation: u64, render_env_key: u64) {
        self.documents().for_each(|document| {
            document.invalidate_renderer_if_changed(generation, render_env_key);
        });
    }
}

/// A part of a saved session.
#[derive(Clone, Copy)]
enum Part {
    Start,
    End,
    /// Around the message of this history item.
    Message(usize),
}

enum Read {
    /// A part of session `id`, in place of what the preview holds.
    Open {
        sessions: SessionStorage,
        id: String,
        part: Part,
    },
    /// The records next to `known`.
    More {
        address: SessionStoreAddress,
        known: Range<usize>,
        side: Side,
    },
}

/// What a [`Read`] found. `None` when the session is missing or empty.
enum Found {
    Opened(Option<Opened>),
    More(Side, Vec<TranscriptBlockRecordWithId>),
}

enum Opened {
    Records {
        saved: SavedRecords,
        records: Vec<TranscriptBlockRecordWithId>,
    },
    /// The session with its history, when a frontend without a transcript saved
    /// it. Lua words its tool calls, so the app builds the transcript.
    History(Box<smelt_session::Session>),
}

pub struct SessionPreviewRead {
    id: u64,
    found: Result<Found, String>,
}

impl std::fmt::Debug for SessionPreviewRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionPreviewRead")
            .field("id", &self.id)
            .field("failed", &self.found.as_ref().err())
            .finish()
    }
}

/// The reader of the last previewed session, kept open between reads.
#[derive(Default)]
struct RetainedReader(Option<(SessionStoreAddress, SessionReader)>);

impl RetainedReader {
    fn get(&mut self, address: &SessionStoreAddress) -> Result<&SessionReader, String> {
        let retained = match self.0.take() {
            Some(retained) if retained.0 == *address => retained,
            _ => (address.clone(), address.reader().map_err(said)?),
        };
        Ok(&self.0.insert(retained).1)
    }
}

fn said(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Read {
    fn run(self, retained: &mut RetainedReader) -> Result<Found, String> {
        match self {
            Read::Open { sessions, id, part } => {
                open(&sessions, &id, part, retained).map(Found::Opened)
            }
            Read::More {
                address,
                known,
                side,
            } => {
                let records = read_side(retained.get(&address)?, &known, side, PAGE_BYTES)?;
                Ok(Found::More(side, records))
            }
        }
    }
}

fn open(
    sessions: &SessionStorage,
    id: &str,
    part: Part,
    retained: &mut RetainedReader,
) -> Result<Option<Opened>, String> {
    let Ok(address) = sessions.resolve(id) else {
        return Ok(None);
    };
    let reader = retained.get(&address)?;
    let count = reader.head().map_err(said)?.transcript_record_count;
    let count = count.as_usize();
    if count == 0 {
        let session = sessions.load_full(id).map_err(said)?;
        let empty = session.history.is_empty();
        return Ok((!empty).then(|| Opened::History(Box::new(session))));
    }
    let message = |at: usize| reader.transcript_record_index_for_history_idx(at as u64);
    let at = match part {
        Part::Start => Some(0),
        Part::End => None,
        Part::Message(at) => message(at).map_err(said)?,
    };
    let edge = at.unwrap_or(count);
    let (before, after) = at.map_or((PAGE_BYTES, 0), |_| (LEAD_BYTES, PAGE_BYTES));
    let mut records = read_side(reader, &(edge..edge), Side::Before, before)?;
    let start = edge - records.len();
    records.extend(read_side(reader, &(edge..edge), Side::After, after)?);
    let known = start..start + records.len();
    Ok(Some(Opened::Records {
        saved: SavedRecords {
            address,
            count: count.max(known.end),
            known,
        },
        records,
    }))
}

fn read_side(
    reader: &SessionReader,
    known: &Range<usize>,
    side: Side,
    bytes: usize,
) -> Result<Vec<TranscriptBlockRecordWithId>, String> {
    let rows = match side {
        Side::Before => reader.transcript_before(known.start, bytes),
        Side::After => reader.transcript_from(known.end, bytes),
    };
    let records = rows.map_err(said)?.into_iter().map(TryInto::try_into);
    records.collect::<Result<_, _>>().map_err(said)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Tail,
    /// The message of this history item.
    Match(usize),
    Preserve,
}

/// The preview on display and what its window needs of it.
struct Shown {
    render: SessionPreviewRender,
    pattern: Option<Pattern>,
    ready: bool,
    /// Its session is missing or cannot be read.
    failed: bool,
    /// The window keeps an older revision of the session until this one loads.
    replaces: bool,
    /// Open at a match once. Later projections follow the tail or keep the
    /// user's viewport, whatever pattern gets painted.
    target: Target,
    /// A read for it runs.
    reading: bool,
}

#[derive(Default)]
pub(super) struct SessionPreviewRuntime {
    read: LatestWork,
    /// Only reads lock it.
    reader: Arc<Mutex<RetainedReader>>,
    shown: Option<Shown>,
}

impl SessionPreviewRuntime {
    /// Whether `render` shows a newer revision of the session on display.
    fn updates(&self, render: &SessionPreviewRender) -> bool {
        self.shown.as_ref().is_some_and(|shown| {
            (shown.ready || shown.replaces)
                && shown.render.id == render.id
                && shown.render.search.is_none()
                && render.search.is_none()
                && shown.render.window == render.window
        })
    }

    /// Makes `render` the preview on display. A read for another one no
    /// longer matters.
    fn show(&mut self, render: SessionPreviewRender) -> &mut Shown {
        let same = |shown: &Shown| {
            shown.render.cache_key == render.cache_key
                && shown.render.search == render.search
                && shown.render.window == render.window
        };
        let shown = match self.shown.take().filter(same) {
            Some(shown) => Shown { render, ..shown },
            None => {
                let replaces = self.updates(&render);
                self.read.cancel();
                let search = render.search.as_ref();
                Shown {
                    pattern: search.and_then(|(_, query)| Pattern::ignoring_case(query).ok()),
                    target: search.map_or(Target::Tail, |(at, _)| Target::Match(*at)),
                    render,
                    ready: false,
                    failed: false,
                    replaces,
                    reading: false,
                }
            }
        };
        self.shown.insert(shown)
    }

    pub(super) fn search(&self) -> Option<SearchRenderSession<'_>> {
        let shown = self.shown.as_ref()?;
        Some(SearchRenderSession {
            target: shown.render.window,
            query: RowSearch::Literal(shown.pattern.as_ref()?),
        })
    }

    fn shown_in(&self, window: WinId) -> Option<&Shown> {
        self.shown
            .as_ref()
            .filter(|shown| shown.render.window == window)
    }

    pub(super) fn window(&self) -> Option<WinId> {
        self.shown.as_ref().map(|shown| shown.render.window)
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn is_reading(&self) -> bool {
        self.shown.as_ref().is_some_and(|shown| shown.reading)
    }
}

impl TranscriptDocument {
    /// Reasoning and tool calls share the assistant reply's history index,
    /// but only its text participates in conversation search.
    fn message_block(&self, at: usize) -> Option<BlockId> {
        let history = self.history();
        let mut blocks = history.resident_records().map(|(_, id)| id);
        blocks.find(|id| {
            history.block_origin(*id) == Some(BlockOrigin::History(at))
                && matches!(
                    history.block(*id),
                    Some(Block::User { .. } | Block::Text { .. } | Block::Compacted { .. })
                )
        })
    }

    /// Jump to the last visible match, or the message itself if folded.
    fn message_match_intent(
        &mut self,
        lua: &smelt_core::lua::LuaRuntime,
        theme: &smelt_edit::Theme,
        render: &SessionPreviewRender,
        at: usize,
        query: RowSearch<'_>,
    ) -> Option<TranscriptScrollIntent> {
        let block_id = self.message_block(at)?;
        let padding = RowIndex::from(render.height / 3);
        let rows = self
            .measured_block_rows(lua, render.width, block_id)
            .unwrap_or_default();
        let shown = self.display_rows(lua, render.width, theme, rows.clone());
        let shown: Vec<_> = rows.zip(&shown.rows).collect();
        for (index, row) in shown.into_iter().rev() {
            let Some(hit) = query.matches(row, index).pop() else {
                continue;
            };
            if let Some(anchor) = self.node_row_at_row(lua, render.width, index) {
                return Some(TranscriptScrollIntent::SearchJump {
                    anchor,
                    target_screen_row: padding,
                    match_start_byte_col: hit.start.byte_col,
                    match_end_byte_col: hit.end.byte_col,
                });
            }
        }
        Some(TranscriptScrollIntent::RevealBlock {
            block_id,
            screen_padding_top: padding,
            cursor: None,
        })
    }
}

impl TuiApp {
    pub(crate) fn clear_session_preview(&mut self, window: WinId) {
        if self.session_preview.window() != Some(window) {
            return;
        }
        self.session_preview.read.cancel();
        self.session_preview.shown = None;
        self.transcript.seek.give_up_in(window);
        self.watch_agent(None);
        self.transcript.previews.drop_large(0);
        if let Some(window) = self.ui.win_mut(window) {
            window.clear_materialized_rows();
        }
    }

    pub(crate) fn render_session_preview(
        &mut self,
        mut render: SessionPreviewRender,
    ) -> SessionPreviewRenderOutcome {
        self.watch_agent(render.agent.then_some(&*render.id));
        let window = self.ui.win(render.window);
        let selecting = window.is_some_and(|window| window.selection_active());
        let updates = self.session_preview.updates(&render);
        // New output only replaces what shows the end. Elsewhere it would move
        // the text being read or selected.
        if let Some(shown) = self
            .session_preview
            .shown
            .as_ref()
            .filter(|shown| updates && (selecting || shown.target == Target::Preserve))
        {
            render.cache_key.clone_from(&shown.render.cache_key);
        }
        let shown = self.session_preview.show(render);
        if selecting && shown.ready {
            shown.target = Target::Preserve;
        }
        let previews = &mut self.transcript.previews;
        let preview = previews.get(&shown.render.cache_key);
        let holds = preview.is_some_and(|preview| match shown.target {
            Target::Match(at) => preview.document.message_block(at).is_some(),
            _ => true,
        });
        if holds {
            previews.touch(&shown.render.cache_key);
            return self.show_session_preview();
        }
        if shown.failed {
            return SessionPreviewRenderOutcome::Unavailable;
        }
        if shown.reading {
            return SessionPreviewRenderOutcome::Pending;
        }
        // Another session's preview stays blank until this one loads, which
        // is usually too quick for a message to read.
        if !updates {
            self.show_session_preview_message(&[""]);
        }
        self.open_session_preview();
        SessionPreviewRenderOutcome::Pending
    }

    /// Whether the preview in `window` can have its start or end in place of what
    /// it holds.
    pub(super) fn session_preview_goes_to_ends(&self, window: WinId) -> bool {
        let selects = self.ui.win(window);
        !selects.is_some_and(|window| window.selection_active())
            && self.session_preview.shown_in(window).is_some_and(|shown| {
                let preview = self.transcript.previews.get(&shown.render.cache_key);
                preview.is_some_and(|preview| preview.saved.is_some())
            })
    }

    fn open_session_preview(&mut self) {
        let search = self.session_preview.shown.as_ref();
        let search = search.and_then(|shown| shown.render.search.as_ref());
        self.open_session_preview_at(search.map_or(Part::End, |(at, _)| Part::Message(*at)));
    }

    fn open_session_preview_at(&mut self, part: Part) {
        let shown = self.session_preview.shown.as_ref();
        // The session sends the transcript of an agent as soon as it can.
        let Some(render) = shown.map(|it| &it.render).filter(|render| !render.agent) else {
            return;
        };
        let read = Read::Open {
            sessions: self.core.sessions.clone(),
            id: render.id.clone(),
            part,
        };
        self.read_session_preview(read);
    }

    fn read_session_preview(&mut self, read: Read) {
        let preview = &mut self.session_preview;
        let (reader, results) = (Arc::clone(&preview.reader), self.event_sender.clone());
        let started = preview.read.start(move |token| {
            let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            // Another read may have held the reader for long.
            if token.cancelled() {
                return;
            }
            let found = read.run(&mut reader);
            let read = SessionPreviewRead {
                id: token.id,
                found,
            };
            let _ = results.send(AppEvent::SessionPreviewRead(read));
        });
        if let Some(shown) = &mut preview.shown {
            shown.reading = started.is_ok();
            shown.failed |= started.is_err();
        }
    }

    /// Reads what comes next to the shown records once the view gets near it,
    /// or while a seek needs it.
    pub(super) fn extend_session_preview(&mut self) {
        let Some(shown) = self.session_preview.shown.as_ref() else {
            return;
        };
        let preview = self.transcript.previews.get(&shown.render.cache_key);
        let Some(saved) = preview.and_then(|preview| preview.saved.as_ref()) else {
            return;
        };
        let window = self.ui.win(shown.render.window);
        let Some(window) = window.filter(|_| shown.ready && !shown.reading) else {
            return;
        };
        if let Some(Needs::At(place)) = self.transcript.seek.needs_in(shown.render.window) {
            self.open_session_preview_at(match place {
                Place::Start => Part::Start,
                _ => Part::End,
            });
            return;
        }
        let ahead = RowIndex::from(shown.render.height) * FETCH_AHEAD;
        let top = window.scroll_top();
        let end = window.materialized_rows().map_or(0, |rows| rows.total_rows);
        let near = |side| match side {
            Side::Before => top <= ahead,
            Side::After => top + RowIndex::from(shown.render.height) + ahead >= end,
        };
        let sought = self.transcript.seek.side_in(shown.render.window);
        let side = [Side::After, Side::Before].into_iter().find(|side| {
            saved.has_more(*side) && sought.map_or_else(|| near(*side), |sought| sought == *side)
        });
        if let Some(side) = side {
            let read = Read::More {
                address: saved.address.clone(),
                known: saved.known.clone(),
                side,
            };
            self.read_session_preview(read);
        }
    }

    /// Whether the store has records of the session that `window` previews next
    /// to the ones it holds.
    pub(super) fn session_preview_has_more(&self, window: WinId, side: Side) -> bool {
        self.session_preview.shown_in(window).is_some_and(|shown| {
            let preview = self.transcript.previews.get(&shown.render.cache_key);
            preview.is_some_and(|preview| preview.has_more(side))
        })
    }

    /// Shows the transcript of the agent whose session is `session` as it is
    /// now, if it is on display.
    pub(super) fn refresh_agent_preview(&mut self, session: &str) {
        let shown = self.session_preview.shown.as_ref();
        if shown.is_some_and(|shown| shown.render.agent && shown.render.id == session) {
            self.show_session_preview();
            self.request_session_preview_redraw();
        }
    }

    /// Draws the preview into its window.
    fn show_session_preview(&mut self) -> SessionPreviewRenderOutcome {
        let options = self.inline_options();
        let theme = self.ui.theme().clone();
        let lua = self.lua.execution();
        let query = self.session_preview.search().map(|search| search.query);
        let Some(shown) = self.session_preview.shown.as_ref() else {
            return SessionPreviewRenderOutcome::Unavailable;
        };
        let render = &shown.render;
        let preview = self.transcript.previews.get_mut(&render.cache_key);
        let (Some(preview), Some(window)) = (preview, self.ui.win(render.window)) else {
            return SessionPreviewRenderOutcome::Unavailable;
        };
        let document = &mut preview.document;
        document.set_inline_options(options);
        let intent = match shown.target {
            Target::Preserve => None,
            Target::Tail => Some(TranscriptScrollIntent::Tail),
            Target::Match(at) => query
                .and_then(|query| document.message_match_intent(&lua, &theme, render, at, query))
                .or(Some(TranscriptScrollIntent::Tail)),
        };
        let follow_tail = intent == Some(TranscriptScrollIntent::Tail);
        if let Some(intent) = intent {
            document.set_pending_scroll_intent(intent);
        }
        let request = MaterializeRequest {
            win: render.window,
            buf: window.buf,
            document_handle: None,
            rect: Rect {
                height: render.height,
                width: render.width,
                ..Rect::default()
            },
            columns: smelt_edit::WindowColumns::plain(render.width),
            scroll_top: window.scroll_top(),
            follow_tail,
        };
        project_transcript_window(document, &lua, &theme, &mut self.ui, request, None);
        let more = preview.has_more(Side::After);
        let window = self.ui.win(request.win);
        let Some(rows) = window.and_then(|window| window.materialized_rows()) else {
            return SessionPreviewRenderOutcome::Unavailable;
        };
        let tail = smelt_edit::tail_scroll_top(rows.total_rows, request.rect.height);
        if let Some(shown) = &mut self.session_preview.shown {
            shown.ready = true;
            shown.target = if rows.clamped_scroll >= tail && !more {
                Target::Tail
            } else {
                Target::Preserve
            };
        }
        self.extend_session_preview();
        SessionPreviewRenderOutcome::Ready(rows)
    }

    pub(crate) fn session_preview_is_attached_to(&self, window: WinId) -> bool {
        let shown = self.session_preview.shown_in(window);
        shown.is_some_and(|shown| shown.ready)
            && self.ui.win(window).is_some_and(|window| {
                self.ui
                    .buf(window.buf)
                    .is_some_and(|buffer| window.has_current_materialized_rows(buffer))
            })
    }

    pub(crate) fn with_session_preview_display_document<R>(
        &mut self,
        window: WinId,
        f: impl FnOnce(&mut dyn smelt_edit::DisplayDocument) -> R,
    ) -> Option<R> {
        let render = &self.session_preview.shown_in(window)?.render;
        let preview = self.transcript.previews.get_mut(&render.cache_key)?;
        let mut document = super::transcript::TranscriptDisplayDocument::new(
            &mut preview.document,
            &self.lua,
            render.width,
            self.ui.theme(),
        );
        Some(f(&mut document))
    }

    pub(crate) fn navigate_session_preview(
        &mut self,
        window: WinId,
        intent: TranscriptScrollIntent,
    ) -> bool {
        if !self.session_preview_is_attached_to(window) {
            return false;
        }
        let Some(shown) = &mut self.session_preview.shown else {
            return false;
        };
        let preview = self.transcript.previews.get_mut(&shown.render.cache_key);
        let Some(preview) = preview else {
            return false;
        };
        // The projection reports where the move ends up.
        shown.target = Target::Preserve;
        preview.document.set_pending_scroll_intent(intent);
        self.show_session_preview();
        true
    }

    pub(super) fn handle_session_preview_read(&mut self, read: SessionPreviewRead) {
        let runtime = &mut self.session_preview;
        if !runtime.read.is_current(read.id) {
            return;
        }
        let Some(shown) = &mut runtime.shown else {
            return;
        };
        shown.reading = false;
        let (window, key) = (shown.render.window, shown.render.cache_key.clone());
        let opened = match read.found {
            Ok(Found::Opened(Some(opened))) => opened,
            Ok(Found::Opened(None)) => {
                shown.failed = true;
                self.show_session_preview_message(&["  (session missing)"]);
                return;
            }
            Ok(Found::More(side, records)) => {
                let preview = self.transcript.previews.get_mut(&key);
                if preview.is_some_and(|preview| preview.extend(side, records)) {
                    self.show_session_preview();
                    self.resume_transcript_seek();
                } else {
                    self.transcript.previews.remove(&key);
                    self.transcript.seek.give_up_in(window);
                    self.open_session_preview();
                }
                self.request_session_preview_redraw();
                return;
            }
            Err(_) if shown.ready => {
                if let Some(preview) = self.transcript.previews.get_mut(&key) {
                    preview.saved = None;
                }
                self.transcript.seek.give_up_in(window);
                self.notify_error("Could not read the rest of the session".into());
                return;
            }
            Err(_) => {
                shown.failed = true;
                self.show_session_preview_message(&[
                    "  (session preview unavailable)",
                    "",
                    "  persisted content could not be loaded",
                ]);
                return;
            }
        };
        let preview = match opened {
            Opened::Records { saved, records } => {
                let mut history = BlockHistory::default();
                history.insert_records(None, records);
                SessionPreview {
                    document: history.into(),
                    saved: Some(saved),
                }
            }
            Opened::History(session) => {
                let transcript = self.with_lua(|lua| build_transcript_from_session(lua, &session));
                SessionPreview::whole(transcript.history)
            }
        };
        self.transcript.previews.store(key, preview);
        self.show_session_preview();
        self.resume_transcript_seek();
        self.request_session_preview_redraw();
    }

    fn show_session_preview_message(&mut self, lines: &[&str]) {
        let shown = self.session_preview.window();
        let Some(window) = shown.and_then(|window| self.ui.win_mut(window)) else {
            return;
        };
        window.clear_materialized_rows();
        window.pin_scroll(0);
        let buffer = window.buf;
        if let Some(buffer) = self.ui.buf_mut(buffer) {
            buffer.set_all_lines(lines.iter().map(|line| (*line).to_owned()).collect());
        }
        self.request_session_preview_redraw();
    }

    fn request_session_preview_redraw(&mut self) {
        self.ui.force_redraw();
        self.request_urgent_render();
    }

    /// How many records the preview on display holds.
    #[cfg(test)]
    pub(super) fn session_preview_records(&self) -> usize {
        let shown = self.session_preview.shown.as_ref();
        let preview = shown.and_then(|it| self.transcript.previews.get(&it.render.cache_key));
        preview.map_or(0, |preview| preview.document.history().record_count())
    }

    #[cfg(test)]
    pub(super) fn hold_next_session_preview_read(&mut self) -> std::sync::mpsc::Sender<()> {
        self.session_preview.read.hold_next().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(key: &str) -> SessionPreviewRender {
        SessionPreviewRender {
            id: key.into(),
            agent: false,
            cache_key: key.into(),
            search: None,
            width: 80,
            height: 20,
            window: WinId(2),
        }
    }

    #[test]
    fn a_preview_keeps_its_view_until_another_session_or_match_is_shown() {
        let mut runtime = SessionPreviewRuntime::default();
        let mut searched = render("first");
        searched.search = Some((0, "parse".into()));
        let shown = runtime.show(searched.clone());
        assert_eq!(shown.target, Target::Match(0));
        shown.target = Target::Preserve;
        shown.ready = true;

        searched.width = 60;
        let resized = runtime.show(searched.clone());
        assert_eq!((resized.target, resized.ready), (Target::Preserve, true));

        searched.search = Some((0, "parser".into()));
        assert_eq!(runtime.show(searched).target, Target::Match(0));

        let other = runtime.show(render("second"));
        assert_eq!((other.target, other.ready), (Target::Tail, false));
    }

    #[test]
    fn a_match_in_an_assistant_turn_is_in_its_reply() {
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        let turn = BlockOrigin::History(7);
        let text = || "parser".to_owned();
        let thinking = Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: text().into(),
            kind: protocol::ReasoningKind::Raw,
        };
        let call = Block::ToolCall {
            call_id: "read".into(),
            name: "read".into(),
            summary: protocol::StyledLines::from_plain(text()),
            args: Default::default(),
        };
        let reply = Block::Text {
            content: text().into(),
        };
        let ids: Vec<_> = [thinking, reply, call]
            .into_iter()
            .map(|block| transcript.push_with_origin(block, turn))
            .collect();
        let document = TranscriptDocument::from(transcript.history);
        assert_eq!(document.message_block(7), ids[1]);
    }
}
