//! Which entries of the transcript the UI has, and how it gets others.

use super::line::Heard;
use super::Viewer;
use protocol::feed::{self, Find, Place, Update};
use smelt_control::wire::Operation;
use smelt_transcript::transcript_model::{BlockHistory, BlockId};
use tokio_util::sync::{CancellationToken, DropGuard};

/// Above this many bytes of entries, the viewer has plenty.
pub const PLENTY_BYTES: usize = 768 * 1024;
/// How many bytes of entries are left when the viewer forgets some. The session
/// has the rest.
const KNOWN_BYTES: usize = 1024 * 1024;
/// How many more come before it does so again.
const GROWTH_BYTES: usize = 256 * 1024;

/// The entries that stayed because the view needs them.
#[derive(Clone, Copy, Default)]
pub(super) struct Left {
    bytes: usize,
    /// Whether a selection needed them.
    selected: bool,
}

impl Viewer {
    /// The first entry in `history`, while entries from before it can be read.
    pub fn earliest(&self, history: &BlockHistory) -> Option<u64> {
        let first = self.known.replica.earliest(history)?;
        self.can_read(feed::Wanted::before(first)).then_some(first)
    }

    /// The last entry in `history`, while entries from after it can be read.
    pub fn latest(&self, history: &BlockHistory) -> Option<u64> {
        let after = self.known.replica.latest(history)?;
        self.can_read(feed::Wanted::After { after })
            .then_some(after)
    }

    /// Whether the session can be asked for the entries at any place.
    pub fn goes_to_places(&self) -> bool {
        self.known.goes_to_places
    }

    /// Whether the entries at `place` can be read.
    pub fn reads(&self, place: Place) -> bool {
        self.can_read(feed::Wanted::At { at: place })
    }

    /// Whether the entries at `place` are on their way.
    pub fn awaits(&self, place: Place) -> bool {
        self.known.wanted == Some(feed::Wanted::At { at: place })
    }

    fn can_read(&self, wanted: feed::Wanted) -> bool {
        let mut unread = self.known.unread.iter();
        !unread.any(|unread| unread.answers(&wanted))
    }

    /// Saved entries of the whole transcript.
    pub fn records(&self) -> u64 {
        self.known.replica.records()
    }

    /// Takes from `update` which of the wanted entries it answers.
    pub(super) fn hear_of_pages(&mut self, update: &Update) {
        let known = &mut self.known;
        if update.reset {
            known.wanted = None;
            known.unread.clear();
        }
        if let Some(page) = &update.page {
            known.goes_to_places |= page.first.is_some();
            known.wanted.take_if(|wanted| page.wanted.answers(wanted));
            known.unread.clear();
            if page.is_gone() && matches!(page.wanted, feed::Wanted::At { .. }) {
                known.unread.push(page.wanted);
            }
        }
        if update.unread {
            known.unread.extend(known.wanted.take());
        }
    }

    /// The last message of the user before the known entries, if it is known.
    pub fn prompt(&self) -> Option<&protocol::feed::Prompt> {
        self.known.replica.prompt()
    }

    /// Has this UI keep every entry that it gets.
    #[cfg(feature = "harness")]
    pub fn keep_every_entry(&mut self) {
        self.known.left = Left {
            bytes: usize::MAX - GROWTH_BYTES,
            selected: false,
        };
    }

    /// Whether entries were asked for that did not arrive yet.
    pub fn waits_for_page(&self) -> bool {
        self.known.wanted.is_some()
    }

    /// Asks the session for the entries `wanted`, unless they are on their way.
    pub fn ask_for(&mut self, wanted: feed::Wanted) {
        let asked = self.known.wanted;
        if asked.is_none_or(|asked| !wanted.answers(&asked)) {
            self.known.wanted = Some(wanted);
            self.line.session.fetch(wanted);
        }
    }

    /// Has the session search its transcript, which brings [`News::Found`](super::News::Found). The
    /// search stops when the guard is dropped.
    #[must_use]
    pub fn find(&mut self, find: Find) -> DropGuard {
        let stopped = CancellationToken::new();
        let guard = stopped.clone().drop_guard();
        let found = self.line.session.call(Operation::FindEntry(find));
        self.line.expect(async move {
            let found = stopped.run_until_cancelled(found).await?;
            Some(Heard::Found(found.and_then(|found| {
                serde_json::from_value(found).map_err(|error| error.to_string().into())
            })))
        });
        guard
    }

    /// Whether the transcript goes on behind the entries in `history`.
    pub fn lacks_end(&self, history: &BlockHistory) -> bool {
        self.known.replica.latest(history).is_some()
    }

    /// How many saved entries come before the known ones.
    pub fn earlier(&self) -> u64 {
        self.known.replica.earlier()
    }

    /// Whether it is known which message of the user is above the known entries.
    pub fn prompt_known(&self) -> bool {
        self.known.replica.prompt_known()
    }

    /// Whether this UI has so many entries that it should forget some. A view
    /// may need more than [`KNOWN_BYTES`], which only changes slowly unless
    /// something `selected` ends.
    pub fn knows_too_much(&self, history: &BlockHistory, selected: bool) -> bool {
        let left = self.known.left;
        let left = match left.selected && !selected {
            true => KNOWN_BYTES,
            false => left.bytes.max(KNOWN_BYTES),
        };
        history.resident_retained_bytes() > left + GROWTH_BYTES
    }

    /// Forgets the entries furthest from those in `used`, the first and the last
    /// that the view needs.
    pub fn forget_distant(
        &mut self,
        history: &mut BlockHistory,
        used: (BlockId, BlockId),
        selected: bool,
    ) {
        let bytes = (PLENTY_BYTES, KNOWN_BYTES);
        self.known.replica.trim(history, used, bytes);
        self.known.left = Left {
            bytes: history.resident_retained_bytes(),
            selected,
        };
    }
}
