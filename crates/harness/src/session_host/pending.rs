//! Notes awaiting the next request boundary or an engine acknowledgement.

use protocol::{
    HistoryAppend, HistoryAppendPlan, HistoryAppendPolicy as Policy, HistoryItem, HistoryNote,
};
use smelt_session::{RecordLog, SessionDocument};

/// The notes a turn's end settles.
#[derive(Debug, Default, PartialEq)]
pub struct FinishedNotes {
    /// Joins the history once the turn's end is recorded.
    pub history: Vec<HistoryAppend>,
    /// The last delivery a completed turn left unanswered, which starts the
    /// next one.
    pub follow_up: Option<HistoryNote>,
}

#[derive(Default)]
pub struct PendingHistory {
    appends: Vec<HistoryAppend>,
    held: Vec<HistoryNote>,
    revision: u64,
}

impl PendingHistory {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn appends(&self) -> &[HistoryAppend] {
        &self.appends
    }
    pub fn held(&self) -> &[HistoryNote] {
        &self.held
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn reset(&mut self) {
        self.appends.clear();
        self.held.clear();
        self.changed();
    }

    pub fn set_held(&mut self, notes: Vec<HistoryNote>) {
        if notes != self.held {
            self.held = notes;
            self.changed();
        }
    }

    pub fn release(&mut self, item: &HistoryItem) {
        let Some(note) = item.as_note() else { return };
        if let Some(index) = self.held.iter().position(|held| held == note) {
            self.held.remove(index);
            self.changed();
        }
    }

    pub fn context(&self, name: &str) -> Option<Option<&str>> {
        self.appends.iter().find_map(|append| match &append.policy {
            Policy::SetContext { name: key } if key == name => Some(append.item.note_text()),
            Policy::ClearContext { name: key } if key == name => Some(None),
            _ => None,
        })
    }

    fn target(&self, append: &HistoryAppend) -> Option<usize> {
        let kind = append.coalescing_note_kind()?;
        self.appends.iter().position(|other| {
            other.coalescing_note_kind() == Some(kind)
                && other.context_name() == append.context_name()
        })
    }

    pub fn remove(&mut self, append: &HistoryAppend) {
        if let Some(index) = self.target(append) {
            self.appends.remove(index);
            self.changed();
        }
    }

    /// A context update supersedes the previous one, including when it
    /// restores the committed value. A mode change keeps its original slot.
    pub fn queue<R: RecordLog>(
        &mut self,
        document: &SessionDocument<R>,
        append: HistoryAppend,
    ) -> Result<(), String> {
        match &append.policy {
            Policy::SetContext { .. } | Policy::ClearContext { .. } => {
                let plan = document.history().plan_history_append(&append)?;
                self.remove(&append);
                if plan == HistoryAppendPlan::Unchanged {
                    return Ok(());
                }
                self.appends.push(append);
            }
            Policy::ModeChange { base } if append.mode() == Some(base.as_str()) => {
                self.remove(&append);
                return Ok(());
            }
            _ => match self.target(&append) {
                Some(index) => self.appends[index] = append,
                None => self.appends.push(append),
            },
        }
        self.changed();
        Ok(())
    }

    pub fn acknowledge(&mut self, item: &HistoryItem) -> Option<HistoryAppend> {
        let index = self
            .appends
            .iter()
            .position(|append| append.matches_history_item(item))?;
        self.changed();
        Some(self.appends.remove(index))
    }

    pub fn take(&mut self) -> Vec<HistoryAppend> {
        if !self.appends.is_empty() {
            self.changed();
        }
        std::mem::take(&mut self.appends)
    }

    /// Settles the notes that arrived during a turn. A cancelled turn drops
    /// its context updates, but what happened still joins the history, and a
    /// mode selection stays pending for the session.
    pub fn finish(&mut self, end: super::turn::TurnEnd) -> FinishedNotes {
        use super::turn::TurnEnd;
        match end {
            TurnEnd::NotStarted => FinishedNotes::default(),
            TurnEnd::Complete => {
                let follow_up = self.take_follow_up();
                FinishedNotes {
                    history: self.take(),
                    follow_up,
                }
            }
            TurnEnd::Errored { .. } => FinishedNotes {
                history: self.take(),
                follow_up: None,
            },
            TurnEnd::Cancelled => {
                let (modes, ended): (Vec<_>, Vec<_>) = self
                    .take()
                    .into_iter()
                    .partition(|a| matches!(a.policy, Policy::ModeChange { .. }));
                self.appends = modes;
                FinishedNotes {
                    history: ended
                        .into_iter()
                        .filter(HistoryAppend::is_delivery)
                        .collect(),
                    follow_up: None,
                }
            }
        }
    }

    /// Earlier deliveries stay in chronological order as context for the last one.
    fn take_follow_up(&mut self) -> Option<HistoryNote> {
        let index = self.appends.iter().rposition(HistoryAppend::is_delivery)?;
        self.changed();
        match self.appends.remove(index).item {
            HistoryItem::Note(note) => Some(note),
            _ => unreachable!("a delivery is a note"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_session::{NoRecords, Session};

    fn document() -> SessionDocument<NoRecords> {
        SessionDocument::new(Session::new(1, "/".into()), NoRecords::default(), None)
    }

    #[test]
    fn cancellation_records_deliveries_and_keeps_latest_mode_until_reverted() {
        let doc = document();
        let mut pending = PendingHistory::default();
        let mode = |name: &str| {
            HistoryAppend::transition(protocol::AgentMode::read(), name, name.to_owned())
        };
        let delivery = HistoryAppend::append(HistoryItem::note(HistoryNote::notice("done")));
        pending.queue(&doc, mode("plan")).unwrap();
        pending.queue(&doc, delivery.clone()).unwrap();
        pending.queue(&doc, mode("auto")).unwrap();
        pending
            .queue(
                &doc,
                HistoryAppend::context("project".into(), "text".into()),
            )
            .unwrap();
        assert_eq!(
            pending.finish(crate::session_host::turn::TurnEnd::Cancelled),
            FinishedNotes {
                history: vec![delivery],
                follow_up: None,
            }
        );
        assert_eq!(pending.appends(), &[mode("auto")]);
        pending.queue(&doc, mode("read")).unwrap();
        assert!(pending.appends().is_empty());
    }

    #[test]
    fn last_unacknowledged_delivery_starts_a_follow_up() {
        let doc = document();
        let mut pending = PendingHistory::default();
        let delivery = |text| HistoryAppend::append(HistoryItem::note(HistoryNote::notice(text)));
        for text in ["first", "second", "third"] {
            pending.queue(&doc, delivery(text)).unwrap();
        }
        pending.acknowledge(&delivery("third").item);
        assert_eq!(
            pending.finish(crate::session_host::turn::TurnEnd::Complete),
            FinishedNotes {
                history: vec![delivery("first")],
                follow_up: Some(HistoryNote::notice("second")),
            }
        );
        assert!(pending.appends().is_empty());
    }

    #[test]
    fn context_is_coalesced_and_acknowledged_by_name() {
        let doc = document();
        let mut pending = PendingHistory::default();
        for text in ["first", "second"] {
            pending
                .queue(&doc, HistoryAppend::context("project".into(), text.into()))
                .unwrap();
        }
        assert_eq!(pending.context("project"), Some(Some("second")));
        assert_eq!(pending.context("other"), None);
        let append = HistoryAppend::context("project".into(), "second".into());
        assert_eq!(pending.acknowledge(&append.item), Some(append));
        assert!(pending.appends().is_empty());
    }
}
