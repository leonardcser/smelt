//! Where resident blocks sit: a run of blocks in transcript order, and the
//! blocks pinned at a record before it.

use super::BlockId;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;

/// Blocks in transcript order, each marked as a record or not, with their
/// record count and an index of where each sits and how many records come
/// before it. The count is always current. A change keeps the index of the
/// blocks before it, and a lookup indexes on from there only as far as it
/// needs, so a change next to the one before costs no walk through the run.
#[derive(Debug, Default)]
pub(super) struct BlockRun {
    ids: Vec<BlockId>,
    /// Whether each block of `ids` is a record.
    persisted: Vec<bool>,
    records: usize,
    index: RefCell<RunIndex>,
}

#[derive(Debug, Default)]
struct RunIndex {
    /// Where each block sat when it was indexed. It is right when the block is
    /// still there.
    position: HashMap<BlockId, usize>,
    /// Records before each of the blocks that are indexed, the first of the run.
    records_before: Vec<usize>,
}

impl Deref for BlockRun {
    type Target = [BlockId];

    fn deref(&self) -> &[BlockId] {
        &self.ids
    }
}

impl<'a> IntoIterator for &'a BlockRun {
    type Item = &'a BlockId;
    type IntoIter = std::slice::Iter<'a, BlockId>;

    fn into_iter(self) -> Self::IntoIter {
        self.ids.iter()
    }
}

impl BlockRun {
    /// The run of `ids`, the records among them as `persisted` says.
    pub(super) fn new(ids: Vec<BlockId>, persisted: impl Fn(BlockId) -> bool) -> Self {
        let persisted = ids.iter().map(|id| persisted(*id)).collect::<Vec<_>>();
        Self {
            records: persisted.iter().filter(|persisted| **persisted).count(),
            ids,
            persisted,
            index: RefCell::default(),
        }
    }

    /// Indexes the blocks after the indexed ones, up to one for which `done`
    /// holds, or else all of them.
    fn index_until(&self, index: &mut RunIndex, mut done: impl FnMut(usize, BlockId) -> bool) {
        let mut records = self.indexed_records(index);
        for at in index.records_before.len()..self.ids.len() {
            index.position.insert(self.ids[at], at);
            index.records_before.push(records);
            records += usize::from(self.persisted[at]);
            if done(at, self.ids[at]) {
                return;
            }
        }
    }

    /// Records among the indexed blocks.
    fn indexed_records(&self, index: &RunIndex) -> usize {
        index.records_before.last().map_or(0, |before| {
            before + usize::from(self.persisted[index.records_before.len() - 1])
        })
    }

    /// Index of block `id` in the run.
    pub(super) fn position(&self, id: BlockId) -> Option<usize> {
        let mut index = self.index.borrow_mut();
        let known = index.position.get(&id).copied();
        if let Some(at) = known.filter(|at| self.ids.get(*at) == Some(&id)) {
            return Some(at);
        }
        let mut found = None;
        self.index_until(&mut index, |at, indexed| {
            found = (indexed == id).then_some(at);
            found.is_some()
        });
        found
    }

    /// Records of the run before index `index`; all of them at the end.
    pub(super) fn records_before(&self, index: usize) -> usize {
        if index >= self.ids.len() {
            return self.records;
        }
        let mut indexed = self.index.borrow_mut();
        if index >= indexed.records_before.len() {
            self.index_until(&mut indexed, |at, _| at == index);
        }
        indexed.records_before[index]
    }

    /// Records of the run.
    pub(super) fn records(&self) -> usize {
        self.records
    }

    /// Index of the block of the run's record `nth`, counted from the run's
    /// first record.
    pub(super) fn position_of_record(&self, nth: usize) -> Option<usize> {
        if nth >= self.records {
            return None;
        }
        let mut index = self.index.borrow_mut();
        let mut records = self.indexed_records(&index);
        if records <= nth {
            self.index_until(&mut index, |at, _| {
                records += usize::from(self.persisted[at]);
                records > nth
            });
        }
        // The last block with `nth` records before it is the record itself:
        // the block after it has one more.
        let records_before = &index.records_before;
        Some(records_before.partition_point(|before| *before <= nth) - 1)
    }

    /// Every block of the run with the records before it, its first record
    /// being `first`, and whether it is a record.
    pub(super) fn sequence(
        &self,
        first: usize,
    ) -> impl Iterator<Item = (usize, BlockId, bool)> + '_ {
        let mut record = first;
        self.ids
            .iter()
            .zip(&self.persisted)
            .map(move |(id, persisted)| {
                let at = (record, *id, *persisted);
                record += usize::from(*persisted);
                at
            })
    }

    /// Puts `id` at `index`, a record when `persisted`.
    pub(super) fn insert(&mut self, index: usize, id: BlockId, persisted: bool) {
        self.records += usize::from(persisted);
        self.ids.insert(index, id);
        self.persisted.insert(index, persisted);
        self.moved_from(index);
    }

    /// The blocks from `index` on are others, or sit elsewhere.
    fn moved_from(&mut self, index: usize) {
        self.index.get_mut().records_before.truncate(index);
    }

    /// Forgets where `ids`, which left the run, sat.
    fn unindex(&mut self, ids: &[BlockId]) {
        let position = &mut self.index.get_mut().position;
        for id in ids {
            position.remove(id);
        }
    }

    pub(super) fn push(&mut self, id: BlockId, persisted: bool) {
        self.insert(self.ids.len(), id, persisted);
    }

    /// Takes the block at `index` out.
    pub(super) fn remove(&mut self, index: usize) -> BlockId {
        let id = self.ids.remove(index);
        self.records -= usize::from(self.persisted.remove(index));
        self.moved_from(index);
        self.unindex(&[id]);
        id
    }

    /// Takes out the blocks before index `end`.
    pub(super) fn drain_front(&mut self, end: usize) -> Vec<BlockId> {
        self.records -= self
            .persisted
            .drain(..end)
            .filter(|persisted| *persisted)
            .count();
        let ids = self.ids.drain(..end).collect::<Vec<_>>();
        self.moved_from(0);
        self.unindex(&ids);
        ids
    }

    /// Takes out the blocks from index `len` on.
    pub(super) fn truncate(&mut self, len: usize) -> Vec<BlockId> {
        self.records -= self
            .persisted
            .drain(len..)
            .filter(|persisted| *persisted)
            .count();
        let ids = self.ids.split_off(len);
        self.moved_from(len);
        self.unindex(&ids);
        ids
    }

    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.persisted.clear();
        self.records = 0;
        self.index.take();
    }

    /// Block `id`, when it is in the run, is a record when `persisted`, else
    /// not.
    pub(super) fn set_persisted(&mut self, id: BlockId, persisted: bool) {
        let Some(at) = self.position(id) else {
            return;
        };
        if self.persisted[at] == persisted {
            return;
        }
        self.persisted[at] = persisted;
        if persisted {
            self.records += 1;
        } else {
            self.records -= 1;
        }
        // Only the blocks after it count it.
        self.moved_from(at + 1);
    }

    /// Whether the records, the count and the index match the run as
    /// `persisted` says now.
    pub(super) fn is_consistent(&self, persisted: impl Fn(BlockId) -> bool) -> bool {
        let fresh = Self::new(self.ids.clone(), persisted);
        self.persisted == fresh.persisted
            && self.records == fresh.records
            && self.ids.iter().enumerate().all(|(at, id)| {
                self.position(*id) == Some(at)
                    && self.records_before(at) == fresh.records_before(at)
            })
            && self.index.borrow().position.len() == self.ids.len()
    }
}

/// Resident blocks before the run, each at its record, found by record or by
/// block.
#[derive(Debug, Default)]
pub(super) struct PinnedBlocks {
    by_record: BTreeMap<usize, BlockId>,
    records: HashMap<BlockId, usize>,
}

impl PinnedBlocks {
    pub(super) fn get(&self, record: usize) -> Option<BlockId> {
        self.by_record.get(&record).copied()
    }

    pub(super) fn contains_record(&self, record: usize) -> bool {
        self.by_record.contains_key(&record)
    }

    /// The record block `id` is pinned at.
    pub(super) fn record_of(&self, id: BlockId) -> Option<usize> {
        self.records.get(&id).copied()
    }

    /// Pinned blocks by record, ascending.
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, BlockId)> + '_ {
        self.by_record.iter().map(|(record, id)| (*record, *id))
    }

    /// Whether the two maps hold the same pins.
    pub(super) fn is_consistent(&self) -> bool {
        self.by_record.len() == self.records.len()
            && self
                .by_record
                .iter()
                .all(|(record, id)| self.records.get(id) == Some(record))
    }

    pub(super) fn insert(&mut self, record: usize, id: BlockId) {
        if let Some(old) = self.by_record.insert(record, id) {
            self.records.remove(&old);
        }
        if let Some(old) = self.records.insert(id, record) {
            if old != record {
                self.by_record.remove(&old);
            }
        }
    }

    pub(super) fn remove(&mut self, record: usize) -> Option<BlockId> {
        let id = self.by_record.remove(&record)?;
        self.records.remove(&id);
        Some(id)
    }

    /// Keeps the pinned blocks that `stays` says.
    pub(super) fn retain(&mut self, mut stays: impl FnMut(BlockId) -> bool) {
        self.records.retain(|id, _| stays(*id));
        self.by_record.retain(|_, id| self.records.contains_key(id));
    }

    pub(super) fn clear(&mut self) {
        self.by_record.clear();
        self.records.clear();
    }

    /// Takes out the blocks at `record` and later.
    pub(super) fn split_off(&mut self, record: usize) -> Vec<BlockId> {
        let after = self.by_record.split_off(&record);
        after
            .into_values()
            .inspect(|id| {
                self.records.remove(id);
            })
            .collect()
    }

    /// A record now sits at `idx`: the pinned ones from there on, other than
    /// `id`, moved one later.
    pub(super) fn record_inserted(&mut self, idx: usize, id: BlockId) {
        for (record, pinned) in self.by_record.split_off(&idx) {
            let moved = usize::from(pinned != id);
            self.by_record.insert(record + moved, pinned);
            self.records.insert(pinned, record + moved);
        }
    }

    /// The record at `idx` is gone, its pin with it; the later ones moved one
    /// earlier.
    pub(super) fn record_removed(&mut self, idx: usize) {
        for (record, pinned) in self.by_record.split_off(&idx) {
            if record == idx {
                self.records.remove(&pinned);
            } else {
                self.by_record.insert(record - 1, pinned);
                self.records.insert(pinned, record - 1);
            }
        }
    }
}

impl FromIterator<(usize, BlockId)> for PinnedBlocks {
    fn from_iter<I: IntoIterator<Item = (usize, BlockId)>>(pins: I) -> Self {
        let mut pinned = Self::default();
        for (record, id) in pins {
            pinned.insert(record, id);
        }
        pinned
    }
}

impl Extend<(usize, BlockId)> for PinnedBlocks {
    fn extend<I: IntoIterator<Item = (usize, BlockId)>>(&mut self, pins: I) {
        for (record, id) in pins {
            self.insert(record, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u64) -> Vec<BlockId> {
        (0..n).map(BlockId).collect()
    }

    #[test]
    fn run_finds_blocks_and_records_across_unsaved_blocks() {
        // Odd blocks are never saved.
        let persisted = |id: BlockId| id.0.is_multiple_of(2);
        let mut run = BlockRun::new(ids(5), persisted);
        assert_eq!(run.records(), 3);
        assert_eq!(run.position(BlockId(3)), Some(3));
        assert_eq!(run.records_before(3), 2);
        assert_eq!(run.position_of_record(1), Some(2));
        assert_eq!(run.position_of_record(3), None);

        run.push(BlockId(5), false);
        assert_eq!(run.position(BlockId(5)), Some(5));
        assert_eq!(run.records_before(5), 3);
        run.insert(0, BlockId(6), true);
        assert_eq!(run.position(BlockId(0)), Some(1));
        assert_eq!(run.records(), 4);
        assert_eq!(run.remove(0), BlockId(6));
        assert_eq!(run.drain_front(2), ids(2));
        // Left: 2, 3 (never saved), 4, 5 (never saved).
        assert_eq!(run.position_of_record(1), Some(2));
        assert_eq!(run.records(), 2);

        run.set_persisted(BlockId(3), true);
        assert_eq!(run.records(), 3);
        assert_eq!(run.position_of_record(2), Some(2));
        assert!(run.is_consistent(|id| id.0.is_multiple_of(2) || id.0 == 3));
        assert_eq!(run.truncate(1), [BlockId(3), BlockId(4), BlockId(5)]);
        assert_eq!(run.records(), 1);
    }

    #[test]
    fn a_lookup_indexes_no_further_than_the_block_it_finds() {
        let mut run = BlockRun::new(ids(1_000), |_| true);
        assert_eq!(run.position(BlockId(999)), Some(999));
        let indexed = |run: &BlockRun| run.index.borrow().records_before.len();
        for at in 0..3 {
            let id = BlockId(2_000 + at as u64);
            run.insert(at, id, true);
            assert_eq!(run.position(id), Some(at));
            assert_eq!(indexed(&run), at + 1);
        }
        assert_eq!(run.position(BlockId(0)), Some(3));
        assert!(run.is_consistent(|_| true));
        for at in (0..500).rev() {
            assert_eq!(run.position(run[at]), Some(at));
            run.remove(at);
            assert_eq!(indexed(&run), at);
        }
        assert!(run.is_consistent(|_| true));
    }

    #[test]
    fn pins_follow_record_inserts_and_removes() {
        let mut pinned = [(2, BlockId(10)), (5, BlockId(11))]
            .into_iter()
            .collect::<PinnedBlocks>();
        pinned.record_inserted(3, BlockId(99));
        assert_eq!(pinned.record_of(BlockId(11)), Some(6));
        assert_eq!(pinned.get(2), Some(BlockId(10)));
        pinned.record_removed(2);
        assert_eq!(pinned.record_of(BlockId(10)), None);
        assert_eq!(pinned.get(5), Some(BlockId(11)));
        assert_eq!(pinned.split_off(5), vec![BlockId(11)]);
        assert_eq!(pinned.iter().count(), 0);
    }
}
