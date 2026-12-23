//! The latest turns a session ran and the submissions that started them,
//! saved with it.
use protocol::session::{
    ControlError, Outcome, SubmissionId, TurnPage, TurnPause, TurnSummary, MAX_TURNS,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// What a program submitted, under the name it was accepted by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub id: SubmissionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryKey>,
}

/// A caller's name for one text. Sending both again finds the first submission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryKey {
    pub key: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub id: u64,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<Submission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<TurnSummary>,
    /// Where the history holds the final answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<usize>,
    /// A rewind removed the answer from the history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rewound: bool,
}

/// Oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnLog {
    turns: VecDeque<Turn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expired_through: Option<u64>,
}

impl TurnLog {
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Turn> {
        self.turns.iter()
    }

    pub fn last_finished(&self) -> Option<TurnSummary> {
        self.turns.iter().rev().find_map(|turn| turn.end)
    }

    pub fn find(&self, id: u64) -> Result<&Turn, ControlError> {
        if id != 0 && self.expired_through.is_some_and(|last| id <= last) {
            return Err(ControlError::TurnExpired);
        }
        self.turns
            .iter()
            .find(|turn| turn.id == id)
            .ok_or(ControlError::UnknownTurn)
    }

    pub fn page(&self, after: u64, limit: usize) -> TurnPage {
        let mut rows = self
            .turns
            .iter()
            .filter_map(|turn| turn.end)
            .filter(|row| row.turn > after);
        TurnPage {
            turns: rows.by_ref().take(limit).collect(),
            more: rows.next().is_some(),
            expired_through: self.expired_through,
        }
    }

    pub(crate) fn start(&mut self, id: u64, started_at_ms: u64, submission: Option<Submission>) {
        if self.turns.len() == MAX_TURNS {
            self.expired_through = self.turns.pop_front().map(|turn| turn.id);
        }
        self.turns.push_back(Turn {
            id,
            started_at_ms,
            submission,
            end: None,
            answer: None,
            rewound: false,
        });
    }

    pub(crate) fn finish(
        &mut self,
        id: u64,
        outcome: Outcome,
        pause: Option<TurnPause>,
        finished_at_ms: u64,
        answer: Option<usize>,
    ) -> Option<TurnSummary> {
        let turn = self.turns.iter_mut().rev().find(|turn| turn.id == id)?;
        turn.answer = answer;
        turn.end = Some(TurnSummary {
            turn: id,
            outcome,
            started_at_ms: turn.started_at_ms,
            finished_at_ms,
            pause,
        });
        turn.end
    }

    /// Whether [`Self::forget_answers`] would change anything.
    pub(crate) fn answers_from(&self, history_index: usize) -> bool {
        self.turns
            .iter()
            .any(|turn| turn.answer.is_some_and(|at| at >= history_index))
    }

    /// The history no longer holds what it did from `history_index` on.
    pub(crate) fn forget_answers(&mut self, history_index: usize) {
        for turn in &mut self.turns {
            if turn.answer.take_if(|at| *at >= history_index).is_some() {
                turn.rewound = true;
            }
        }
    }

    /// A turn still running when the session was last saved ended with its
    /// process.
    pub(crate) fn close_interrupted(&mut self) {
        for turn in &mut self.turns {
            turn.end.get_or_insert(TurnSummary {
                turn: turn.id,
                outcome: Outcome::Failed,
                started_at_ms: turn.started_at_ms,
                finished_at_ms: turn.started_at_ms,
                pause: Some(TurnPause {
                    kind: None,
                    retry_at_ms: None,
                }),
            });
        }
    }
}

#[test]
fn catch_up_skips_running_turns_and_reports_expired_ones() {
    let mut log = TurnLog::default();
    for id in 2..=MAX_TURNS as u64 + 2 {
        log.start(id, 11, None);
        assert_ne!(log.last_finished().map(|turn| turn.turn), Some(id));
        log.finish(id, Outcome::Cancelled, None, 12, None).unwrap();
    }
    assert!(matches!(log.find(2), Err(ControlError::TurnExpired)));
    assert!(matches!(log.find(9999), Err(ControlError::UnknownTurn)));
    let page = log.page(0, 1);
    assert_eq!(page.expired_through, Some(2));
    assert!(page.more);
    assert_eq!(page.turns[0].turn, 3);
    let rest = log.page(3, MAX_TURNS);
    assert_eq!(rest.turns.len(), MAX_TURNS - 1);
    assert!(!rest.more);
    assert_eq!(rest.turns.last().copied(), log.last_finished());
}
