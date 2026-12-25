//! What the session is like, as this UI shows it: what it last said, with what
//! the user did since on top.
//!
//! The session answers an action, and tells what it is like now, in messages of
//! their own. An update may be older than the answer before it, so only the key
//! in the update tells whether it has the action.

use smelt_control::wire::Operation;
use smelt_control::{Action, SessionChange, Snapshot};

use crate::app::queue::QueuedRow;

struct Sent {
    /// How an update names it.
    key: String,
    what: What,
    /// The session did it.
    done: bool,
    /// An update shows it.
    shown: bool,
}

/// What this UI shows of an action by itself.
pub(super) enum What {
    Change(SessionChange),
    /// The session may still decide whether it keeps the message after an
    /// update came.
    Message,
    /// Nothing, but an update that names it shows those before it too.
    Other,
}

impl What {
    pub(super) fn of(action: &Action) -> Self {
        match action {
            Action::Submit { .. } => Self::Message,
            Action::Operation { operation } => match &**operation {
                Operation::Change(change) => Self::Change(change.clone()),
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

impl Sent {
    fn is_over(&self) -> bool {
        self.shown && (self.done || !matches!(self.what, What::Message))
    }
}

#[derive(Default)]
pub(super) struct Status {
    /// What the session last said.
    confirmed: Option<Snapshot>,
    /// What no update shows yet, oldest first.
    sent: Vec<Sent>,
    /// Both together.
    shown: Option<Snapshot>,
    /// Messages for a session that said nothing yet.
    early: Vec<Early>,
    /// Changes whenever the early messages do.
    early_revision: u64,
}

struct Early {
    key: String,
    row: QueuedRow,
}

impl Status {
    /// Nothing until the session said something.
    pub(super) fn get(&self) -> Option<&Snapshot> {
        self.shown.as_ref()
    }

    pub(super) fn sent(&mut self, key: String, what: What) {
        self.sent.push(Sent {
            key,
            what,
            done: false,
            shown: false,
        });
        self.combine();
    }

    /// Shows the message that was sent as `key` as one that waits, if the session
    /// still has to start.
    pub(super) fn sent_early(&mut self, key: String, row: QueuedRow) {
        if self.confirmed.is_none() {
            self.early.push(Early { key, row });
            self.early_revision += 1;
        }
    }

    pub(super) fn early(&self) -> impl Iterator<Item = &QueuedRow> {
        self.early.iter().map(|early| &early.row)
    }

    pub(super) fn early_revision(&self) -> u64 {
        self.early_revision
    }

    /// Drops the early messages that an update shows or that came back.
    fn settle_early(&mut self) {
        let before = self.early.len();
        let sent = &self.sent;
        self.early.retain(|early| {
            let mut sent = sent.iter();
            sent.any(|sent| {
                sent.key == early.key && !sent.shown && matches!(sent.what, What::Message)
            })
        });
        self.early_revision += u64::from(self.early.len() != before);
    }

    pub(super) fn done(&mut self, key: &str) {
        if let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) {
            sent.done = true;
        }
        self.sent.retain(|sent| !sent.is_over());
    }

    /// The session did not do it, or gave it back.
    pub(super) fn undone(&mut self, key: &str) {
        if let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) {
            // An update can still name it.
            (sent.what, sent.done) = (What::Other, true);
        }
        self.sent.retain(|sent| !sent.is_over());
        self.settle_early();
        self.combine();
    }

    /// Takes an update that names the action `last`. Returns whether anything
    /// is different now.
    pub(super) fn update(&mut self, last: Option<&str>, said: Option<Snapshot>) -> bool {
        let before = self.sent.len();
        match last {
            Some(last) => {
                let at = self.sent.iter().position(|sent| sent.key == last);
                for sent in &mut self.sent[..at.map_or(0, |at| at + 1)] {
                    sent.shown = true;
                }
                self.sent.retain(|sent| !sent.is_over());
            }
            // Its connection took none yet, so an earlier one took these.
            None => self.sent.retain(|sent| !sent.done),
        }
        self.settle_early();
        let differs = said.is_some() || self.sent.len() != before;
        if differs {
            self.confirmed = said.or(self.confirmed.take());
            self.combine();
        }
        differs
    }

    pub(super) fn has_message(&self) -> bool {
        let mut sent = self.sent.iter();
        sent.any(|sent| matches!(sent.what, What::Message))
    }

    pub(super) fn changes(&self) -> impl Iterator<Item = &SessionChange> {
        self.sent.iter().filter_map(|sent| match &sent.what {
            What::Change(change) => Some(change),
            What::Message | What::Other => None,
        })
    }

    /// What the session did not confirm is pending.
    fn combine(&mut self) {
        let mut shown = self.confirmed.clone();
        if let Some(status) = &mut shown {
            for change in self.changes() {
                match change {
                    SessionChange::SetMode { mode } => {
                        status.report.session.mode = Some(mode.as_str().to_owned());
                        status.mode_pending = true;
                    }
                    SessionChange::SetReasoning { effort } => {
                        status.reasoning = effort.label().to_owned();
                        status.reasoning_pending = true;
                    }
                    SessionChange::SetFastMode { enabled } => status.fast_mode = *enabled,
                    _ => {}
                }
            }
        }
        self.shown = shown;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_changes() -> Status {
        let mut status = Status::default();
        for key in ["first", "second"] {
            let change = SessionChange::SetFastMode { enabled: true };
            status.sent(key.into(), What::Change(change));
        }
        status
    }

    #[test]
    fn a_change_stays_until_an_update_names_it_or_a_later_action() {
        let mut status = two_changes();
        status.done("first");
        status.done("second");
        assert!(!status.update(Some("before both"), None));
        assert_eq!(status.changes().count(), 2);
        assert!(status.update(Some("first"), None));
        assert_eq!(status.changes().count(), 1);
        assert!(status.update(Some("second"), None));
        assert!(!status.update(Some("second"), None));

        let mut status = two_changes();
        assert!(status.update(Some("second"), None));
        assert_eq!(status.changes().count(), 0);
    }

    #[test]
    fn a_new_connection_shows_the_actions_that_an_earlier_one_took() {
        let mut status = two_changes();
        status.done("first");
        assert!(status.update(None, None));
        assert_eq!(status.changes().count(), 1);
        status.undone("second");
        assert_eq!(status.changes().count(), 0);
    }

    #[test]
    fn a_message_stays_until_the_session_took_it_and_an_update_shows_it() {
        let mut status = Status::default();
        status.sent("message".into(), What::Message);
        status.update(Some("message"), None);
        assert!(status.has_message());
        status.done("message");
        assert!(!status.has_message());

        status.sent("message".into(), What::Message);
        status.done("message");
        assert!(status.has_message());
        status.update(Some("message"), None);
        assert!(!status.has_message());
    }

    #[test]
    fn an_update_that_names_a_cancel_shows_what_came_before_it() {
        let cancelled = |gives_back: bool| {
            let mut status = two_changes();
            status.sent("message".into(), What::Message);
            status.done("message");
            status.sent("cancel".into(), What::of(&Action::Cancel));
            match gives_back {
                true => status.undone("cancel"),
                false => status.done("cancel"),
            }
            assert!(status.has_message());
            status.update(Some("cancel"), None);
            status
        };
        for status in [cancelled(false), cancelled(true)] {
            assert!(!status.has_message());
            assert_eq!(status.changes().count(), 0);
        }
    }
}
