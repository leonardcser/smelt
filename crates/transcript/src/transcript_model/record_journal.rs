//! What the store lacks of the transcript records, and the saves in flight.

use super::{BlockId, CapturedTranscriptBlockRecord};
use std::collections::{HashMap, HashSet, VecDeque};

/// A change to the stored records that moves the records after it. Each holds
/// the record index of its own time, so replaying them in order is exact.
#[derive(Clone, Debug, PartialEq)]
pub enum RecordShift {
    Insert {
        idx: usize,
        record: Box<CapturedTranscriptBlockRecord>,
    },
    Remove {
        idx: usize,
    },
    Truncate {
        len: usize,
    },
}

/// The record changes since the previous capture: the shifts in order, then
/// the changed records at their current index, ascending.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CapturedRecordChanges {
    pub generation: u64,
    pub shifts: Vec<RecordShift>,
    pub puts: Vec<(usize, CapturedTranscriptBlockRecord)>,
}

impl CapturedRecordChanges {
    pub fn is_empty(&self) -> bool {
        self.shifts.is_empty() && self.puts.is_empty()
    }
}

/// A capture whose save is not durable yet.
#[derive(Clone)]
struct UnackedCapture {
    generation: u64,
    shifts: Vec<RecordShift>,
    /// Records the store holds once this save applies.
    record_count: usize,
    /// Records the store held once the saves before this one applied.
    record_count_before: usize,
}

/// The record changes a save must write, and the saves not durable yet.
///
/// Shifts change only through [`Self::set_shifts`] and [`Self::push_shift`],
/// which move the layout stamp, so a store read under an older stamp never
/// lines up with memory by accident.
#[derive(Default)]
pub(super) struct RecordJournal {
    /// Records the store holds once every captured save and `shifts` apply.
    captured_count: usize,
    /// Records the store holds once every durable save applied.
    durable_count: usize,
    shifts: Vec<RecordShift>,
    /// Records whose block changed since the last capture.
    dirty: HashSet<BlockId>,
    /// Blocks of captured saves that are not durable yet, by capture generation.
    unacked: HashMap<BlockId, u64>,
    unacked_captures: VecDeque<UnackedCapture>,
    capture_generation: u64,
    /// Moves on every change a save must write.
    change_generation: u64,
    /// Moves whenever stored records move: their store indices before and
    /// after differ.
    layout_generation: u64,
    /// The first record whose index moved since the last
    /// [`Self::take_records_moved_from`].
    moved_from: Option<usize>,
}

impl RecordJournal {
    fn changed(&mut self) {
        self.change_generation = self.change_generation.wrapping_add(1);
    }

    fn set_shifts(&mut self, shifts: Vec<RecordShift>) {
        self.shifts = shifts;
        self.layout_generation = self.layout_generation.wrapping_add(1);
    }

    fn push_shift(&mut self, shift: RecordShift) {
        self.shifts.push(shift);
        self.layout_generation = self.layout_generation.wrapping_add(1);
    }

    fn moved(&mut self, record: usize) {
        self.moved_from = Some(self.moved_from.map_or(record, |from| from.min(record)));
    }

    /// The first record whose index moved since the last call.
    pub(super) fn take_records_moved_from(&mut self) -> Option<usize> {
        self.moved_from.take()
    }

    pub(super) fn records_moved_pending(&self) -> bool {
        self.moved_from.is_some()
    }

    pub(super) fn change_generation(&self) -> u64 {
        self.change_generation
    }

    pub(super) fn captured_count(&self) -> usize {
        self.captured_count
    }

    /// Stamp of the store's record layout while its record indices match the
    /// ones in memory, or `None` while a record shift is not durable.
    pub(super) fn stored_layout(&self) -> Option<u64> {
        (!self.shifts_pending()).then_some(self.layout_generation)
    }

    pub(super) fn shifts_pending(&self) -> bool {
        !self.shifts.is_empty()
            || self
                .unacked_captures
                .iter()
                .any(|capture| !capture.shifts.is_empty())
    }

    pub(super) fn has_changes(&self) -> bool {
        !self.dirty.is_empty() || !self.shifts.is_empty()
    }

    pub(super) fn durable(&self) -> bool {
        !self.has_changes() && self.unacked.is_empty()
    }

    /// Whether the store may lack the record of `id` or hold an older one.
    pub(super) fn is_unsaved(&self, id: BlockId) -> bool {
        self.dirty.contains(&id)
            || self.unacked.contains_key(&id)
            || self.shifts.iter().any(
                |shift| matches!(shift, RecordShift::Insert { record, .. } if record.block_id() == id),
            )
    }

    pub(super) fn dirty(&self) -> &HashSet<BlockId> {
        &self.dirty
    }

    pub(super) fn shifts(&self) -> &[RecordShift] {
        &self.shifts
    }

    pub(super) fn capture_generation(&self) -> u64 {
        self.capture_generation
    }

    /// The record of `id` changed in place.
    pub(super) fn record_changed(&mut self, id: BlockId) {
        self.dirty.insert(id);
        self.changed();
    }

    /// Whether a record inserted at `idx` moves records the store holds, so
    /// the save writes it as an insert shift with its record.
    pub(super) fn insert_shifts_records(&self, idx: usize) -> bool {
        idx < self.captured_count
    }

    /// A record now sits at `idx`; the records from `idx` on moved one later.
    /// `record` is its capture when [`Self::insert_shifts_records`]; else
    /// the save writes it whole.
    pub(super) fn record_inserted(
        &mut self,
        idx: usize,
        id: BlockId,
        record: Option<CapturedTranscriptBlockRecord>,
    ) {
        debug_assert_eq!(record.is_some(), self.insert_shifts_records(idx));
        self.moved(idx);
        match record {
            Some(record) => {
                self.push_shift(RecordShift::Insert {
                    idx,
                    record: Box::new(record),
                });
                self.captured_count += 1;
            }
            None => {
                self.dirty.insert(id);
            }
        }
        self.changed();
    }

    /// The record at `idx`, of block `id` if known, is gone; the later ones
    /// moved one earlier.
    pub(super) fn record_removed(&mut self, idx: usize, id: Option<BlockId>) {
        self.moved(idx);
        if idx < self.captured_count {
            self.push_shift(RecordShift::Remove { idx });
            self.captured_count -= 1;
        }
        if let Some(id) = id {
            self.forget(id);
        }
        self.changed();
    }

    /// The records from `len` on are gone, `record_count` of them before.
    pub(super) fn records_truncated(&mut self, len: usize, record_count: usize) {
        if len < self.captured_count {
            self.push_shift(RecordShift::Truncate { len });
            self.captured_count = len;
        }
        if len < record_count {
            self.moved(len);
            self.changed();
        }
    }

    /// Every block left memory with its record.
    pub(super) fn forget_all(&mut self) {
        self.dirty.clear();
    }

    /// Block `id` left memory with its record.
    pub(super) fn forget(&mut self, id: BlockId) {
        self.dirty.remove(&id);
        self.unacked.remove(&id);
    }

    /// Takes the shifts and the records `ids` into a capture of the
    /// `record_count` records. Returns its generation and its shifts.
    pub(super) fn capture(
        &mut self,
        record_count: usize,
        ids: &HashSet<BlockId>,
    ) -> (u64, Vec<RecordShift>) {
        self.capture_generation += 1;
        let generation = self.capture_generation;
        let shifts = std::mem::take(&mut self.shifts);
        for shift in &shifts {
            if let RecordShift::Insert { record, .. } = shift {
                self.unacked.insert(record.block_id(), generation);
            }
        }
        self.dirty.clear();
        for id in ids {
            self.unacked.insert(*id, generation);
        }
        self.unacked_captures.push_back(UnackedCapture {
            generation,
            shifts: shifts.clone(),
            record_count,
            record_count_before: self.captured_count,
        });
        self.captured_count = record_count;
        (generation, shifts)
    }

    /// Every capture through `generation` is durable. Returns the blocks
    /// those captures wrote.
    pub(super) fn acknowledge(&mut self, generation: u64) -> Vec<BlockId> {
        let mut written = Vec::new();
        self.unacked.retain(|id, captured| {
            let durable = *captured <= generation;
            if durable {
                written.push(*id);
            }
            !durable
        });
        while let Some(capture) = self
            .unacked_captures
            .front()
            .filter(|capture| capture.generation <= generation)
        {
            self.durable_count = capture.record_count;
            self.unacked_captures.pop_front();
        }
        written
    }

    /// The latest capture, `generation`, was never sent. Its changes go back
    /// to the next capture; the captures before it stay in flight. Its
    /// blocks that are still records, `persisted`, are written again.
    pub(super) fn abandon(&mut self, generation: u64, persisted: impl Fn(BlockId) -> bool) {
        if self
            .unacked_captures
            .back()
            .is_none_or(|capture| capture.generation != generation)
        {
            return;
        }
        let capture = self
            .unacked_captures
            .pop_back()
            .expect("the latest capture exists");
        let mut shifts = capture.shifts;
        shifts.append(&mut self.shifts);
        self.set_shifts(shifts);
        self.captured_count = capture.record_count_before;
        let dirty = &mut self.dirty;
        self.unacked.retain(|id, captured| {
            if *captured != generation {
                return true;
            }
            if persisted(*id) {
                dirty.insert(*id);
            }
            false
        });
        self.changed();
    }

    /// The captures that are not durable yet were dropped. The next capture
    /// sends their shifts again, before the ones taken since, and writes
    /// their records, `persisted` blocks, again.
    pub(super) fn fail(&mut self, persisted: impl Fn(BlockId) -> bool) {
        let shifts = std::mem::take(&mut self.unacked_captures)
            .into_iter()
            .flat_map(|capture| capture.shifts)
            .chain(std::mem::take(&mut self.shifts))
            .collect::<Vec<_>>();
        // Replay the shifts against the durable records. A shift past their
        // end touches only records the store never got; those are written
        // whole from their blocks instead.
        let mut stored = self.durable_count;
        let mut kept = Vec::with_capacity(shifts.len());
        for shift in shifts {
            let keep = match &shift {
                RecordShift::Insert { idx, record } => {
                    let keep = *idx <= stored;
                    if keep {
                        stored += 1;
                    } else {
                        self.dirty.insert(record.block_id());
                    }
                    keep
                }
                RecordShift::Remove { idx } => {
                    let keep = *idx < stored;
                    stored -= usize::from(keep);
                    keep
                }
                RecordShift::Truncate { len } => {
                    let keep = *len < stored;
                    stored = stored.min(*len);
                    keep
                }
            };
            if keep {
                kept.push(shift);
            }
        }
        self.set_shifts(kept);
        self.captured_count = stored;
        for (id, _) in self.unacked.drain() {
            if persisted(id) {
                self.dirty.insert(id);
            }
        }
        self.changed();
    }

    /// The next capture writes `records`, every record, from the first: the
    /// store holds none of them.
    pub(super) fn require_full_rewrite(&mut self, records: HashSet<BlockId>) {
        self.set_shifts(vec![RecordShift::Truncate { len: 0 }]);
        self.unacked_captures.clear();
        self.durable_count = 0;
        self.captured_count = 0;
        self.dirty = records;
        self.moved(0);
        self.changed();
    }

    /// The store holds `stored` records, more than the `record_count` in
    /// memory: the next capture truncates it.
    pub(super) fn truncate_stored(&mut self, stored: usize, record_count: usize) {
        if stored <= record_count {
            return;
        }
        self.durable_count = stored;
        self.push_shift(RecordShift::Truncate { len: record_count });
        self.captured_count = record_count;
        self.changed();
    }

    /// Treats the `record_count` records as durable: nothing is ever saved.
    pub(super) fn clear_changes(&mut self, record_count: usize) {
        self.dirty.clear();
        if !self.shifts.is_empty() {
            self.set_shifts(Vec::new());
        }
        self.unacked.clear();
        self.unacked_captures.clear();
        self.captured_count = record_count;
        self.durable_count = record_count;
    }
}
