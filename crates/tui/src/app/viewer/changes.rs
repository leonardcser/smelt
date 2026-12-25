//! What the user changed in the shown session and no update shows yet.
//!
//! The session answers a change, and tells what it is like now, in messages of
//! their own. An update may be older than the answer before it, so only the key
//! in the update tells whether it has the change.

use smelt_control::{SessionChange, Snapshot};

struct Sent {
    /// How an update names it.
    key: String,
    change: SessionChange,
    /// The session made it.
    made: bool,
}

/// Oldest first.
#[derive(Default)]
pub(super) struct Changes(Vec<Sent>);

impl Changes {
    pub(super) fn sent(&mut self, key: String, change: SessionChange) {
        self.0.push(Sent {
            key,
            change,
            made: false,
        });
    }

    pub(super) fn made(&mut self, key: &str) {
        if let Some(sent) = self.0.iter_mut().find(|sent| sent.key == key) {
            sent.made = true;
        }
    }

    pub(super) fn refused(&mut self, key: &str) {
        self.0.retain(|sent| sent.key != key);
    }

    /// Forgets what an update shows that names `last`. Returns whether there
    /// was any.
    pub(super) fn shown(&mut self, last: Option<&str>) -> bool {
        let before = self.0.len();
        match last {
            Some(last) => {
                let at = self.0.iter().position(|sent| sent.key == last);
                self.0.drain(..at.map_or(0, |at| at + 1));
            }
            // Its connection took none yet, so an earlier one took these.
            None => self.0.retain(|sent| !sent.made),
        }
        self.0.len() != before
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &SessionChange> {
        self.0.iter().map(|sent| &sent.change)
    }

    /// `confirmed` as it is once the session made the changes.
    pub(super) fn over(&self, confirmed: &Snapshot) -> Snapshot {
        let mut status = confirmed.clone();
        for change in self.iter() {
            match change {
                SessionChange::SetMode { mode } => {
                    status.report.session.mode = Some(mode.as_str().to_owned());
                }
                SessionChange::SetReasoning { effort } => {
                    status.reasoning = effort.label().to_owned();
                }
                SessionChange::SetFastMode { enabled } => status.fast_mode = *enabled,
                _ => {}
            }
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two() -> Changes {
        let mut changes = Changes::default();
        for (key, enabled) in [("first", true), ("second", false)] {
            changes.sent(key.into(), SessionChange::SetFastMode { enabled });
        }
        changes
    }

    #[test]
    fn a_change_stays_until_an_update_names_it_or_a_later_one() {
        let mut changes = two();
        changes.made("first");
        changes.made("second");
        assert!(!changes.shown(Some("before both")));
        assert_eq!(changes.iter().count(), 2);
        assert!(changes.shown(Some("first")));
        assert_eq!(changes.iter().count(), 1);
        assert!(changes.shown(Some("second")));
        assert!(!changes.shown(Some("second")));

        let mut changes = two();
        assert!(changes.shown(Some("second")));
        assert_eq!(changes.iter().count(), 0);
    }

    #[test]
    fn a_new_connection_shows_the_changes_that_an_earlier_one_took() {
        let mut changes = two();
        changes.made("first");
        assert!(changes.shown(None));
        assert_eq!(changes.iter().count(), 1);
        changes.refused("second");
        assert_eq!(changes.iter().count(), 0);
    }
}
