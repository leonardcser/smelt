//! Which entries of a transcript a UI has, and how it gets others.

use super::line::Heard;
use super::Viewer;
use protocol::feed::{Desync, Find, Place, Prompt, Update, Wanted};
use smelt_control::wire::Operation;
use smelt_transcript::feed::{Replica, Spare};
use smelt_transcript::transcript_model::{BlockHistory, BlockId};
use std::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

/// How many bytes of entries a UI has before it forgets some.
const MOST_BYTES: usize = 1024 * 1024;
/// Leave room for another page before trimming again.
const LEFT_BYTES: usize = MOST_BYTES * 3 / 4;

/// The part of a transcript that a UI has, and what it asked for. The rest comes
/// in pages, from a session that runs or from what one saved.
#[derive(Debug)]
pub struct Pages {
    replica: Replica,
    /// The entries that were asked for last, until they arrive.
    wanted: Option<Wanted>,
    /// The ones that can't be read now, or are gone. The next page tells that
    /// this may have changed.
    unread: Vec<Wanted>,
    /// How many bytes of entries there may be.
    most: usize,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            replica: Replica::default(),
            wanted: None,
            unread: Vec::new(),
            most: MOST_BYTES,
        }
    }
}

impl Pages {
    /// Asks for the entries right before those in `history`, while there are any
    /// that can be read.
    pub fn before(&self, history: &BlockHistory) -> Option<Wanted> {
        let before = self.replica.earliest(history).map(Wanted::Before);
        before.filter(|wanted| self.can_read(*wanted))
    }

    /// The same for those right after.
    pub fn after(&self, history: &BlockHistory) -> Option<Wanted> {
        let after = self.replica.latest(history).map(Wanted::After);
        after.filter(|wanted| self.can_read(*wanted))
    }

    /// Whether the entries at `place` can be read.
    pub fn reads(&self, place: Place) -> bool {
        self.can_read(Wanted::At(place))
    }

    fn can_read(&self, wanted: Wanted) -> bool {
        !self.unread.contains(&wanted)
    }

    /// Whether the entries at `place` are on their way.
    pub fn awaits(&self, place: Place) -> bool {
        self.wanted == Some(Wanted::At(place))
    }

    /// Whether entries were asked for that did not arrive yet.
    pub fn waits(&self) -> bool {
        self.wanted.is_some()
    }

    /// Notes that the entries `wanted` are asked for, in place of any others.
    /// False if they are on their way already.
    pub fn ask(&mut self, wanted: Wanted) -> bool {
        self.wanted.replace(wanted) != Some(wanted)
    }

    /// What was asked for does not arrive any more.
    pub fn stop_waiting(&mut self) {
        self.wanted = None;
    }

    /// Whether anything arrived yet.
    pub fn has_started(&self) -> bool {
        self.replica.has_started()
    }

    /// Saved entries of the whole transcript.
    pub fn records(&self) -> u64 {
        self.replica.records()
    }

    /// How many saved entries come before the known ones.
    pub fn earlier(&self) -> u64 {
        self.replica.earlier()
    }

    /// Whether the transcript goes on behind the known entries.
    pub fn lacks_end(&self) -> bool {
        self.replica.has_started() && !self.replica.has_end()
    }

    /// The last message of the user before the known entries, if it is known.
    pub fn prompt(&self) -> Option<&Prompt> {
        self.replica.prompt()
    }

    /// Whether it is known which message of the user is above the known entries.
    pub fn prompt_known(&self) -> bool {
        self.replica.prompt_known()
    }

    /// Takes in `update`, whose entries go to `history`. A page that comes too
    /// `late` for whoever asked is dropped from it. After an error, everything
    /// has to come again.
    pub fn show(
        &mut self,
        history: &mut BlockHistory,
        update: &mut Update,
        late: bool,
        now: Instant,
    ) -> Result<(), Desync> {
        if update.reset {
            self.wanted = None;
            self.unread.clear();
        }
        if let Some(page) = &update.page {
            self.wanted.take_if(|wanted| *wanted == page.wanted);
            self.unread.clear();
            if page.found.is_none() && matches!(page.wanted, Wanted::At(_)) {
                self.unread.push(page.wanted);
            }
        }
        if update.unread {
            self.unread.extend(self.wanted.take());
        }
        if late {
            update.page = None;
        }
        self.replica.apply(history, update, now)
    }

    /// Lets the time pass that the session does not tell.
    pub fn pass_time(&mut self, history: &mut BlockHistory, now: Instant) {
        self.replica.pass_time(history, now);
    }

    /// Whether `history` has so many entries that some should leave it.
    pub fn knows_too_much(&self, history: &BlockHistory) -> bool {
        history.resident_retained_bytes() > self.most
    }

    /// The entries of `history` that can leave, the ones furthest from those in
    /// `used`: the first and the last that a view needs.
    pub fn spare(&self, history: &BlockHistory, used: (BlockId, BlockId)) -> Option<Spare> {
        self.replica.spare(history, used, LEFT_BYTES)
    }

    /// Drops the entries `spare` from `history`.
    pub fn forget(&mut self, history: &mut BlockHistory, spare: Spare) {
        self.replica.forget(history, spare);
    }

    /// Has this UI keep every entry that it gets.
    #[cfg(feature = "harness")]
    pub fn keep_every_entry(&mut self) {
        self.most = usize::MAX;
    }
}

impl Viewer {
    /// The part of the transcript that this UI has.
    pub fn pages(&self) -> &Pages {
        &self.known.pages
    }

    pub fn pages_mut(&mut self) -> &mut Pages {
        &mut self.known.pages
    }

    /// Asks the session for the entries `wanted`, unless they are on their way.
    pub fn ask_for(&mut self, wanted: Wanted) {
        if self.known.pages.ask(wanted) {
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
}
