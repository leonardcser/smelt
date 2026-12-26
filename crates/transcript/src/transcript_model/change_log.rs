//! What changed in a transcript, whatever part of it a window shows.

use super::{BlockId, ContentChannel, TranscriptPatchOperation};
use crate::transcript_content::ContentId;
use std::collections::VecDeque;

/// Changes kept for a reader that catches up. A reader further behind starts
/// over.
const MAX_CHANGES: usize = 8192;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Change {
    Inserted(BlockId),
    Removed(BlockId),
    Replaced(BlockId),
    Status(BlockId),
    /// Text came to the content from byte `at` on.
    Appended {
        id: BlockId,
        content_id: ContentId,
        channel: ContentChannel,
        at: usize,
    },
}

impl Change {
    /// The change that a patch of block contents makes. Blocks that come and
    /// go are logged where that happens: a session drops blocks from memory that
    /// stay in its transcript.
    pub(super) fn of(operation: &TranscriptPatchOperation) -> Option<Self> {
        Some(match operation {
            TranscriptPatchOperation::Append {
                id,
                content_id,
                channel,
                byte_range,
            } => Self::Appended {
                id: *id,
                content_id: *content_id,
                channel: *channel,
                at: byte_range.start,
            },
            TranscriptPatchOperation::Replace { id }
            | TranscriptPatchOperation::SetSideState { id } => Self::Replaced(*id),
            TranscriptPatchOperation::SetStatus { id } => Self::Status(*id),
            // The time of a running call passes for every reader by itself.
            TranscriptPatchOperation::SetAnimationState { .. }
            | TranscriptPatchOperation::Commit { .. }
            | TranscriptPatchOperation::Insert { .. }
            | TranscriptPatchOperation::Remove { .. }
            | TranscriptPatchOperation::Reset => return None,
        })
    }
}

#[derive(Default)]
pub(super) struct ChangeLog {
    /// Changes that are no longer kept.
    dropped: u64,
    changes: VecDeque<Change>,
}

impl ChangeLog {
    /// Changes so far.
    pub(super) fn revision(&self) -> u64 {
        self.dropped + self.changes.len() as u64
    }

    pub(super) fn push(&mut self, change: Change) {
        if self.changes.len() == MAX_CHANGES {
            self.changes.pop_front();
            self.dropped += 1;
        }
        self.changes.push_back(change);
    }

    /// Makes every reader start over.
    pub(super) fn reset(&mut self) {
        self.dropped = self.revision() + 1;
        self.changes.clear();
    }

    /// The changes after `revision`, unless some are no longer kept.
    pub(super) fn since(&self, revision: u64) -> Option<impl Iterator<Item = Change> + '_> {
        let start = revision.checked_sub(self.dropped)?;
        (revision <= self.revision()).then(|| self.changes.range(start as usize..).copied())
    }
}
