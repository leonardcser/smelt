//! Tool-approval requests the user has not settled, open in a dialog or
//! waiting for one. [`Confirms::is_clear`] gates engine event draining while
//! a confirm dialog is open.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::lua::PermissionTarget;
use protocol::ask::ToolRequest;
use smelt_transcript::transcript_model::ConfirmRequest;

pub struct ConfirmEntry {
    pub req: ConfirmRequest,
    /// The path the call needs the most access to, when it names one.
    pub target: Option<PermissionTarget>,
    /// What the user is asked, once they are.
    pub shown: Option<Arc<ToolRequest>>,
}

impl ConfirmEntry {
    /// The directory "allow for this session" approves.
    pub fn scope(&self) -> Option<&std::path::Path> {
        self.target.as_ref()?.scope.as_deref()
    }
}

pub struct Confirms {
    pending: HashMap<u64, ConfirmEntry>,
    next_handle: u64,
    is_clear_flag: Arc<AtomicBool>,
}

impl Confirms {
    pub(crate) fn new() -> Self {
        Self {
            pending: HashMap::new(),
            next_handle: 1,
            is_clear_flag: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Adds a request the user is asked about at once.
    pub fn register(
        &mut self,
        req: ConfirmRequest,
        target: Option<PermissionTarget>,
        shown: Arc<ToolRequest>,
    ) -> u64 {
        let id = self.wait(req);
        self.open(id, target, shown);
        id
    }

    /// Adds a request that waits until [`Self::open`].
    pub fn wait(&mut self, req: ConfirmRequest) -> u64 {
        let id = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1);
        self.pending.insert(
            id,
            ConfirmEntry {
                req,
                target: None,
                shown: None,
            },
        );
        id
    }

    /// Asks the user about a waiting request.
    pub fn open(&mut self, id: u64, target: Option<PermissionTarget>, shown: Arc<ToolRequest>) {
        if let Some(entry) = self.pending.get_mut(&id) {
            entry.target = target;
            entry.shown = Some(shown);
        }
        self.sync_clear_flag();
    }

    fn sync_clear_flag(&self) {
        self.is_clear_flag
            .store(self.open_count() == 0, Ordering::Relaxed);
    }

    pub fn get(&self, id: u64) -> Option<&ConfirmEntry> {
        self.pending.get(&id)
    }

    pub fn take(&mut self, id: u64) -> Option<ConfirmEntry> {
        let result = self.pending.remove(&id);
        self.sync_clear_flag();
        result
    }

    pub fn take_request(&mut self, request_id: u64) -> Option<ConfirmEntry> {
        let handle = self
            .pending
            .iter()
            .find_map(|(&handle, entry)| (entry.req.request_id == request_id).then_some(handle))?;
        self.take(handle)
    }

    /// The pending requests of call `invocation_id`.
    pub fn handles_of(&self, invocation_id: protocol::InvocationId) -> Vec<u64> {
        self.pending
            .iter()
            .filter_map(|(handle, entry)| {
                (entry.req.invocation_id == invocation_id).then_some(*handle)
            })
            .collect()
    }

    /// `true` when no confirm dialog is open.
    pub fn is_clear(&self) -> bool {
        self.is_clear_flag.load(Ordering::Relaxed)
    }

    pub fn is_clear_flag(&self) -> Arc<AtomicBool> {
        self.is_clear_flag.clone()
    }

    /// How many requests are open.
    pub fn open_count(&self) -> usize {
        self.pending
            .values()
            .filter(|entry| entry.shown.is_some())
            .count()
    }

    /// The oldest open request.
    pub fn first_open(&self) -> Option<u64> {
        self.pending
            .iter()
            .filter_map(|(&handle, entry)| entry.shown.is_some().then_some(handle))
            .min()
    }

    /// Every pending handle, oldest registration first.
    pub fn handles(&self) -> Vec<u64> {
        let mut handles: Vec<u64> = self.pending.keys().copied().collect();
        handles.sort_unstable();
        handles
    }
}

impl crate::Core {
    /// Removes pending request `handle_id` and announces its `decision`, which
    /// closes its dialog.
    pub fn settle_confirm(&mut self, handle_id: u64, decision: &str) -> Option<ConfirmEntry> {
        let entry = self.confirms.take(handle_id)?;
        self.signals.emit_dyn(
            "confirm_resolved",
            std::rc::Rc::new(crate::signals::ConfirmResolved {
                handle_id,
                decision: decision.into(),
            }),
        );
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: u64) -> ConfirmRequest {
        ConfirmRequest {
            invocation_id: protocol::InvocationId::new(id),
            call_id: format!("call-{id}"),
            tool_name: "test".into(),
            provider: None,
            native: None,
            args: Default::default(),
            access: protocol::Access::Full,
            summary: protocol::StyledLines::from_plain("test"),
            request_id: id,
        }
    }

    #[test]
    fn new_starts_clear_with_handle_one() {
        let c = Confirms::new();
        assert!(c.is_clear());
    }

    #[test]
    fn register_returns_monotonic_handles_and_marks_not_clear() {
        let mut c = Confirms::new();
        let h1 = c.register(req(1), None, Default::default());
        let h2 = c.register(req(2), None, Default::default());
        assert_ne!(h1, h2);
        assert!(!c.is_clear());
        assert!(c.get(h1).is_some());
        assert!(c.get(h2).is_some());
    }

    #[test]
    fn take_removes_entry_and_clears_when_pending_empties() {
        let mut c = Confirms::new();
        let h = c.register(req(1), None, Default::default());
        let entry = c.take(h);
        assert!(entry.is_some());
        assert!(c.is_clear());
        assert!(c.get(h).is_none());
    }

    #[test]
    fn take_remains_not_clear_while_others_pending() {
        let mut c = Confirms::new();
        let h1 = c.register(req(1), None, Default::default());
        let _h2 = c.register(req(2), None, Default::default());
        c.take(h1);
        assert!(!c.is_clear());
    }

    #[test]
    fn take_unknown_handle_returns_none_and_does_not_alter_state() {
        let mut c = Confirms::new();
        let h = c.register(req(1), None, Default::default());
        assert!(c.take(999).is_none());
        assert!(!c.is_clear());
        assert!(c.get(h).is_some());
    }

    #[test]
    fn is_clear_flag_reflects_register_and_take_lifecycle() {
        let mut c = Confirms::new();
        let flag = c.is_clear_flag();
        assert!(flag.load(Ordering::Relaxed));
        let h = c.register(req(1), None, Default::default());
        assert!(!flag.load(Ordering::Relaxed));
        c.take(h);
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn waiting_requests_leave_the_flag_clear_until_they_open() {
        let mut c = Confirms::new();
        let h = c.wait(req(1));
        assert!(c.is_clear());
        assert_eq!((c.first_open(), c.handles()), (None, vec![h]));
        c.open(h, None, Default::default());
        assert!(!c.is_clear());
        assert_eq!(c.first_open(), Some(h));
    }

    #[test]
    fn register_handle_increments_even_after_take() {
        let mut c = Confirms::new();
        let h1 = c.register(req(1), None, Default::default());
        c.take(h1);
        let h2 = c.register(req(2), None, Default::default());
        assert_ne!(h1, h2);
        assert!(h2 > h1);
    }
}
