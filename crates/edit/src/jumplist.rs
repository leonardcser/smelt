//! Vim's jump list: the positions a window left through jumps such as `G`,
//! `}` or `]u`, walked with `Ctrl-O` and `Ctrl-I`, and the marks `m` sets.

use crate::row::DocPosition;

/// Positions kept per window, like vim's `jumplist`.
const CAPACITY: usize = 100;

/// A move through the jump list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpMove {
    /// `Ctrl-O`: back to where the cursor was `n` jumps ago.
    Older(usize),
    /// `Ctrl-I`: forward again after going back.
    Newer(usize),
    /// `''`: the position before the latest jump; repeating it toggles.
    Previous,
    /// `'a`: the position mark `a` holds.
    Mark(char),
}

/// A position that a jump list holds.
pub trait JumpPosition: Copy {
    /// Whether both are on the same row.
    fn shares_row(&self, other: &Self) -> bool;
}

impl JumpPosition for DocPosition {
    fn shares_row(&self, other: &Self) -> bool {
        self.row == other.row
    }
}

/// Rows are the identity of an entry: a later jump from the same row replaces
/// the earlier one.
#[derive(Clone, Debug)]
pub struct JumpList<P = DocPosition> {
    entries: Vec<P>,
    /// The entry the cursor stands on after moving through the list, or
    /// `entries.len()` while it is at the newest end.
    index: usize,
    /// Marks `a`-`z`.
    marks: [Option<P>; 26],
}

impl<P> Default for JumpList<P> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            index: 0,
            marks: std::array::from_fn(|_| None),
        }
    }
}

impl<P: JumpPosition> JumpList<P> {
    /// Remember `from` as the origin of a jump about to be made.
    pub fn record(&mut self, from: P) {
        self.entries.retain(|entry| !entry.shares_row(&from));
        if self.entries.len() == CAPACITY {
            self.entries.remove(0);
        }
        self.entries.push(from);
        self.index = self.entries.len();
    }

    /// `m{name}`: remember `at` as mark `name`, one of `a`-`z`.
    pub fn set_mark(&mut self, name: char, at: P) {
        if let Some(mark) = mark_index(name).and_then(|index| self.marks.get_mut(index)) {
            *mark = Some(at);
        }
    }

    /// Where `jump` takes a cursor standing on `from`, or `None` when the list
    /// has nothing that far back or forward, or the mark is not set.
    pub fn resolve(&mut self, from: P, jump: JumpMove) -> Option<P> {
        match jump {
            JumpMove::Older(count) => self.step(from, -(count.max(1) as isize)),
            JumpMove::Newer(count) => self.step(from, count.max(1) as isize),
            JumpMove::Previous => {
                let last = self.entries.last();
                let target = *last.filter(|entry| !entry.shares_row(&from))?;
                self.record(from);
                Some(target)
            }
            JumpMove::Mark(name) => {
                let target = (*self.marks.get(mark_index(name)?)?)?;
                self.record(from);
                Some(target)
            }
        }
    }

    fn step(&mut self, from: P, delta: isize) -> Option<P> {
        let mut index = self.index;
        if index == self.entries.len() {
            if delta > 0 {
                return None;
            }
            // Going back from the newest end keeps `from` so `Ctrl-I` returns to it.
            self.record(from);
            index = self.entries.len() - 1;
        }
        let target = index.checked_add_signed(delta)?;
        let position = *self.entries.get(target)?;
        self.index = target;
        Some(position)
    }
}

fn mark_index(name: char) -> Option<usize> {
    name.is_ascii_lowercase()
        .then(|| usize::from(name as u8 - b'a'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(row: u32) -> DocPosition {
        DocPosition {
            row: row.into(),
            byte_col: 0,
        }
    }

    fn list(rows: &[u32]) -> JumpList {
        let mut list = JumpList::default();
        for &row in rows {
            list.record(at(row));
        }
        list
    }

    #[test]
    fn older_walks_back_and_newer_returns() {
        let mut jumps = list(&[1, 10]);
        assert_eq!(jumps.resolve(at(50), JumpMove::Older(1)), Some(at(10)));
        assert_eq!(jumps.resolve(at(10), JumpMove::Older(1)), Some(at(1)));
        assert_eq!(jumps.resolve(at(1), JumpMove::Older(1)), None);
        assert_eq!(jumps.resolve(at(1), JumpMove::Newer(1)), Some(at(10)));
        assert_eq!(jumps.resolve(at(10), JumpMove::Newer(1)), Some(at(50)));
        assert_eq!(jumps.resolve(at(50), JumpMove::Newer(1)), None);
    }

    #[test]
    fn counts_skip_entries() {
        let mut jumps = list(&[1, 10, 20]);
        assert_eq!(jumps.resolve(at(50), JumpMove::Older(3)), Some(at(1)));
        assert_eq!(jumps.resolve(at(1), JumpMove::Newer(2)), Some(at(20)));
    }

    #[test]
    fn too_large_a_count_stays_put() {
        let mut jumps = list(&[1]);
        assert_eq!(jumps.resolve(at(50), JumpMove::Older(5)), None);
        assert_eq!(jumps.resolve(at(50), JumpMove::Older(1)), Some(at(1)));
    }

    #[test]
    fn nothing_to_go_forward_to_at_the_newest_end() {
        let mut jumps = list(&[1]);
        assert_eq!(jumps.resolve(at(5), JumpMove::Newer(1)), None);
    }

    #[test]
    fn a_new_jump_from_the_same_row_replaces_the_old_entry() {
        let mut jumps = list(&[1, 10, 1]);
        assert_eq!(jumps.entries, vec![at(10), at(1)]);
        assert_eq!(jumps.resolve(at(50), JumpMove::Older(2)), Some(at(10)));
    }

    #[test]
    fn jumping_after_going_back_starts_from_the_newest_end() {
        let mut jumps = list(&[1, 10]);
        jumps.resolve(at(50), JumpMove::Older(2));
        jumps.record(at(1));
        assert_eq!(jumps.resolve(at(70), JumpMove::Older(1)), Some(at(1)));
    }

    #[test]
    fn previous_toggles_between_two_rows() {
        let mut jumps = list(&[1]);
        assert_eq!(jumps.resolve(at(50), JumpMove::Previous), Some(at(1)));
        assert_eq!(jumps.resolve(at(1), JumpMove::Previous), Some(at(50)));
        assert_eq!(jumps.resolve(at(50), JumpMove::Previous), Some(at(1)));
    }

    #[test]
    fn previous_without_a_distinct_origin_does_nothing() {
        assert_eq!(JumpList::default().resolve(at(1), JumpMove::Previous), None);
        assert_eq!(list(&[7]).resolve(at(7), JumpMove::Previous), None);
    }

    #[test]
    fn the_oldest_entries_fall_off_past_the_capacity() {
        let rows: Vec<u32> = (0..CAPACITY as u32 + 5).collect();
        let jumps = list(&rows);
        assert_eq!(jumps.entries.len(), CAPACITY);
        assert_eq!(jumps.entries[0], at(5));
    }

    #[test]
    fn marks_return_to_where_they_were_set_and_leave_a_jump_back() {
        let mut jumps = JumpList::default();
        jumps.set_mark('a', at(7));
        assert_eq!(jumps.resolve(at(40), JumpMove::Mark('a')), Some(at(7)));
        assert_eq!(jumps.resolve(at(7), JumpMove::Previous), Some(at(40)));
        assert_eq!(jumps.resolve(at(7), JumpMove::Mark('b')), None);
        jumps.set_mark('A', at(3));
        assert_eq!(jumps.resolve(at(7), JumpMove::Mark('A')), None);
    }
}
