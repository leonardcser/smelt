//! The latest turns a session ran and the submissions that started them,
//! saved with it.
use protocol::session::{
    Actor, ControlError, Outcome, SessionError, SubmissionId, SubmissionInfo, SubmissionState,
    TurnAnswer, TurnPage, TurnPause, TurnRecord, TurnSummary, MAX_TURNS,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// What a program submitted, under the name it was accepted by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub id: SubmissionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryKey>,
    /// The session that sent it, as it named itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl Submission {
    pub fn info(&self, state: &str, turn: Option<u64>) -> SubmissionInfo {
        SubmissionInfo {
            submission: self.id.clone(),
            key: self.retry.as_ref().map(|retry| retry.key.clone()),
            from: self.from.clone(),
            state: state.into(),
            turn,
        }
    }
}

/// The submissions that wait in a saved `queue`, oldest first. What else its
/// entries hold is up to the process that runs the session.
pub(crate) fn queued(queue: Option<serde_json::Value>) -> Vec<Submission> {
    #[derive(Deserialize)]
    struct Entry {
        submission: Option<Submission>,
    }
    let entries = queue.and_then(|queue| Vec::<serde_json::Value>::deserialize(queue).ok());
    let entries = entries.into_iter().flatten();
    entries
        .filter_map(|entry| Entry::deserialize(entry).ok()?.submission)
        .collect()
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_by: Option<Actor>,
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
    /// The agent said that its whole task is done, and did not work since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) completed: bool,
}

impl Turn {
    /// What the submission that started this turn reports. `answer` reads the
    /// text at a history index.
    pub fn state(
        &self,
        answer: impl FnOnce(usize) -> Result<Option<String>, String>,
    ) -> Result<SubmissionState, SessionError> {
        let turn = self.id;
        Ok(match self.end {
            None => SubmissionState::Running { turn },
            Some(TurnSummary {
                pause: Some(pause), ..
            }) => SubmissionState::Failed {
                error: SessionError::Turn {
                    turn,
                    pause,
                    cancelled_by: self.cancelled_by.clone(),
                },
            },
            Some(_) => SubmissionState::Complete(TurnAnswer {
                turn,
                text: self.answer.map(answer).transpose()?.flatten(),
                text_omitted: self.rewound,
            }),
        })
    }

    /// The finished turn, whoever started it.
    pub fn record(
        &self,
        answer: impl FnOnce(usize) -> Result<Option<String>, String>,
    ) -> Result<TurnRecord, SessionError> {
        let summary = self.end.ok_or(ControlError::TurnRunning)?;
        let (text, text_omitted) = match self.state(answer)? {
            SubmissionState::Complete(answer) => (answer.text, answer.text_omitted),
            _ => (None, false),
        };
        Ok(TurnRecord {
            summary,
            cancelled_by: self.cancelled_by.clone(),
            text,
            text_omitted,
        })
    }
}

impl TurnLog {
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Turn> {
        self.turns.iter()
    }

    pub fn last(&self) -> Option<&Turn> {
        self.turns.back()
    }

    pub fn is_completed(&self) -> bool {
        self.completed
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

    pub fn page(&self, after: u64, limit: usize) -> Result<TurnPage, SessionError> {
        if !(1..=MAX_TURNS).contains(&limit) {
            return Err(format!("expected a turn limit from 1 to {MAX_TURNS}").into());
        }
        let mut rows = self
            .turns
            .iter()
            .filter_map(|turn| turn.end)
            .filter(|row| row.turn > after);
        Ok(TurnPage {
            turns: rows.by_ref().take(limit).collect(),
            more: rows.next().is_some(),
            expired_through: self.expired_through,
        })
    }

    /// The turn `submission` started.
    pub fn submitted(&self, submission: &str) -> Result<&Turn, ControlError> {
        let names = |turn: &&Turn| {
            let started_by = turn.submission.as_ref();
            started_by.is_some_and(|by| by.id.as_str() == submission)
        };
        self.turns
            .iter()
            .find(names)
            .ok_or(ControlError::UnknownSubmission)
    }

    /// The submissions that started a turn, newest first.
    pub fn submissions(&self) -> impl Iterator<Item = SubmissionInfo> + '_ {
        self.turns.iter().rev().filter_map(|turn| {
            let state = match turn.end {
                None => "running",
                Some(end) if end.pause.is_some() => "failed",
                Some(_) => "complete",
            };
            Some(turn.submission.as_ref()?.info(state, Some(turn.id)))
        })
    }

    /// A turn that an earlier process of the session left open goes on under
    /// its ID, for the same submission.
    pub(crate) fn start(&mut self, id: u64, started_at_ms: u64, submission: Option<Submission>) {
        self.completed = false;
        if let Some(turn) = self.turns.iter_mut().rev().find(|turn| turn.id == id) {
            turn.end = None;
            return;
        }
        if self.turns.len() == MAX_TURNS {
            self.expired_through = self.turns.pop_front().map(|turn| turn.id);
        }
        self.turns.push_back(Turn {
            id,
            started_at_ms,
            submission,
            end: None,
            cancelled_by: None,
            answer: None,
            rewound: false,
        });
    }

    pub(crate) fn is_running(&self) -> bool {
        self.turns.iter().any(|turn| turn.end.is_none())
    }

    pub(crate) fn finish(
        &mut self,
        id: u64,
        outcome: Outcome,
        pause: Option<TurnPause>,
        cancelled_by: Option<Actor>,
        finished_at_ms: u64,
        answer: Option<usize>,
    ) -> Option<&Turn> {
        let turn = self.turns.iter_mut().rev().find(|turn| turn.id == id)?;
        turn.answer = answer;
        turn.cancelled_by = cancelled_by;
        turn.end = Some(TurnSummary {
            turn: id,
            outcome,
            started_at_ms: turn.started_at_ms,
            finished_at_ms,
            pause,
        });
        Some(turn)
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
        log.finish(id, Outcome::Cancelled, None, None, 12, None)
            .unwrap();
    }
    assert!(matches!(log.find(2), Err(ControlError::TurnExpired)));
    assert!(matches!(log.find(9999), Err(ControlError::UnknownTurn)));
    let page = log.page(0, 1).unwrap();
    assert_eq!(page.expired_through, Some(2));
    assert!(page.more);
    assert_eq!(page.turns[0].turn, 3);
    let rest = log.page(3, MAX_TURNS).unwrap();
    assert_eq!(rest.turns.len(), MAX_TURNS - 1);
    assert!(!rest.more);
    assert_eq!(rest.turns.last().copied(), log.last_finished());
}
