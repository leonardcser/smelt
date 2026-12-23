use crate::app::search::SearchDirection;
use crate::app::transcript::{
    TranscriptSearchBound, TranscriptSearchMatch, TranscriptSearchPositionKey,
};
use crate::app::TuiApp;
use crate::smelt_edit::{DocPosition, RowIndex, SearchPattern};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use super::latest_worker::{LatestWorker, Mailbox};

const SEARCH_TRANSCRIPT_PREFETCH_ENTRIES: usize = 64;

/// Search text of the blocks the store may not hold yet, reused across
/// keystrokes while the history is unchanged.
#[derive(Debug)]
pub(crate) struct DirtyTranscriptText {
    generation: u64,
    blocks: Vec<(smelt_transcript::transcript_model::BlockId, Box<str>)>,
}

impl DirtyTranscriptText {
    fn build(history: &smelt_transcript::transcript_model::BlockHistory) -> Self {
        let blocks = history
            .unsaved_block_ids()
            .iter()
            .filter_map(|id| {
                let record = history.block(*id)?;
                let indexed = smelt_transcript::transcript_model::transcript_indexed_text(
                    record,
                    history.tool_state(*id),
                )
                .indexed_text;
                Some((*id, indexed.into_boxed_str()))
            })
            .collect();
        Self {
            generation: history.generation(),
            blocks,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TranscriptSearchSession {
    width: u16,
    total_rows: RowIndex,
    /// The history generation whose loaded blocks this session walks, when no
    /// store could name its candidates.
    loaded_generation: Option<u64>,
    /// The block a candidate walk starts from before any match is current.
    origin_block_idx: Option<u64>,
    /// Matches at or past where the search started, fixed when it began.
    start_bound: TranscriptSearchBound,
    candidate_blocks: TranscriptCandidateBlocks,
    /// Matches of each scanned candidate block, in document order.
    block_matches: HashMap<u64, Vec<TranscriptSearchMatch>>,
    pub(super) matches: Vec<TranscriptSearchMatch>,
    pub(super) current: Option<usize>,
}

/// Blocks the session store reports holding a query, with the block ranges
/// over which that list is complete. A walk that leaves the covered ranges
/// loads the next page from the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptCandidateBlocks {
    blocks: BTreeSet<u64>,
    /// Sorted, disjoint, non-adjacent block ranges. An end of `u64::MAX`
    /// covers every block from the start on.
    covered: Vec<Range<u64>>,
}

/// Where a walk over candidate blocks goes next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateStep {
    Block(u64),
    /// The candidates from this block on are unknown until a page loads.
    Load(u64),
    /// No candidate lies further that way.
    End,
}

impl TranscriptCandidateBlocks {
    /// Candidates known for every block.
    pub(crate) fn complete(blocks: impl IntoIterator<Item = u64>) -> Self {
        Self {
            blocks: blocks.into_iter().collect(),
            covered: std::iter::once(0..u64::MAX).collect(),
        }
    }

    /// Adds a store page of at most `limit` candidates found from `origin`
    /// toward `direction`. A short page covers every block that way.
    pub(crate) fn insert_page(
        &mut self,
        origin: u64,
        direction: SearchDirection,
        page: &[u64],
        limit: usize,
    ) {
        self.blocks.extend(page.iter().copied());
        let full = page.len() >= limit;
        let range = match direction {
            SearchDirection::Forward => {
                let end = match page.iter().max() {
                    Some(last) if full => last.saturating_add(1),
                    _ => u64::MAX,
                };
                origin..end
            }
            SearchDirection::Backward => {
                let start = match page.iter().min() {
                    Some(first) if full => *first,
                    _ => 0,
                };
                start..origin.saturating_add(1)
            }
        };
        self.cover(range);
    }

    /// Adds blocks known to hold the query, such as unsaved ones the store
    /// cannot report.
    pub(crate) fn insert_blocks(&mut self, blocks: impl IntoIterator<Item = u64>) {
        self.blocks.extend(blocks);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = u64> + '_ {
        self.blocks.iter().copied()
    }

    fn cover(&mut self, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        let mut merged = range;
        self.covered.retain(|covered| {
            let touches = covered.start <= merged.end && merged.start <= covered.end;
            if touches {
                merged = merged.start.min(covered.start)..merged.end.max(covered.end);
            }
            !touches
        });
        let at = self
            .covered
            .partition_point(|covered| covered.start < merged.start);
        self.covered.insert(at, merged);
    }

    fn covering(&self, block: u64) -> Option<Range<u64>> {
        self.covered
            .iter()
            .find(|range| range.start <= block && (block < range.end || range.end == u64::MAX))
            .cloned()
    }

    /// The first candidate at `from` or past it toward `direction`.
    fn step(&self, from: u64, direction: SearchDirection) -> CandidateStep {
        let Some(range) = self.covering(from) else {
            return CandidateStep::Load(from);
        };
        match direction {
            SearchDirection::Forward => match self.blocks.range(from..).next() {
                Some(block) if range.end == u64::MAX || *block < range.end => {
                    CandidateStep::Block(*block)
                }
                _ if range.end == u64::MAX => CandidateStep::End,
                _ => CandidateStep::Load(range.end),
            },
            SearchDirection::Backward => match self.blocks.range(range.start..=from).next_back() {
                Some(block) => CandidateStep::Block(*block),
                None if range.start == 0 => CandidateStep::End,
                None => CandidateStep::Load(range.start - 1),
            },
        }
    }
}

pub(super) struct TranscriptSearchStore {
    store_address: super::transcript::TranscriptStoreAddress,
    reader: smelt_store::SessionReader,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptSearchContext {
    pub(crate) session_id: String,
}

#[derive(Debug)]
pub struct TranscriptSearchWorkerResult {
    pub(crate) generation: u64,
    pub(crate) context: TranscriptSearchContext,
    pub(crate) query: String,
    pub(crate) direction: SearchDirection,
    pub(crate) candidates: SqliteTranscriptCandidateBlocks,
}

#[derive(Clone, Debug)]
pub(super) struct TranscriptSearchWorkerRequest {
    pub(super) generation: u64,
    pub(super) context: TranscriptSearchContext,
    pub(super) store_address: super::transcript::TranscriptStoreAddress,
    pub(super) query: String,
    pub(super) origin_block_idx: Option<u64>,
    pub(super) direction: SearchDirection,
}

pub(super) type TranscriptSearchWorker = LatestWorker<TranscriptSearchWorkerRequest>;

impl TranscriptSearchWorker {
    pub(super) fn spawn(
        event_tx: tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
    ) -> Self {
        Self::start("smelt-transcript-search", move |mailbox| {
            transcript_search_worker_loop(mailbox, event_tx)
        })
    }
}

fn transcript_search_worker_loop(
    mailbox: Arc<Mailbox<TranscriptSearchWorkerRequest>>,
    event_tx: tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
) {
    let mut store: Option<TranscriptSearchStore> = None;
    while let Some((token, request)) = mailbox.recv() {
        let cancelled = || token.cancelled();
        if store
            .as_ref()
            .is_none_or(|store| store.store_address != request.store_address)
        {
            store = TranscriptSearchStore::open(request.store_address.clone()).ok();
        }
        let candidates = match store
            .as_ref()
            .map(|store| persistent_transcript_candidate_blocks(store, &request))
        {
            Some(Ok(candidates)) => candidates,
            Some(Err(_)) | None => SqliteTranscriptCandidateBlocks::default(),
        };
        if cancelled() {
            continue;
        }
        if event_tx
            .send(crate::app::AppEvent::TranscriptSearchCompleted(
                TranscriptSearchWorkerResult {
                    generation: request.generation,
                    context: request.context,
                    query: request.query,
                    direction: request.direction,
                    candidates,
                },
            ))
            .is_err()
        {
            return;
        }
    }
}

fn persistent_transcript_candidate_blocks(
    store: &TranscriptSearchStore,
    request: &TranscriptSearchWorkerRequest,
) -> smelt_store::Result<SqliteTranscriptCandidateBlocks> {
    let mut candidates = TranscriptCandidateBlocks::default();
    store.load_candidate_page(
        &mut candidates,
        SearchPattern::parse(&request.query).needle,
        request.origin_block_idx,
        request.direction,
    )?;
    Ok(SqliteTranscriptCandidateBlocks {
        candidates,
        available: true,
    })
}

impl TranscriptSearchStore {
    fn open(store_address: super::transcript::TranscriptStoreAddress) -> smelt_store::Result<Self> {
        let reader = store_address.reader()?;
        Ok(Self {
            store_address,
            reader,
        })
    }

    /// Loads the page of candidates for `needle` from `origin` toward
    /// `direction`, from the transcript edge without an origin.
    fn load_candidate_page(
        &self,
        candidates: &mut TranscriptCandidateBlocks,
        needle: &str,
        origin: Option<u64>,
        direction: SearchDirection,
    ) -> smelt_store::Result<()> {
        let store_direction = match direction {
            SearchDirection::Forward => smelt_store::TranscriptSearchDirection::Forward,
            SearchDirection::Backward => smelt_store::TranscriptSearchDirection::Backward,
        };
        let limit = SEARCH_TRANSCRIPT_PREFETCH_ENTRIES;
        let page = self
            .reader
            .search_transcript_candidate_page(needle, origin, store_direction, limit)?
            .into_iter()
            .map(|candidate| candidate.block_idx)
            .collect::<Vec<_>>();
        let origin = origin.unwrap_or(match direction {
            SearchDirection::Forward => 0,
            SearchDirection::Backward => u64::MAX,
        });
        candidates.insert_page(origin, direction, &page, limit);
        Ok(())
    }

    fn record_count(&self) -> smelt_store::Result<usize> {
        Ok(self.reader.head()?.transcript_record_count.as_usize())
    }
}

/// Where a search started in the transcript, captured before any match
/// preview moved the loaded window.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TranscriptSearchOrigin {
    pub(crate) anchor: crate::app::transcript::TranscriptSearchAnchor,
    pub(crate) block_idx: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SqliteTranscriptCandidateBlocks {
    pub(crate) candidates: TranscriptCandidateBlocks,
    pub(crate) available: bool,
}

/// Whether the rendered rows of a block with `text` may hold `needle`. Markup
/// can split the needle in the source, so only a missing run of three bytes
/// rules a block out.
fn may_hold(text: &str, needle: &str) -> bool {
    needle
        .as_bytes()
        .windows(3)
        .all(|run| text.as_bytes().windows(3).any(|bytes| bytes == run))
}

impl TuiApp {
    fn transcript_search_viewport_rows(&self) -> u16 {
        self.transcript_win()
            .viewport
            .map(|viewport| viewport.rect.height)
            .unwrap_or(20)
            .max(1)
    }

    fn activate_transcript_search_candidate_window(
        &mut self,
        candidate_blocks: &TranscriptCandidateBlocks,
        origin: DocPosition,
        direction: SearchDirection,
        preferred_origin_block: Option<u64>,
    ) {
        let origin_block = preferred_origin_block
            .or_else(|| self.transcript_candidate_origin_block(origin, direction));
        let Some(block_idx) =
            transcript_search_activation_block(candidate_blocks, origin_block, direction)
        else {
            return;
        };
        let width = self.transcript_width() as u16;
        let viewport_rows = self.transcript_search_viewport_rows();
        let _ = self
            .conversation
            .transcript_mut()
            .activate_record_window_for_block_idx(width, block_idx, viewport_rows);
    }

    pub(super) fn dirty_transcript_candidate_blocks(&mut self, query: &str) -> Vec<u64> {
        let history = self.conversation.transcript().history();
        if history.records_durable() {
            return Vec::new();
        }
        let _perf = smelt_perf::perf::begin("search:transcript:dirty_candidate_scan");
        let search = self.overlays.search_state_mut();
        let text = match search.dirty_text.take() {
            Some(text) if text.generation == history.generation() => text,
            _ => DirtyTranscriptText::build(history),
        };
        let needle = SearchPattern::parse(query).needle;
        let out: Vec<u64> = text
            .blocks
            .iter()
            .filter(|(_, indexed)| indexed.contains(needle))
            .map(|(id, _)| id.get())
            .collect();
        smelt_perf::perf::record_value(
            "search:transcript:dirty_candidates_scanned",
            text.blocks.len() as u64,
        );
        search.dirty_text = Some(text);
        smelt_perf::perf::record_value(
            "search:transcript:dirty_candidate_blocks",
            out.len() as u64,
        );
        out
    }

    fn transcript_search_store(&mut self) -> Option<&TranscriptSearchStore> {
        let store_address = self.conversation.transcript().store_address()?.clone();
        if self
            .overlays
            .transcript_search_store()
            .is_none_or(|store| store.store_address != store_address)
        {
            let store = TranscriptSearchStore::open(store_address).ok()?;
            self.overlays.install_transcript_search_store(store);
        }
        self.overlays.transcript_search_store()
    }

    fn sqlite_transcript_candidate_blocks(
        &mut self,
        query: &str,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> SqliteTranscriptCandidateBlocks {
        let dirty_blocks = self.dirty_transcript_candidate_blocks(query);
        let needle = SearchPattern::parse(query).needle;
        let width = self.transcript_width() as u16;
        let origin_block = self
            .conversation
            .transcript_mut()
            .block_id_at_or_before_row(
                &self.lua,
                width,
                origin.row,
                matches!(direction, SearchDirection::Forward),
            )
            .map(|id| id.get());
        let records_persisted = self.conversation.document().records_persisted();
        let sqlite_candidates = self.transcript_search_store().and_then(|db| {
            let mut candidates = TranscriptCandidateBlocks::default();
            db.load_candidate_page(&mut candidates, needle, origin_block, direction)
                .ok()?;
            if candidates.is_empty() && !records_persisted && db.record_count().ok() == Some(0) {
                return None;
            }
            Some(candidates)
        });
        let sqlite_available = sqlite_candidates.is_some();
        let mut candidates = match sqlite_candidates {
            Some(candidates) => {
                smelt_perf::perf::record_value("search:transcript:sqlite_available", 1);
                smelt_perf::perf::record_value(
                    "search:transcript:sqlite_candidate_blocks",
                    candidates.blocks.len() as u64,
                );
                candidates
            }
            None => {
                smelt_perf::perf::record_value("search:transcript:sqlite_available", 0);
                TranscriptCandidateBlocks::complete([])
            }
        };
        candidates.insert_blocks(dirty_blocks);
        let available = sqlite_available || !candidates.is_empty();
        if !available {
            return SqliteTranscriptCandidateBlocks::default();
        }
        SqliteTranscriptCandidateBlocks {
            candidates,
            available,
        }
    }

    /// The loaded blocks that may hold `query`, for a session no store covers.
    fn loaded_transcript_candidate_blocks(&self, query: &str) -> TranscriptCandidateBlocks {
        let needle = SearchPattern::parse(query).needle;
        let history = self.conversation.transcript().history();
        TranscriptCandidateBlocks::complete(
            history
                .window()
                .iter()
                .filter(|id| {
                    history.block(**id).is_some_and(|block| {
                        let text = smelt_transcript::transcript_model::transcript_indexed_text(
                            block,
                            history.tool_state(**id),
                        );
                        may_hold(&text.indexed_text, needle)
                    })
                })
                .map(|id| id.get()),
        )
    }

    pub(super) fn new_transcript_search_session(
        &mut self,
        query: &str,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> Option<TranscriptSearchSession> {
        let sqlite_candidates = self.sqlite_transcript_candidate_blocks(query, origin, direction);
        self.new_transcript_search_session_with_candidates(
            query,
            origin,
            direction,
            sqlite_candidates,
            None,
        )
    }

    pub(super) fn new_transcript_search_session_with_candidates(
        &mut self,
        query: &str,
        origin: DocPosition,
        direction: SearchDirection,
        sqlite_candidates: SqliteTranscriptCandidateBlocks,
        origin_anchor: Option<TranscriptSearchOrigin>,
    ) -> Option<TranscriptSearchSession> {
        let width = self.transcript_width() as u16;
        self.sync_transcript_renderer_generation();
        let (candidate_blocks, loaded_generation) = if sqlite_candidates.available {
            (sqlite_candidates.candidates, None)
        } else {
            (
                self.loaded_transcript_candidate_blocks(query),
                Some(self.conversation.transcript().history().generation()),
            )
        };
        let start_bound = match origin_anchor.map(|origin| origin.anchor) {
            Some(anchor @ crate::app::transcript::TranscriptSearchAnchor::Content(_)) => {
                TranscriptSearchBound::inclusive(anchor.position_key(origin.byte_col))
            }
            _ => {
                let total_rows = self
                    .conversation
                    .transcript_mut()
                    .total_rows(&self.lua, width);
                self.transcript_search_bound_for_origin(total_rows, origin, direction)
            }
        };
        let origin_block_idx = origin_anchor
            .and_then(|origin| origin.block_idx)
            .or_else(|| self.transcript_candidate_origin_block(origin, direction));
        self.activate_transcript_search_candidate_window(
            &candidate_blocks,
            origin,
            direction,
            origin_block_idx,
        );
        let total_rows = self
            .conversation
            .transcript_mut()
            .total_rows(&self.lua, width);
        smelt_perf::perf::record_value(
            "search:transcript:candidates",
            candidate_blocks.blocks.len() as u64,
        );
        Some(TranscriptSearchSession {
            width,
            total_rows,
            loaded_generation,
            origin_block_idx,
            start_bound,
            candidate_blocks,
            block_matches: HashMap::new(),
            matches: Vec::new(),
            current: None,
        })
    }

    /// Brings `session` up to date with the transcript. Returns false when a
    /// new session has to replace it.
    pub(super) fn sync_transcript_search_session(
        &mut self,
        session: &mut TranscriptSearchSession,
        query: &str,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> bool {
        self.sync_transcript_renderer_generation();
        if session.width != self.transcript_width() as u16 {
            return false;
        }
        if let Some(generation) = session.loaded_generation {
            return generation == self.conversation.transcript().history().generation()
                && !self
                    .sqlite_transcript_candidate_blocks(query, origin, direction)
                    .available;
        }
        let dirty = self.dirty_transcript_candidate_blocks(query);
        session.candidate_blocks.insert_blocks(dirty);
        true
    }

    /// Moves `session` to the next match from `origin_bound`, or from where
    /// the search started, toward `direction`. `None` without a match, or
    /// while the next candidate is still loading.
    pub(super) fn advance_transcript_search(
        &mut self,
        session: &mut TranscriptSearchSession,
        query: &str,
        direction: SearchDirection,
        origin_bound: Option<TranscriptSearchBound>,
    ) -> Option<TranscriptSearchMatch> {
        let _perf = smelt_perf::perf::begin("search:transcript:advance");
        if query.is_empty() || session.total_rows == 0 {
            return None;
        }
        let origin_bound = origin_bound.unwrap_or(session.start_bound);
        let origin_block = session
            .current
            .and_then(|index| session.matches.get(index))
            .and_then(|matched| matched.anchor.block_id())
            .map(|id| id.get())
            .or(session.origin_block_idx);
        let found = match self.walk_transcript_candidates(
            session,
            query,
            origin_block,
            None,
            Some(origin_bound),
            direction,
        ) {
            MatchScan::Found(found) => Some(found),
            MatchScan::Pending => None,
            MatchScan::Exhausted => match self.walk_transcript_candidates(
                session,
                query,
                None,
                origin_block,
                None,
                direction,
            ) {
                MatchScan::Found(found) => Some(found),
                MatchScan::Pending | MatchScan::Exhausted => None,
            },
        }?;
        let matched = session.matches.get(found).copied()?;
        session.current = Some(found);
        Some(matched)
    }
    /// The bound of matches at or past display position `origin`. Positions
    /// shift as window loads replace estimated rows, so a search computes this
    /// once, before it loads anything.
    pub(super) fn transcript_search_bound_for_origin(
        &mut self,
        total_rows: RowIndex,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> TranscriptSearchBound {
        if matches!(direction, SearchDirection::Backward) && origin.row == RowIndex::MAX {
            return TranscriptSearchBound::inclusive(TranscriptSearchPositionKey::max());
        }
        let row = origin.row.min(total_rows.saturating_sub(1));
        let width = self.transcript_width() as u16;
        let anchor = self
            .conversation
            .transcript_mut()
            .search_anchor_at_row(&self.lua, width, row);
        let key = match (anchor, direction) {
            (
                crate::app::transcript::TranscriptSearchAnchor::EstimatedRow(_),
                SearchDirection::Forward,
            ) => TranscriptSearchPositionKey::min(),
            (
                crate::app::transcript::TranscriptSearchAnchor::EstimatedRow(_),
                SearchDirection::Backward,
            ) => TranscriptSearchPositionKey::max(),
            _ => anchor.position_key(origin.byte_col),
        };
        TranscriptSearchBound::inclusive(key)
    }

    /// Walks candidate blocks from `from` (the transcript edge when `None`)
    /// through `until` (the opposite edge when `None`) toward `direction`,
    /// scanning each, until one holds a match within `bound`.
    fn walk_transcript_candidates(
        &mut self,
        session: &mut TranscriptSearchSession,
        query: &str,
        from: Option<u64>,
        until: Option<u64>,
        bound: Option<TranscriptSearchBound>,
        direction: SearchDirection,
    ) -> MatchScan {
        let needle = SearchPattern::parse(query).needle;
        let mut at = from.unwrap_or(match direction {
            SearchDirection::Forward => 0,
            SearchDirection::Backward => u64::MAX,
        });
        loop {
            let block_idx = match session.candidate_blocks.step(at, direction) {
                CandidateStep::Block(block_idx) => block_idx,
                CandidateStep::End => return MatchScan::Exhausted,
                CandidateStep::Load(origin) => {
                    let loaded = self.transcript_search_store().is_some_and(|store| {
                        store
                            .load_candidate_page(
                                &mut session.candidate_blocks,
                                needle,
                                Some(origin),
                                direction,
                            )
                            .is_ok()
                    });
                    if !loaded {
                        return MatchScan::Exhausted;
                    }
                    continue;
                }
            };
            let past_until = until.is_some_and(|until| match direction {
                SearchDirection::Forward => block_idx > until,
                SearchDirection::Backward => block_idx < until,
            });
            if past_until {
                return MatchScan::Exhausted;
            }
            if !session.block_matches.contains_key(&block_idx)
                && self.scan_transcript_candidate_block(session, query, block_idx)
                    == CandidateScan::Pending
            {
                return MatchScan::Pending;
            }
            let block_matches = session
                .block_matches
                .get(&block_idx)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let within = |matched: &&TranscriptSearchMatch| {
                bound.is_none_or(|bound| match direction {
                    SearchDirection::Forward => bound.contains_forward(matched.start_key()),
                    SearchDirection::Backward => bound.contains_backward(matched.start_key()),
                })
            };
            let found = match direction {
                SearchDirection::Forward => block_matches.iter().find(within),
                SearchDirection::Backward => block_matches.iter().rev().find(within),
            };
            if let Some(found) = found.copied() {
                let index = session
                    .matches
                    .iter()
                    .position(|matched| matched.same_position(&found));
                if let Some(index) = index {
                    return MatchScan::Found(index);
                }
            }
            at = match direction {
                SearchDirection::Forward if block_idx < u64::MAX - 1 => block_idx + 1,
                SearchDirection::Backward if block_idx > 0 => block_idx - 1,
                _ => return MatchScan::Exhausted,
            };
        }
    }

    fn transcript_candidate_origin_block(
        &mut self,
        origin: DocPosition,
        direction: SearchDirection,
    ) -> Option<u64> {
        let width = self.transcript_width() as u16;
        self.conversation
            .transcript_mut()
            .block_id_at_or_before_row(
                &self.lua,
                width,
                origin.row,
                matches!(direction, SearchDirection::Forward),
            )
            .map(|id| id.get())
    }

    /// Scans candidate `block_idx` for matches. A block whose records are
    /// still loading stays unscanned and reports [`CandidateScan::Pending`].
    fn scan_transcript_candidate_block(
        &mut self,
        session: &mut TranscriptSearchSession,
        query: &str,
        block_idx: u64,
    ) -> CandidateScan {
        let _perf = smelt_perf::perf::begin("search:transcript:scan_candidate_block");
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let viewport_rows = self.transcript_search_viewport_rows();
        let _ = self
            .conversation
            .transcript_mut()
            .activate_record_window_for_block_idx(width, block_idx, viewport_rows);
        let rows = self.conversation.transcript_mut().measured_block_rows(
            &self.lua,
            width,
            smelt_transcript::transcript_model::BlockId::new(block_idx),
        );
        if rows.is_none() && self.conversation.transcript().window_load_is_pending() {
            return CandidateScan::Pending;
        }
        let theme = self.ui.theme().clone();
        let rows = rows.unwrap_or_default();
        let scanned_rows = rows.end - rows.start;
        let mut block_matches = if scanned_rows == 0 {
            Vec::new()
        } else {
            self.conversation
                .transcript_mut()
                .search_matches_for_row_range(
                    &self.lua,
                    width,
                    &theme,
                    rows.start,
                    scanned_rows,
                    query,
                )
        };
        block_matches.sort_by_key(TranscriptSearchMatch::sort_key);
        block_matches.dedup_by(|a, b| a.same_position(b));
        merge_transcript_matches(&mut session.matches, block_matches.iter().copied());
        session.block_matches.insert(block_idx, block_matches);
        smelt_perf::perf::record_value("search:transcript:scanned_entries", 1);
        smelt_perf::perf::record_value("search:transcript:scanned_rows", scanned_rows);
        smelt_perf::perf::record_value(
            "search:transcript:cached_matches",
            session.matches.len() as u64,
        );
        CandidateScan::Scanned
    }
}

/// How scanning one candidate block ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateScan {
    Scanned,
    /// The block's records are still loading.
    Pending,
}

/// How a scan for the next match ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchScan {
    /// The index of the match in the session's cached matches.
    Found(usize),
    /// No candidate that way holds a match.
    Exhausted,
    /// The next candidate is still loading.
    Pending,
}

fn transcript_search_activation_block(
    candidate_blocks: &TranscriptCandidateBlocks,
    origin_block: Option<u64>,
    direction: SearchDirection,
) -> Option<u64> {
    match direction {
        SearchDirection::Forward => origin_block
            .and_then(|origin_block| {
                candidate_blocks
                    .iter()
                    .find(|block_idx| *block_idx >= origin_block)
            })
            .or_else(|| candidate_blocks.iter().next()),
        SearchDirection::Backward => origin_block
            .and_then(|origin_block| {
                candidate_blocks
                    .iter()
                    .rev()
                    .find(|block_idx| *block_idx <= origin_block)
            })
            .or_else(|| candidate_blocks.iter().next_back()),
    }
}

fn merge_transcript_matches(
    matches: &mut Vec<TranscriptSearchMatch>,
    ranges: impl IntoIterator<Item = TranscriptSearchMatch>,
) {
    matches.extend(ranges);
    matches.sort_by_key(TranscriptSearchMatch::sort_key);
    matches.dedup_by(|a, b| a.same_position(b));
}

pub(super) fn previous_search_position(pos: DocPosition) -> DocPosition {
    if pos.byte_col == 0 {
        DocPosition {
            row: pos.row.saturating_sub(1),
            byte_col: usize::MAX,
        }
    } else {
        DocPosition {
            row: pos.row,
            byte_col: pos.byte_col - 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_search_worker_cancels_and_joins_in_flight_work() {
        let store_address = tempfile::tempdir().unwrap();
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = TranscriptSearchWorker::spawn(event_tx);
        worker.set_delay(std::time::Duration::from_secs(30));
        worker.request(TranscriptSearchWorkerRequest {
            generation: 1,
            context: TranscriptSearchContext {
                session_id: "1".repeat(64),
            },
            store_address: crate::app::transcript::TranscriptStoreAddress::new(
                smelt_store::Store::new(store_address.path()),
                "1".repeat(64),
            ),
            query: "needle".into(),
            origin_block_idx: None,
            direction: SearchDirection::Forward,
        });
        std::thread::sleep(std::time::Duration::from_millis(20));

        let started = std::time::Instant::now();
        drop(worker);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "search worker did not cooperatively stop during drop"
        );
    }

    #[test]
    fn sparse_search_loads_only_the_match_and_rereads_after_eviction() {
        use crate::app::test_harness::TestApp;
        use crate::app::{AppFocus, TRANSCRIPT_WIN};
        use crate::smelt_edit::VimMode;

        const MATCH_INDEX: usize = 42;
        const RECORDS: usize = 3000;
        const LAST: usize = RECORDS - 1;
        const QUERY: &str = "phase-five-unique-search-target";

        let mut app = TestApp::builder().with_vim(true).build();
        app.tui.handle_resize(100, 32);
        for index in 0..RECORDS {
            let marker = if index == MATCH_INDEX {
                QUERY
            } else {
                "ordinary"
            };
            app.tui
                .push_block(smelt_transcript::transcript_model::Block::Text {
                    content: format!("search block {index}: {marker}").into(),
                });
        }
        let match_id = app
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
                    .block(*id)
                    .and_then(smelt_transcript::transcript_model::Block::raw_text)
                    .is_some_and(|text| text.contains(QUERY))
            })
            .expect("search target block");
        app.tui.save_session_and_flush();
        let loaded = crate::app::transcript::LoadedTranscript::stored_tail(
            app.tui
                .core
                .sessions
                .address(app.tui.conversation.session().id.clone()),
            100,
            32,
        )
        .expect("load sparse transcript");
        app.clear_transcript();
        app.replace_transcript_document_for_harness(
            crate::app::transcript::TranscriptDocument::from_loaded_transcript(loaded),
        );
        app.tui.app_focus = AppFocus::Content;
        app.tui.ui.set_focus(TRANSCRIPT_WIN);
        app.tui
            .transcript_win_mut()
            .configure(|c| c.vim_enabled = true);
        app.tui.transcript_win_mut().set_vim_mode(VimMode::Normal);
        app.render_silent();

        app.submit_search(TRANSCRIPT_WIN, SearchDirection::Forward, QUERY.to_string());
        app.render_silent();
        let first = app.tui.conversation.transcript().memory_snapshot();
        assert!(first.window_loads > 0);
        assert!(
            first.window_loads <= 2,
            "a search reads more than the window of its match and the window it shows: {first:?}"
        );
        assert!(app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .filter_map(|id| app.tui.conversation.transcript().history().block(*id))
            .filter_map(smelt_transcript::transcript_model::Block::raw_text)
            .any(|text| text.contains(QUERY)));

        app.render_silent();
        assert_eq!(
            app.tui
                .conversation
                .transcript()
                .memory_snapshot()
                .window_loads,
            first.window_loads,
            "render reread a block that remained in the viewport working set"
        );

        app.tui.clear_search();
        // The record left memory; its block id comes from the store.
        assert!(app.tui.reveal_transcript_record_block(LAST, 0, true));
        app.render_silent();
        assert!(app.tui.reveal_transcript_target_at_top(
            LAST,
            smelt_transcript::transcript_model::BlockId::new(LAST as u64),
            0,
            true,
        ));
        app.render_silent();
        assert!(!app
            .tui
            .conversation
            .transcript()
            .history()
            .contains(match_id));
        let before_reveal = app.tui.conversation.transcript().memory_snapshot();

        app.submit_search(TRANSCRIPT_WIN, SearchDirection::Forward, QUERY.to_string());
        app.render_silent();
        let revealed = app.tui.conversation.transcript().memory_snapshot();
        assert!(revealed.window_loads > before_reveal.window_loads);
        assert!(
            revealed.window_loads - before_reveal.window_loads <= 1,
            "revealing an evicted match reads more than its window: before={before_reveal:?}, after={revealed:?}"
        );
        assert!(app
            .tui
            .conversation
            .transcript()
            .history()
            .window()
            .iter()
            .filter_map(|id| app.tui.conversation.transcript().history().block(*id))
            .filter_map(smelt_transcript::transcript_model::Block::raw_text)
            .any(|text| text.contains(QUERY)));
    }
}
