//! The history of an open session. Items the store holds durably can leave
//! memory; reads then take them from the store and the rest from memory.

use crate::{ContextCheckpoint, SessionStoreAddress};
use protocol::{history_item_message_count, HistoryItem};
use std::ops::Range;

struct HistoryReader(smelt_store::SessionReader);

impl HistoryReader {
    fn read_history_items_range(
        &self,
        range: Range<usize>,
    ) -> smelt_store::Result<Vec<HistoryItem>> {
        self.0.history_range(range.start as u64, range.end as u64)
    }

    fn read_history_items_tail(
        &self,
        end: usize,
        max_items: usize,
        max_bytes: Option<usize>,
    ) -> smelt_store::Result<Vec<HistoryItem>> {
        self.0.history_tail(end, max_items, max_bytes)
    }

    fn history_note_projection_at(
        &self,
        index: usize,
    ) -> smelt_store::Result<Option<protocol::HistoryNoteProjection>> {
        Ok(self
            .read_history_items_range(index..index.saturating_add(1))?
            .into_iter()
            .next()
            .and_then(|item| {
                item.as_note().map(|note| protocol::HistoryNoteProjection {
                    kind: note.kind(),
                    mode: note.mode().map(str::to_owned),
                })
            }))
    }

    fn history_last_context_note_index_before(
        &self,
        end: usize,
        name: &str,
    ) -> smelt_store::Result<Option<usize>> {
        let _perf = smelt_perf::perf::begin("session:history_semantic:context_note");
        Ok(self
            .0
            .history_last_context_note_index_before(end as u64, name)?
            .map(|index| index as usize))
    }

    fn history_any_transcript_visible_before(&self, end: usize) -> smelt_store::Result<bool> {
        self.0.history_any_transcript_visible_before(end as u64)
    }

    fn history_chain_before(&self, end: usize) -> smelt_store::Result<protocol::HistoryChain> {
        self.0.history_chain_before(end as u64)
    }
}

/// A lightweight navigation row, maintained when history changes.
#[derive(Clone, Debug)]
pub struct HistoryUserTurn {
    pub history_idx: usize,
    pub label: String,
    ordinal: usize,
}

pub const REWIND_LABEL_BYTES: usize = 512;

pub fn rewind_label(item: &HistoryItem) -> Option<String> {
    let HistoryItem::User {
        content, display, ..
    } = item
    else {
        return None;
    };
    if !matches!(
        protocol::classify_user_history_content(content),
        protocol::UserHistoryContent::Plain
    ) {
        return None;
    }
    let text = display
        .as_deref()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| content.text_content());
    let first_line = smelt_text::slice(&text, 0..REWIND_LABEL_BYTES)
        .lines()
        .next()
        .unwrap_or("");
    let images = content.image_labels();
    let label = if images.is_empty() || text.contains('\n') {
        first_line.to_owned()
    } else if first_line.is_empty() {
        images.join(" ")
    } else {
        format!("{first_line} {}", images.join(" "))
    };
    Some(smelt_text::slice(&label, 0..REWIND_LABEL_BYTES).to_owned())
}

/// Mode preparation separates lookup in memory from the indexed stored reads it needs.
#[derive(Clone, Debug)]
pub enum EffectiveModePlan {
    Ready(String),
    Stored {
        before: usize,
        base_range: Range<usize>,
        fallback: String,
    },
}

impl EffectiveModePlan {
    pub fn resolve(self, reader: &smelt_store::SessionReader) -> Result<String, String> {
        match self {
            Self::Ready(mode) => Ok(mode),
            Self::Stored {
                before,
                base_range,
                fallback,
            } => {
                if before > 0 {
                    if let Some(mode) = reader
                        .history_mode_before(before as u64)
                        .map_err(|error| format!("read session history mode: {error}"))?
                    {
                        return Ok(mode);
                    }
                }
                if !base_range.is_empty() {
                    if let Some(mode) = reader
                        .history_base_mode_range(base_range.start as u64..base_range.end as u64)
                        .map_err(|error| format!("read session history base mode: {error}"))?
                    {
                        return Ok(mode);
                    }
                }
                Ok(fallback)
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HistoryNavigation {
    stored_user_count: usize,
    users: std::collections::BTreeMap<usize, HistoryUserTurn>,
    extra_message_totals: std::collections::BTreeMap<usize, usize>,
    modes: std::collections::BTreeMap<usize, String>,
    base_modes: std::collections::BTreeMap<usize, String>,
    /// Every compaction note, including those only in the store.
    compactions: std::collections::BTreeSet<usize>,
}

impl HistoryNavigation {
    pub fn from_history(history: &[HistoryItem]) -> Self {
        let mut index = Self::default();
        for (coordinate, item) in history.iter().enumerate() {
            index.append(coordinate, item);
        }
        index
    }

    pub fn user_turn_count(&self) -> usize {
        self.stored_user_count + self.users.len()
    }

    /// How often an agent that manages its own context compacted it.
    pub fn compaction_count(&self) -> usize {
        self.compactions.len()
    }

    /// Exact count for a boundary covered by this navigation index.
    pub fn user_turn_count_before(&self, end: usize) -> usize {
        self.users
            .range(..end)
            .next_back()
            .map_or(self.stored_user_count, |(_, turn)| turn.ordinal)
    }

    /// Exact provider-message count for a navigation index covering materialized history.
    pub fn materialized_message_count(&self, history_len: usize) -> usize {
        history_len.saturating_add(
            self.extra_message_totals
                .last_key_value()
                .map_or(0, |(_, count)| *count),
        )
    }

    pub fn append(&mut self, coordinate: usize, item: &HistoryItem) {
        let extra_messages = history_item_message_count(item).saturating_sub(1);
        if extra_messages > 0 {
            let total = self
                .extra_message_totals
                .last_key_value()
                .map_or(0, |(_, count)| *count);
            self.extra_message_totals
                .insert(coordinate, total.saturating_add(extra_messages));
        }
        if let Some(label) = rewind_label(item) {
            debug_assert!(self
                .users
                .last_key_value()
                .is_none_or(|(last, _)| *last < coordinate));
            let ordinal = self.user_turn_count() + 1;
            self.users.insert(
                coordinate,
                HistoryUserTurn {
                    history_idx: coordinate,
                    label,
                    ordinal,
                },
            );
        }
        if let Some(note) = item.as_note() {
            if note.kind() == protocol::HistoryNoteKind::Compaction {
                self.compactions.insert(coordinate);
            }
            if let Some(mode) = note.mode() {
                self.modes.insert(coordinate, mode.to_owned());
            }
            if let Some(mode) = note.base_mode() {
                self.base_modes.insert(coordinate, mode.to_owned());
            }
        }
    }

    pub fn truncate(&mut self, end: usize) {
        self.users.split_off(&end);
        self.extra_message_totals.split_off(&end);
        self.modes.split_off(&end);
        self.base_modes.split_off(&end);
        self.compactions.split_off(&end);
    }

    fn compact(&mut self, start: usize) {
        self.stored_user_count = self.user_turn_count_before(start);
        self.users = self.users.split_off(&start);
        self.extra_message_totals = self.extra_message_totals.split_off(&start);
        self.modes = self.modes.split_off(&start);
        self.base_modes = self.base_modes.split_off(&start);
    }

    pub fn user_turns_before(
        &self,
        before: usize,
        limit: usize,
    ) -> impl Iterator<Item = &HistoryUserTurn> {
        self.users
            .range(..before)
            .rev()
            .map(|(_, turn)| turn)
            .take(limit)
            .inspect(|_| smelt_perf::perf::record_value("session:navigation:user_rows", 1))
    }

    pub fn effective_mode_plan(
        &self,
        end: usize,
        stored_end: usize,
        fallback: &str,
    ) -> EffectiveModePlan {
        if let Some((_, mode)) = self.modes.range(..end).next_back() {
            return EffectiveModePlan::Ready(mode.clone());
        }
        let fallback = self
            .base_modes
            .range(end..)
            .next()
            .map_or(fallback, |(_, mode)| mode)
            .to_owned();
        let before = end.min(stored_end);
        let base_range = end.min(stored_end)..stored_end;
        if before == 0 && base_range.is_empty() {
            EffectiveModePlan::Ready(fallback)
        } else {
            EffectiveModePlan::Stored {
                before,
                base_range,
                fallback,
            }
        }
    }
}

/// The history of an open session: a prefix only the store holds, then the
/// items in memory. Model context and navigation read stored ranges without
/// loading the prefix.
#[derive(Clone, Debug, Default)]
pub struct SessionHistory {
    /// Where the session is saved, if it is.
    store: Option<SessionStoreAddress>,
    /// History index of `items[0]`. Earlier items are only in the store.
    start: usize,
    items: Vec<HistoryItem>,
    navigation: HistoryNavigation,
}

impl SessionHistory {
    /// A history held in memory whole, until `store` holds its items durably.
    pub fn new(items: Vec<HistoryItem>, store: Option<SessionStoreAddress>) -> Self {
        Self {
            store,
            start: 0,
            navigation: HistoryNavigation::from_history(&items),
            items,
        }
    }

    /// The first `len` items, holding `user_turn_count` user turns and
    /// compaction notes at `compactions`, that `store` holds durably.
    pub fn stored(
        store: SessionStoreAddress,
        len: usize,
        user_turn_count: usize,
        compactions: impl IntoIterator<Item = usize>,
    ) -> Self {
        Self {
            store: Some(store),
            start: len,
            items: Vec::new(),
            navigation: HistoryNavigation {
                stored_user_count: user_turn_count,
                compactions: compactions.into_iter().collect(),
                ..Default::default()
            },
        }
    }

    pub fn store(&self) -> Option<&SessionStoreAddress> {
        self.store.as_ref()
    }

    /// The history index of the first item in memory.
    pub fn start(&self) -> usize {
        self.start
    }

    /// The items in memory.
    pub fn items(&self) -> &[HistoryItem] {
        &self.items
    }

    /// The item at `index`, if it is in memory.
    pub fn item(&self, index: usize) -> Option<&HistoryItem> {
        self.items.get(index.checked_sub(self.start)?)
    }

    pub fn len(&self) -> usize {
        self.start + self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many provider messages the history makes, while all of it is in
    /// memory.
    pub fn message_count(&self) -> Option<usize> {
        (self.start == 0).then(|| self.navigation.materialized_message_count(self.len()))
    }

    pub fn push(&mut self, item: HistoryItem) -> usize {
        let index = self.len();
        self.navigation.append(index, &item);
        self.items.push(item);
        index
    }

    pub fn navigation(&self) -> &HistoryNavigation {
        &self.navigation
    }

    /// A count covered by the navigation in memory needs no storage preparation.
    pub fn local_user_turn_count_before(&self, end: usize) -> Option<usize> {
        if end == 0 {
            return Some(0);
        }
        (end >= self.start).then(|| self.navigation.user_turn_count_before(end.min(self.len())))
    }

    /// Explicit synchronous mutations use a bounded stored lookup when the prefix is cold.
    pub fn user_turn_count_before(&self, end: usize) -> Result<usize, String> {
        if let Some(count) = self.local_user_turn_count_before(end) {
            return Ok(count);
        }
        let count = self
            .open_store()?
            .0
            .history_user_turn_count_before(end as u64)
            .map_err(|error| format!("read session user count: {error}"))?;
        usize::try_from(count).map_err(|_| "session user count exceeds platform limits".into())
    }

    /// Keeps the first `len` items. Truncating the stored prefix needs its
    /// `user_turn_count`, read beforehand.
    pub fn truncate(&mut self, len: usize, user_turn_count: Option<usize>) {
        let len = len.min(self.len());
        let count = self
            .local_user_turn_count_before(len)
            .or(user_turn_count)
            .expect("stored truncation requires a prepared user count");
        self.navigation.truncate(len);
        if len >= self.start {
            self.items.truncate(len - self.start);
        } else {
            self.navigation.stored_user_count = count;
            self.start = len;
            self.items.clear();
        }
        debug_assert_eq!(self.navigation.user_turn_count(), count);
    }

    /// The store holds the items before `index` durably: drops them from
    /// memory. A history without a store keeps them.
    pub(crate) fn release_before(&mut self, index: usize) {
        let index = index.min(self.len());
        if self.store.is_none() || index <= self.start {
            return;
        }
        self.navigation.compact(index);
        self.items.drain(..index - self.start);
        self.start = index;
    }

    pub fn range(&self, range: Range<usize>) -> Result<Vec<HistoryItem>, String> {
        self.range_read(range).read()
    }

    /// Captures `range(range)`, to finish where storage reads may block.
    pub fn range_read(&self, range: Range<usize>) -> HistoryRead {
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let stored_end = end.min(self.start);
        let loaded_from = start.max(self.start);
        let loaded = if loaded_from < end {
            self.items[loaded_from - self.start..end - self.start].to_vec()
        } else {
            Vec::new()
        };
        HistoryRead {
            stored: (start < stored_end).then(|| {
                (
                    self.stored_prefix().clone(),
                    StoredHistory::Range(start..stored_end),
                )
            }),
            loaded,
        }
    }

    /// Captures the newest `max_items` items within `max_bytes`, to finish where storage
    /// reads may block.
    pub fn tail_read(
        &self,
        max_items: usize,
        max_bytes: Option<usize>,
    ) -> Result<HistoryRead, String> {
        self.tail_before(self.len(), max_items, max_bytes)
    }

    pub(crate) fn tail_before(
        &self,
        end: usize,
        max_items: usize,
        max_bytes: Option<usize>,
    ) -> Result<HistoryRead, String> {
        let mut read = HistoryRead::loaded(Vec::new());
        if max_items == 0 {
            return Ok(read);
        }
        let end = end.min(self.len());
        let items = &self.items[..end.saturating_sub(self.start)];
        let loaded = select_history_tail(items, max_items, max_bytes)?;
        read.loaded = items[loaded.start..].to_vec();
        if !loaded.budget.limit_reached() && read.loaded.len() < max_items && self.start > 0 {
            read.stored = Some((
                self.stored_prefix().clone(),
                StoredHistory::Tail {
                    end: end.min(self.start),
                    max_items: max_items - read.loaded.len(),
                    max_bytes: loaded.budget.remaining_bytes(),
                },
            ));
        }
        Ok(read)
    }

    pub fn plan_history_append(
        &self,
        append: &protocol::HistoryAppend,
    ) -> Result<protocol::HistoryAppendPlan, String> {
        protocol::plan_history_append(self, append)
    }

    fn last_note_projection(&self) -> Result<Option<protocol::HistoryNoteProjection>, String> {
        if let Some(item) = self.items.last() {
            return Ok(item.as_note().map(|note| protocol::HistoryNoteProjection {
                kind: note.kind(),
                mode: note.mode().map(str::to_string),
            }));
        }
        if self.start == 0 {
            return Ok(None);
        }
        self.open_store()?
            .history_note_projection_at(self.start - 1)
            .map_err(|err| format!("read final session history note: {err}"))
    }

    fn last_context_note_index(&self, name: &str) -> Result<Option<usize>, String> {
        if let Some(index) = self.items.iter().rposition(|item| {
            item.as_note().and_then(protocol::HistoryNote::context_name) == Some(name)
        }) {
            return Ok(Some(self.start.saturating_add(index)));
        }
        if self.start == 0 {
            return Ok(None);
        }
        self.open_store()?
            .history_last_context_note_index_before(self.start, name)
            .map_err(|err| format!("find session context note: {err}"))
    }

    fn history_item_matches(&self, index: usize, item: &HistoryItem) -> Result<bool, String> {
        if index >= self.start {
            return Ok(self.items.get(index - self.start) == Some(item));
        }
        Ok(self.range(index..index.saturating_add(1))?.first() == Some(item))
    }

    pub fn any_transcript_visible_before(&self, end: usize) -> Result<bool, String> {
        let end = end.min(self.len());
        let loaded_end = end.saturating_sub(self.start);
        if self.items[..loaded_end]
            .iter()
            .any(HistoryItem::is_transcript_visible)
        {
            return Ok(true);
        }
        let stored_end = end.min(self.start);
        if stored_end == 0 {
            return Ok(false);
        }
        self.open_store()?
            .history_any_transcript_visible_before(stored_end)
            .map_err(|err| format!("read session history visibility: {err}"))
    }

    pub fn effective_mode_plan(&self, hist_idx: usize, fallback: &str) -> EffectiveModePlan {
        self.navigation
            .effective_mode_plan(hist_idx.min(self.len()), self.start, fallback)
    }

    pub fn effective_mode_at(&self, hist_idx: usize, fallback: &str) -> Result<String, String> {
        match self.effective_mode_plan(hist_idx, fallback) {
            EffectiveModePlan::Ready(mode) => Ok(mode),
            plan => self
                .open_store()?
                .0
                .read_snapshot(|reader| Ok(plan.resolve(reader)))
                .map_err(|error| format!("read session mode snapshot: {error}"))?,
        }
    }

    /// The history index where the model context starts.
    pub fn model_context_start(&self, checkpoint: Option<&ContextCheckpoint>) -> usize {
        checkpoint
            .map_or(0, |checkpoint| checkpoint.first_live_index)
            .min(self.len())
    }

    /// Captures provider history without reading the durable prefix on the caller.
    pub fn model_history_read(&self, checkpoint: Option<&ContextCheckpoint>) -> ModelHistoryRead {
        ModelHistoryRead {
            stored: (self.start > 0).then(|| self.stored_prefix().clone()),
            loaded_from: self.start,
            loaded: self.items.clone(),
            start: self.model_context_start(checkpoint),
            summary: checkpoint.map(|checkpoint| checkpoint.summary.clone()),
        }
    }

    pub fn model_history_source(
        &self,
        checkpoint: Option<&ContextCheckpoint>,
    ) -> Result<protocol::ModelHistorySource, String> {
        self.model_history_read(checkpoint).read()
    }

    pub fn first_live_history_index_for_model_message(
        &self,
        checkpoint: Option<&ContextCheckpoint>,
        first_live_message_index: usize,
    ) -> Result<Option<usize>, String> {
        if first_live_message_index == 0 {
            return Ok(None);
        }

        let mut message_index = 0usize;
        let first_history_index = if let Some(checkpoint) = checkpoint {
            message_index = 1;
            checkpoint.first_live_index
        } else {
            0
        };

        const SCAN_CHUNK_ITEMS: usize = 128;
        let mut history_index = first_history_index;
        while history_index < self.len() {
            let chunk_end = history_index
                .saturating_add(SCAN_CHUNK_ITEMS)
                .min(self.len());
            let rows = self.range(history_index..chunk_end)?;
            for item in &rows {
                if first_live_message_index == message_index {
                    return Ok(Some(history_index));
                }
                let next_message_index =
                    message_index.saturating_add(history_item_message_count(item));
                if first_live_message_index < next_message_index {
                    return Ok(None);
                }
                message_index = next_message_index;
                history_index = history_index.saturating_add(1);
            }
            if rows.is_empty() {
                break;
            }
        }

        Ok((first_live_message_index == message_index).then_some(self.len()))
    }

    fn open_store(&self) -> Result<HistoryReader, String> {
        open_store(self.stored_prefix())
    }

    /// The store that holds the items before `start`.
    fn stored_prefix(&self) -> &SessionStoreAddress {
        self.store
            .as_ref()
            .expect("a history without a store is in memory")
    }
}

fn open_store(store: &SessionStoreAddress) -> Result<HistoryReader, String> {
    let _perf = smelt_perf::perf::begin("session:history:open_store");
    store
        .reader()
        .map(HistoryReader)
        .map_err(|error| format!("open session: {error}"))
}

/// A read captured from a session's history. Rows still in memory are
/// copied, so the rest can be read from storage on any thread.
pub struct HistoryRead {
    /// The part that precedes the rows in memory.
    stored: Option<(SessionStoreAddress, StoredHistory)>,
    loaded: Vec<HistoryItem>,
}

enum StoredHistory {
    Range(Range<usize>),
    Tail {
        end: usize,
        max_items: usize,
        max_bytes: Option<usize>,
    },
}

impl HistoryRead {
    pub fn loaded(items: Vec<HistoryItem>) -> Self {
        Self {
            stored: None,
            loaded: items,
        }
    }

    pub fn needs_storage(&self) -> bool {
        self.stored.is_some()
    }

    pub fn read(self) -> Result<Vec<HistoryItem>, String> {
        let Some((stored, part)) = self.stored else {
            return Ok(self.loaded);
        };
        let db = open_store(&stored)?;
        let mut items = match part {
            StoredHistory::Range(range) => {
                let items = db
                    .read_history_items_range(range.clone())
                    .map_err(|err| format!("read session history range: {err}"))?;
                if items.len() != range.len() {
                    return Err(format!(
                        "read session history range {}..{}: expected {} items, found {}",
                        range.start,
                        range.end,
                        range.len(),
                        items.len()
                    ));
                }
                items
            }
            StoredHistory::Tail {
                end,
                max_items,
                max_bytes,
            } => db
                .read_history_items_tail(end, max_items, max_bytes)
                .map_err(|err| format!("read session history tail: {err}"))?,
        };
        items.extend(self.loaded);
        Ok(items)
    }
}

/// How a backend receives a turn's history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnHistoryForm {
    Items,
    /// For backends that keep their own conversation.
    Identity,
}

/// A turn's model history, captured from a session's history. Rows still in memory
/// are copied, so stored rows and their chain can be read on any thread.
pub struct ModelHistoryRead {
    /// Holds rows `[0, loaded_from)`, which are not in memory.
    stored: Option<SessionStoreAddress>,
    loaded_from: usize,
    /// Rows `[loaded_from, len)`.
    loaded: Vec<HistoryItem>,
    /// The history index where the model context starts.
    start: usize,
    /// The compaction summary that stands in for rows `[0, start)`.
    summary: Option<std::sync::Arc<str>>,
}

impl ModelHistoryRead {
    fn len(&self) -> usize {
        self.loaded_from + self.loaded.len()
    }

    pub fn needs_storage(&self, form: TurnHistoryForm) -> bool {
        self.stored.is_some()
            && (form == TurnHistoryForm::Identity || self.start < self.loaded_from)
    }

    /// Keeps the history `[0, len)`.
    fn truncate(&mut self, len: usize) {
        if len < self.loaded_from {
            self.loaded.clear();
            self.loaded_from = len;
            if len == 0 {
                self.stored = None;
            }
        } else {
            self.loaded.truncate(len - self.loaded_from);
        }
        self.start = self.start.min(len);
    }

    pub fn read_turn(self, form: TurnHistoryForm) -> Result<protocol::TurnHistory, String> {
        Ok(match form {
            TurnHistoryForm::Items => protocol::TurnHistory::Items(self.read()?),
            TurnHistoryForm::Identity => protocol::TurnHistory::Identity(self.identity()?),
        })
    }

    pub fn read(self) -> Result<protocol::ModelHistorySource, String> {
        let prefix_len = usize::from(self.summary.is_some());
        let mut items = Vec::new();
        if let Some(summary) = &self.summary {
            items.push(summary_item(summary));
        }
        let canonical = HistoryRead {
            stored: self
                .stored
                .filter(|_| self.start < self.loaded_from)
                .map(|stored| (stored, StoredHistory::Range(self.start..self.loaded_from))),
            loaded: self
                .loaded
                .into_iter()
                .skip(self.start.saturating_sub(self.loaded_from))
                .collect(),
        };
        items.extend(canonical.read()?);
        Ok(protocol::ModelHistorySource::projected_items(
            items,
            protocol::ModelHistoryCoordinates::projected(prefix_len, self.start),
        ))
    }

    /// The identity of the model history. Its chain comes from the store and
    /// the rows in memory, so no stored row is read.
    pub fn identity(&self) -> Result<protocol::HistoryIdentity, String> {
        let stored = match &self.stored {
            Some(stored) => open_store(stored)?
                .history_chain_before(self.loaded_from)
                .map_err(|err| format!("read session history chain: {err}"))?,
            None => protocol::HistoryChain::default(),
        };
        Ok(protocol::HistoryIdentity {
            len: self.len(),
            chain: self
                .loaded
                .iter()
                .fold(stored, protocol::HistoryChain::extend),
            checkpoint: self
                .summary
                .as_ref()
                .map(|summary| protocol::CheckpointIdentity {
                    start: self.start,
                    summary: protocol::HistoryChain::of([&summary_item(summary)]),
                }),
        })
    }

    /// The model history `identity` names, or an error once the history no
    /// longer starts with it.
    pub fn read_matching(
        mut self,
        identity: &protocol::HistoryIdentity,
    ) -> Result<protocol::ModelHistorySource, String> {
        if identity.len > self.len() {
            return Err("the session history no longer holds the turn's history".into());
        }
        self.truncate(identity.len);
        if self.identity()?.key() != identity.key() {
            return Err("the session history changed since the turn started".into());
        }
        self.read()
    }
}

fn summary_item(summary: &str) -> HistoryItem {
    HistoryItem::user(protocol::compaction_summary_content(summary))
}

impl protocol::HistoryAppendView for SessionHistory {
    type Error = String;

    fn history_len(&self) -> usize {
        self.len()
    }

    fn last_note_projection(&self) -> Result<Option<protocol::HistoryNoteProjection>, Self::Error> {
        SessionHistory::last_note_projection(self)
    }

    fn last_context_note_index(&self, name: &str) -> Result<Option<usize>, Self::Error> {
        SessionHistory::last_context_note_index(self, name)
    }

    fn history_item_matches(&self, index: usize, item: &HistoryItem) -> Result<bool, Self::Error> {
        SessionHistory::history_item_matches(self, index, item)
    }

    fn effective_mode_at(&self, index: usize, fallback: &str) -> Result<String, Self::Error> {
        SessionHistory::effective_mode_at(self, index, fallback)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HistoryTailSelection {
    start: usize,
    budget: protocol::HistoryTailBudget,
}

fn select_history_tail(
    items: &[HistoryItem],
    max_items: usize,
    max_bytes: Option<usize>,
) -> Result<HistoryTailSelection, String> {
    let mut start = items.len();
    let mut budget = protocol::HistoryTailBudget::new(max_items, max_bytes);
    for (index, item) in items.iter().enumerate().rev() {
        if !budget
            .try_prepend(item)
            .map_err(|err| format!("serialize session history item: {err}"))?
        {
            break;
        }
        start = index;
    }
    Ok(HistoryTailSelection { start, budget })
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::HistoryAppendPlan;

    const SESSION_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn navigation_counts_follow_message_projection_and_suffix_replacement() {
        let tool_step = HistoryItem::Assistant(protocol::AssistantStep {
            content: None,
            reasoning: None,
            reasoning_blocks: Vec::new(),
            invocations: (0..3)
                .map(|index| protocol::ToolInvocation {
                    call_id: index.to_string(),
                    name: "test".into(),
                    arguments: "{}".into(),
                    result: protocol::ToolOutcome::new("result".into(), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                })
                .collect(),
        });
        let history = [
            HistoryItem::System {
                content: protocol::Content::text("system"),
            },
            HistoryItem::user(protocol::Content::text("user")),
            tool_step.clone(),
            HistoryItem::Note(protocol::HistoryNote::context("context")),
            HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(protocol::Content::text("answer")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(protocol::compaction_summary_content("summary")),
            HistoryItem::user(protocol::Content::text("follow-up")),
        ];
        let mut navigation = HistoryNavigation::default();
        for (index, item) in history.iter().enumerate() {
            navigation.append(index, item);
            assert_eq!(
                navigation.materialized_message_count(index + 1),
                protocol::history_to_messages(&history[..=index]).len()
            );
            assert_eq!(
                navigation.user_turn_count(),
                history[..=index].iter().filter_map(rewind_label).count()
            );
        }
        for end in 0..=history.len() {
            let mut retained = navigation.clone();
            retained.truncate(end);
            assert_eq!(
                retained.materialized_message_count(end),
                protocol::history_to_messages(&history[..end]).len()
            );
            assert_eq!(
                retained.user_turn_count(),
                history[..end].iter().filter_map(rewind_label).count()
            );
        }
        navigation.truncate(2);
        navigation.append(2, &tool_step);
        assert_eq!(navigation.materialized_message_count(3), 6);
        navigation.truncate(2);
        navigation.append(2, &history[4]);
        assert_eq!(navigation.materialized_message_count(3), 3);
    }

    fn seed_store(
        root: &std::path::Path,
        id: &str,
        mode: Option<&str>,
        history: Vec<HistoryItem>,
    ) -> SessionStoreAddress {
        let store = smelt_store::Store::new(root);
        store
            .writer(id)
            .and_then(|mut writer| {
                writer.commit(
                    &smelt_store::SessionIdentity {
                        id: id.into(),
                        created_at: 1,
                        parent_id: None,
                        started_by: None,
                    },
                    &smelt_store::SessionCommit {
                        metadata: smelt_store::SessionMetadata {
                            mode: mode.map(str::to_owned),
                            updated_at: 2,
                            ..Default::default()
                        },
                        history: Some(smelt_store::HistorySuffix {
                            start: 0,
                            items: history,
                        }),
                        ..Default::default()
                    },
                )
            })
            .expect("seed session store");
        SessionStoreAddress::new(store, id.into())
    }

    fn apply_planned_append(
        history: &mut Vec<HistoryItem>,
        append: &protocol::HistoryAppend,
        plan: HistoryAppendPlan,
    ) -> protocol::HistoryAppendResult {
        match plan {
            HistoryAppendPlan::Unchanged => {}
            HistoryAppendPlan::Push => history.push(append.item.clone()),
            HistoryAppendPlan::ReplaceLast => {
                *history
                    .last_mut()
                    .expect("replace-last plan requires history") = append.item.clone();
            }
            HistoryAppendPlan::RemoveLast => {
                history.pop().expect("remove-last plan requires history");
            }
        }
        plan.result()
    }

    #[test]
    fn conversation_pages_cross_the_store_boundary_and_skip_oversized_items() {
        use crate::conversation::{Query, View};
        let dir = tempfile::tempdir().unwrap();
        let history = ["first".to_owned(), "界".repeat(1024), "third".to_owned()]
            .into_iter()
            .map(|text| HistoryItem::user(protocol::Content::text(text)))
            .collect();
        let address = seed_store(dir.path(), SESSION_ID, None, history);
        let reader = address.reader().unwrap();
        let query = |before| Query {
            view: View::Display,
            limit: 1,
            max_bytes: 512,
            before,
        };
        let newest = query(None).saved(&reader).unwrap();
        assert_eq!(newest.rows[0].text, "third");
        let skipped = query(newest.before).saved(&reader).unwrap();
        assert!(skipped.skipped && skipped.rows.is_empty());
        let oldest = query(skipped.before).saved(&reader).unwrap();
        assert_eq!(oldest.rows[0].text, "first");
        assert!(oldest.before.is_none());
        let mut history = SessionHistory::stored(address, 3, 3, []);
        history.push(HistoryItem::user_command(
            protocol::Content::text("expanded"),
            "fourth",
        ));
        let mut doc = crate::SessionDocument::new(
            crate::Session::new(1, dir.path().to_owned()),
            crate::NoRecords::default(),
            None,
        );
        doc.set_history_for_test(history);
        let live = |query: Query| query.live(&doc).unwrap().finish();
        let page = live(query(None)).unwrap();
        assert_eq!(page.rows[0].text, "fourth");
        let content = Query {
            view: View::Content,
            ..query(None)
        };
        assert_eq!(live(content).unwrap().rows[0].text, "expanded");
        // The store does not hold the newest item yet, so only the owner can
        // continue from it. Either can continue from an item both hold.
        assert!(query(page.before.clone()).saved(&reader).is_err());
        let previous = live(query(page.before)).unwrap();
        assert_eq!(previous.rows[0].text, "third");
        assert!(
            query(previous.before.clone())
                .saved(&reader)
                .unwrap()
                .skipped
        );
        let skipped = live(query(previous.before.clone())).unwrap();
        assert!(skipped.skipped);
        assert_eq!(live(query(skipped.before)).unwrap().rows[0].text, "first");

        // Growing keeps a cursor valid, even during a read. Rewriting what it
        // names does not.
        let pending = query(previous.before.clone()).live(&doc).unwrap();
        doc.record_change();
        assert!(pending.finish().is_ok());
        let mut rewritten = SessionHistory::new(Vec::new(), None);
        for text in ["first", "second", "other", "fourth"] {
            rewritten.push(HistoryItem::user(protocol::Content::text(text)));
        }
        doc.set_history_for_test(rewritten);
        let stale = query(previous.before).live(&doc).unwrap().finish();
        assert!(stale.is_err());
    }

    #[test]
    fn stored_history_reads_the_store_and_the_items_in_memory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let persisted = vec![
            HistoryItem::user(protocol::Content::text("one")),
            HistoryItem::user(protocol::Content::text("two")),
        ];
        let address = seed_store(dir.path(), SESSION_ID, None, persisted);

        let mut open = SessionHistory::stored(address, 2, 2, []);
        assert_eq!(open.navigation().user_turn_count(), 2);
        assert_eq!(open.local_user_turn_count_before(1), None);
        assert_eq!(open.user_turn_count_before(1).unwrap(), 1);
        open.push(HistoryItem::user(protocol::Content::text("three")));
        assert_eq!(open.navigation().user_turn_count(), 3);

        let rows = open.range(1..3).expect("range");
        assert_eq!(rows.len(), 2);
        assert_eq!(open.len(), 3);
        assert_eq!(
            open.tail_read(2, None).unwrap().read().unwrap(),
            vec![
                HistoryItem::user(protocol::Content::text("two")),
                HistoryItem::user(protocol::Content::text("three")),
            ]
        );
        let newest = HistoryItem::user(protocol::Content::text("three"));
        let newest_bytes = serde_json::to_vec(&newest).unwrap().len();
        assert_eq!(
            open.tail_read(3, Some(newest_bytes))
                .unwrap()
                .read()
                .unwrap(),
            vec![newest]
        );
        assert!(open
            .tail_read(3, Some(newest_bytes.saturating_sub(1)))
            .unwrap()
            .read()
            .unwrap()
            .is_empty());
        let checkpoint = ContextCheckpoint {
            summary: "summary".into(),
            first_live_index: 2,
            ..Default::default()
        };
        let source = open.model_history_source(Some(&checkpoint)).unwrap();
        assert_eq!(source.coordinates.canonical_start(), 2);
        assert_eq!(source.coordinates.model_prefix_len(), 1);
        assert_eq!(source.items.len(), 2);
        assert_eq!(open.start(), 2);

        // Context before the memory window is read from the store, and stays
        // there until loaded.
        let source = open.model_history_source(None).unwrap();
        assert_eq!(source.items, open.range(0..3).unwrap());
        assert_eq!(open.start(), 2);
        assert_eq!(open.model_history_source(None).unwrap().items, source.items);
        assert_eq!(
            open.start(),
            2,
            "reading context does not retain the archive"
        );
        assert_eq!(open.local_user_turn_count_before(1), None);
        assert_eq!(open.user_turn_count_before(1).unwrap(), 1);
        assert_eq!(open.navigation().user_turn_count(), 3);

        open.release_before(2);
        assert_eq!(open.items().len(), 1);
        assert_eq!(open.navigation().user_turn_count(), 3);
        open.push(HistoryItem::user(protocol::compaction_summary_content(
            "summary",
        )));
        open.push(HistoryItem::user(protocol::Content::text("four")));
        assert_eq!(open.navigation().user_turn_count(), 4);
        assert_eq!(open.local_user_turn_count_before(4), Some(3));
        open.release_before(4);
        assert_eq!(open.items().len(), 1);
        assert_eq!(open.navigation().user_turn_count(), 4);
        open.truncate(4, None);
        assert_eq!(open.navigation().user_turn_count(), 3);
        open.push(HistoryItem::user(protocol::Content::text("replacement")));
        assert_eq!(open.navigation().user_turn_count(), 4);
        open.truncate(1, Some(1));
        assert_eq!(open.navigation().user_turn_count(), 1);
        open.push(HistoryItem::user(protocol::Content::text("new branch")));
        assert_eq!(open.navigation().user_turn_count(), 2);
        open.release_before(2);
        open.release_before(2);
        assert_eq!(open.navigation().user_turn_count(), 2);
        open.truncate(0, None);
        assert_eq!(open.navigation().user_turn_count(), 0);
    }

    #[test]
    fn stored_history_uses_indexed_mode_and_visibility() {
        let dir = tempfile::tempdir().expect("tempdir");
        let history = vec![
            HistoryItem::user(protocol::Content::text("hello")),
            HistoryItem::Note(protocol::HistoryNote::mode_change_for_transition(
                "read", "plan", "switch",
            )),
            HistoryItem::user(protocol::Content::text("after mode")),
        ];
        let address = seed_store(dir.path(), SESSION_ID, Some("read"), history);
        let open = SessionHistory::stored(address, 3, 2, []);

        assert!(open.any_transcript_visible_before(2).unwrap());
        assert!(open.any_transcript_visible_before(3).unwrap());
        assert!(open.any_transcript_visible_before(usize::MAX).unwrap());
        assert!(!open.any_transcript_visible_before(0).unwrap());
        assert_eq!(open.effective_mode_at(3, "read").unwrap(), "plan");
        assert_eq!(open.effective_mode_at(0, "read").unwrap(), "read");
    }

    #[test]
    fn store_backed_history_append_plans_exact_semantic_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut history = vec![HistoryItem::note(protocol::HistoryNote::context(
            "old context",
        ))];
        history.extend(
            (0..130).map(|index| HistoryItem::user(protocol::Content::text(index.to_string()))),
        );
        let address = seed_store(dir.path(), SESSION_ID, Some("read"), history.clone());
        let mut open = SessionHistory::stored(address, history.len(), 130, []);

        let duplicate_context = protocol::HistoryAppend::set_context(
            HistoryItem::note(protocol::HistoryNote::context("old context")),
            protocol::DEFAULT_CONTEXT_NOTE_NAME,
        );
        assert_eq!(
            open.plan_history_append(&duplicate_context).unwrap(),
            HistoryAppendPlan::Unchanged
        );

        let context = protocol::HistoryAppend::set_context(
            HistoryItem::note(protocol::HistoryNote::context("new context")),
            protocol::DEFAULT_CONTEXT_NOTE_NAME,
        );
        let context_plan = open.plan_history_append(&context).unwrap();
        assert_eq!(context_plan, HistoryAppendPlan::Push);
        let mut canonical = history.clone();
        let canonical_result = protocol::apply_history_append(&mut canonical, &context);
        let mut planned = history.clone();
        let planned_result = apply_planned_append(&mut planned, &context, context_plan);
        assert_eq!(planned_result, canonical_result);
        assert_eq!(planned, canonical);

        let plan = protocol::HistoryAppend::mode_change(
            HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                "read",
                "plan",
                "plan mode",
            )),
            protocol::AgentMode::read(),
        );
        let mode_plan = open.plan_history_append(&plan).unwrap();
        assert_eq!(mode_plan, HistoryAppendPlan::Push);
        let mut canonical = history.clone();
        let canonical_result = protocol::apply_history_append(&mut canonical, &plan);
        let mut planned = history.clone();
        let planned_result = apply_planned_append(&mut planned, &plan, mode_plan);
        assert_eq!(planned_result, canonical_result);
        assert_eq!(planned, canonical);
        history = planned;
        open.push(plan.item.clone());

        let read = protocol::HistoryAppend::mode_change(
            HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                "read",
                "read",
                "read mode",
            )),
            protocol::AgentMode::read(),
        );
        let read_plan = open.plan_history_append(&read).unwrap();
        assert_eq!(read_plan, HistoryAppendPlan::RemoveLast);
        let mut canonical = history.clone();
        let canonical_result = protocol::apply_history_append(&mut canonical, &read);
        let mut planned = history;
        let planned_result = apply_planned_append(&mut planned, &read, read_plan);
        assert_eq!(planned_result, canonical_result);
        assert_eq!(planned, canonical);
    }
}
