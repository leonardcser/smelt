//! Work outside a turn that keeps smelt busy.

use crate::signals::WorkBusyEntry;
use std::time::Instant;

/// Who holds a token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Host,
    Lua,
}

/// Stack of live busy tokens, the host's and `smelt.work.busy`'s. The
/// prompt top-bar indicator animates with the most recently pushed token's
/// label. The
/// `since` anchor marks when the stack first became non-empty so the spinner
/// glyph can advance even when no agent turn is live. Lua tokens belong to
/// the Lua generation that pushed them and retire with it.
#[derive(Default)]
pub struct BusyStack {
    state: std::rc::Rc<std::cell::RefCell<BusyStackState>>,
}

#[derive(Default)]
struct BusyStackState {
    entries: Vec<BusyStackEntry>,
    next_id: u64,
    since: Option<Instant>,
}

struct BusyStackEntry {
    id: u64,
    label: String,
    context_recalculating: bool,
    owned_by: Owner,
}

#[derive(Clone)]
pub struct BusyToken {
    state: std::rc::Weak<std::cell::RefCell<BusyStackState>>,
    id: u64,
}

impl BusyToken {
    pub fn is_active(&self) -> bool {
        self.state.upgrade().is_some_and(|state| {
            state
                .borrow()
                .entries
                .iter()
                .any(|entry| entry.id == self.id)
        })
    }

    pub fn release(&self) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| release_busy_entry(&mut state.borrow_mut(), self.id))
    }
}

impl BusyStack {
    pub fn push_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, false, Owner::Host, Instant::now())
    }

    /// Hold `smelt.work.busy` work for the Lua generation that pushed it.
    pub fn push_lua_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, false, Owner::Lua, Instant::now())
    }

    pub fn push_context_recalculation_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, true, Owner::Host, Instant::now())
    }

    /// Holds work that continues an earlier timer: when nothing else is busy,
    /// elapsed time counts from `since` instead of now.
    pub fn push_token_since(&mut self, label: String, since: Instant) -> BusyToken {
        self.push_owned_token(label, false, Owner::Host, since)
    }

    fn push_owned_token(
        &mut self,
        label: String,
        context_recalculating: bool,
        owned_by: Owner,
        since: Instant,
    ) -> BusyToken {
        let mut state = self.state.borrow_mut();
        state.next_id += 1;
        let id = state.next_id;
        if state.entries.is_empty() {
            state.since = Some(since);
        }
        state.entries.push(BusyStackEntry {
            id,
            label,
            context_recalculating,
            owned_by,
        });
        BusyToken {
            state: std::rc::Rc::downgrade(&self.state),
            id,
        }
    }

    /// Drop every Lua token, as their generation retires.
    pub fn retire_lua(&mut self) {
        let mut state = self.state.borrow_mut();
        state.entries.retain(|entry| entry.owned_by == Owner::Host);
        if state.entries.is_empty() {
            state.since = None;
        }
    }

    pub fn is_busy(&self) -> bool {
        !self.state.borrow().entries.is_empty()
    }

    /// Whether the host holds work. Lua work never holds back a Lua reload,
    /// which retires it.
    pub fn host_busy(&self) -> bool {
        self.state
            .borrow()
            .entries
            .iter()
            .any(|entry| entry.owned_by == Owner::Host)
    }

    /// Whether `token` is the only work the stack holds.
    pub fn holds_only(&self, token: &BusyToken) -> bool {
        matches!(self.state.borrow().entries.as_slice(), [entry] if entry.id == token.id)
    }

    pub fn clear(&mut self) {
        let mut state = self.state.borrow_mut();
        state.entries.clear();
        state.since = None;
    }

    pub fn top_label(&self) -> Option<String> {
        self.state
            .borrow()
            .entries
            .last()
            .map(|entry| entry.label.clone())
    }

    pub fn context_recalculating(&self) -> bool {
        self.state
            .borrow()
            .entries
            .iter()
            .any(|entry| entry.context_recalculating)
    }

    /// Elapsed time since the first token was pushed, or `None` when empty.
    pub fn elapsed(&self) -> Option<std::time::Duration> {
        self.state.borrow().since.map(|instant| instant.elapsed())
    }

    pub fn since(&self) -> Option<Instant> {
        self.state.borrow().since
    }

    /// Full stack newest-last, projected onto `WorkBusyEntry`. Cheap
    /// clone of the per-entry `(id, label)` pair; called once per tick
    /// by the cell publisher.
    pub fn entries_snapshot(&self) -> Vec<WorkBusyEntry> {
        self.state
            .borrow()
            .entries
            .iter()
            .map(|entry| WorkBusyEntry {
                id: entry.id,
                label: entry.label.clone(),
            })
            .collect()
    }
}

fn release_busy_entry(state: &mut BusyStackState, id: u64) -> bool {
    if let Some(position) = state.entries.iter().position(|entry| entry.id == id) {
        state.entries.remove(position);
        if state.entries.is_empty() {
            state.since = None;
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_token_releases_without_a_lua_host_scope() {
        let mut stack = BusyStack::default();
        let token = stack.push_token("indexing".to_owned());

        assert!(stack.is_busy());
        assert!(token.release());
        assert!(!stack.is_busy());
    }

    #[test]
    fn busy_token_is_invalid_after_its_owner_is_replaced() {
        let mut stack = BusyStack::default();
        let token = stack.push_token("old runtime".to_owned());

        stack = BusyStack::default();

        assert!(!token.release());
        assert!(!stack.is_busy());
    }

    #[test]
    fn context_recalculation_busy_token_survives_stale_release_after_clear() {
        let mut stack = BusyStack::default();
        let cleared = stack.push_context_recalculation_token("old compaction".to_owned());
        stack.clear();
        let active = stack.push_context_recalculation_token("new compaction".to_owned());

        assert!(!cleared.release());
        assert!(stack.context_recalculating());
        assert!(active.release());
        assert!(!stack.context_recalculating());
    }
}
