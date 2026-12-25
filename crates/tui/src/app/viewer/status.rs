//! What the session is like, as this UI shows it: what it last said, with what
//! the user did since on top.
//!
//! The session answers an action, and tells what it is like now, in messages of
//! their own. An update may be older than the answer before it, so only the key
//! in the update tells whether it has the action.

use smelt_control::wire::Operation;
use smelt_control::{Action, SessionChange, Snapshot};

struct Sent {
    /// How an update names it.
    key: String,
    what: What,
    /// The session did it.
    done: bool,
    /// An update shows it.
    shown: bool,
}

/// The part of an action that this UI shows by itself.
pub(super) enum What {
    Change(SessionChange),
    /// The session may still decide whether it keeps the message after an
    /// update came.
    Message,
}

impl What {
    pub(super) fn of(action: &Action) -> Option<Self> {
        match action {
            Action::Submit { .. } => Some(Self::Message),
            Action::Operation { operation } => match &**operation {
                Operation::Change(change) => Some(Self::Change(change.clone())),
                _ => None,
            },
            _ => None,
        }
    }
}

impl Sent {
    fn is_over(&self) -> bool {
        self.shown && (self.done || matches!(self.what, What::Change(_)))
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

    pub(super) fn done(&mut self, key: &str) {
        if let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) {
            sent.done = true;
        }
        self.sent.retain(|sent| !sent.is_over());
    }

    /// The session did not do it, or gave it back.
    pub(super) fn undone(&mut self, key: &str) {
        self.sent.retain(|sent| sent.key != key);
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
            What::Message => None,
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
}
