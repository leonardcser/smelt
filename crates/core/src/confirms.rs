//! The calls that wait for the user's approval.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use crate::lua::PermissionTarget;
use crate::signals::{ConfirmRequested, ConfirmResolved};
use crate::RequestId;
use protocol::ask::ToolRequest;
use smelt_transcript::transcript_model::ConfirmRequest;

/// What a call belongs to, which it cannot outlive. A native process can report
/// work between turns. That belongs to the open conversation, not to the turn
/// that happens to run on receipt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Turn,
    NativeSession,
}

pub struct ConfirmEntry {
    pub req: ConfirmRequest,
    pub origin: Origin,
    /// The path the call needs the most access to, when it names one.
    pub target: Option<PermissionTarget>,
    /// What the user is asked.
    pub shown: Arc<ToolRequest>,
}

impl ConfirmEntry {
    /// The directory "allow for this session" approves.
    pub fn scope(&self) -> Option<&std::path::Path> {
        self.target.as_ref()?.scope.as_deref()
    }
}

/// Pending requests by handle, in the order they were asked.
#[derive(Default)]
pub struct Confirms {
    pending: BTreeMap<u64, ConfirmEntry>,
    last_handle: u64,
}

impl Confirms {
    fn insert(&mut self, entry: ConfirmEntry) -> u64 {
        self.last_handle += 1;
        self.pending.insert(self.last_handle, entry);
        self.last_handle
    }

    pub fn get(&self, handle: u64) -> Option<&ConfirmEntry> {
        self.pending.get(&handle)
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &ConfirmEntry)> {
        self.pending.iter().map(|(handle, entry)| (*handle, entry))
    }

    /// The handles of the requests that `keep` accepts.
    pub fn handles(&self, keep: impl Fn(&ConfirmEntry) -> bool) -> Vec<u64> {
        let kept = self.iter().filter(|(_, entry)| keep(entry));
        kept.map(|(handle, _)| handle).collect()
    }
}

impl crate::Core {
    /// Tells plugins that `request` is settled, which closes its dialog.
    pub fn announce_confirm(&mut self, request: String, decision: &str) {
        self.signals.emit_dyn(
            "confirm_resolved",
            Rc::new(ConfirmResolved {
                request,
                decision: decision.into(),
            }),
        );
    }
}

impl crate::SessionCore {
    /// Asks the user, until [`Self::settle_confirm`].
    pub fn request_confirm(&mut self, entry: ConfirmEntry) {
        let call = entry.shown.clone();
        let request = RequestId::Tool(self.confirms.insert(entry)).to_string();
        self.signals.set_dyn(
            "confirm_requested",
            Rc::new(ConfirmRequested { request, call }),
        );
    }

    /// Removes pending request `handle` and announces its `decision`.
    pub fn settle_confirm(&mut self, handle: u64, decision: &str) -> Option<ConfirmEntry> {
        let entry = self.confirms.pending.remove(&handle)?;
        self.announce_confirm(RequestId::Tool(handle).to_string(), decision);
        Some(entry)
    }

    /// Settles the requests of what ended.
    pub fn cancel_confirms(&mut self, ended: impl Fn(&ConfirmEntry) -> bool) {
        for handle in self.confirms.handles(ended) {
            self.settle_confirm(handle, "cancelled");
        }
    }
}
