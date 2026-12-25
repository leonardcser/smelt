//! Accepted submissions and private questions, whichever transport or frontend
//! they came from.
use super::SessionFrontend;
use smelt_control::{ControlError, SessionError, SubmissionId, SubmissionInfo, SubmissionState};
use smelt_core::host::{QuestionReply, TurnReceipt, TurnReply};
use smelt_session::turns::{RetryKey, Submission};
use smelt_session::RecordLog;
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExitIntent {
    Stop,
    /// Whatever still runs or is unsent.
    StopNow,
    Restart,
}

/// How many submissions that never became a turn stay known.
const MAX_SETTLED: usize = 128;

/// Submissions that have not started a turn, newest first. The session's turn
/// log takes over the ones that do.
#[derive(Default)]
pub struct Submissions(VecDeque<Waiting>);

struct Waiting {
    submission: Submission,
    receipt: TurnReceipt,
}

impl Submissions {
    pub fn track(&mut self, submission: Submission, receipt: TurnReceipt) {
        self.0.push_front(Waiting {
            submission,
            receipt,
        });
        let mut settled = 0;
        self.0.retain(|entry| {
            entry.receipt.inspect(SubmissionState::pending) || {
                settled += 1;
                settled <= MAX_SETTLED
            }
        });
    }

    pub fn forget(&mut self, id: &SubmissionId) {
        self.0.retain(|entry| entry.submission.id != *id);
    }

    /// The submission `reply` answers.
    pub(super) fn waiting(&self, reply: &TurnReply) -> Option<&Submission> {
        let entry = self.0.iter().find(|e| reply.matches(&e.receipt))?;
        Some(&entry.submission)
    }

    /// The submission `reply` answers became a turn.
    pub(super) fn started(&mut self, reply: &TurnReply) -> Option<Submission> {
        let index = self.0.iter().position(|e| reply.matches(&e.receipt))?;
        self.0.remove(index).map(|entry| entry.submission)
    }
}

/// A submission as its session knows it now.
pub enum Submitted {
    /// It can still settle: the receipt hears how.
    Live(TurnReceipt),
    Settled(SubmissionState),
}

impl Submitted {
    pub fn state(self) -> SubmissionState {
        match self {
            Self::Live(receipt) => receipt.state(),
            Self::Settled(state) => state,
        }
    }
}

/// Validate a caller's retry key for `content`.
pub fn retry_key(key: String, content: &protocol::Content) -> Result<RetryKey, SessionError> {
    if !(1..=128).contains(&key.len())
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("expected 1-128 letters, digits, '-' or '_' for retry key".into());
    }
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(content.text_content().as_bytes());
    for (label, url) in content.images() {
        for part in [label, url] {
            digest.update(&[0]);
            digest.update(part.as_bytes());
        }
    }
    Ok(RetryKey {
        key,
        digest: smelt_control::approval::encode(digest.finish().as_ref()),
    })
}

impl<R: RecordLog, I: super::SessionInput> super::SessionRuntime<R, I> {
    /// The submission an earlier use of `retry` was accepted as.
    pub fn repeated(&self, retry: &RetryKey) -> Result<Option<SubmissionId>, SessionError> {
        let waiting = self.submissions.0.iter().map(|entry| &entry.submission);
        let turns = self.open.document().turns();
        let started = turns.iter().rev().filter_map(|t| t.submission.as_ref());
        for submission in waiting.chain(started) {
            let Some(known) = submission.retry.as_ref().filter(|r| r.key == retry.key) else {
                continue;
            };
            if known.digest != retry.digest {
                return Err(ControlError::SubmissionConflict.into());
            }
            return Ok(Some(submission.id.clone()));
        }
        Ok(None)
    }

    pub fn submission(&self, id: &str) -> Result<Submitted, SessionError> {
        let mut waiting = self.submissions.0.iter();
        if let Some(entry) = waiting.find(|entry| entry.submission.id.as_str() == id) {
            return Ok(Submitted::Live(entry.receipt.clone()));
        }
        let document = self.open.document();
        let turn = document.turns().submitted(id)?;
        if let Some(receipt) = self.turns.receipt(turn.id) {
            return Ok(Submitted::Live(receipt));
        }
        let state = turn.state(|index| document.answer_text(index))?;
        Ok(Submitted::Settled(state))
    }

    /// Newest first.
    pub fn submissions(&self) -> Vec<SubmissionInfo> {
        let waiting = self.submissions.0.iter().map(|entry| {
            let state = entry.receipt.inspect(|state| match state {
                SubmissionState::Queued => "queued",
                SubmissionState::Preparing => "preparing",
                SubmissionState::Withdrawn => "withdrawn",
                _ => "failed",
            });
            entry.submission.info(state, None)
        });
        let turns = self.open.document().turns();
        waiting.chain(turns.submissions()).collect()
    }

    /// A finished turn, whoever started it.
    pub fn turn(&self, id: u64) -> Result<smelt_control::TurnRecord, SessionError> {
        if self.turns.running_id() == Some(id) {
            return Err(ControlError::TurnRunning.into());
        }
        let document = self.open.document();
        let turn = document.turns().find(id)?;
        turn.record(|index| document.answer_text(index))
    }
}

#[test]
fn only_settled_submissions_expire() {
    let mut jobs = Submissions::default();
    let known = |jobs: &Submissions, n| {
        let id = SubmissionId::new(n);
        jobs.0.iter().any(|entry| entry.submission.id == id)
    };
    let submission = |n| Submission {
        id: SubmissionId::new(n),
        retry: None,
        from: None,
    };
    let (_reply, receipt) = TurnReply::channel();
    jobs.track(submission(0), receipt);
    for n in 1..=MAX_SETTLED as u64 + 1 {
        let (reply, receipt) = TurnReply::channel();
        drop(reply);
        jobs.track(submission(n), receipt);
    }
    assert!(known(&jobs, 0));
    assert!(!known(&jobs, 1));
    assert!(known(&jobs, 2));
}

/// A private question inherits the settled prefix, never writes a turn and
/// never calls tools. The completion owns any admission permit until the
/// backend answers, even when the caller has disconnected.
pub fn ask(owner: &mut impl SessionFrontend, text: String, done: QuestionReply) {
    use smelt_core::lua::ask::AskRequest;
    if text.trim().is_empty() {
        return done(Err("expected a nonblank question".into()));
    }
    let id = owner
        .lua()
        .shared()
        .session
        .next_callback_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let request = AskRequest {
        id,
        question: Some(text),
        reply: protocol::AskReply::Text,
        model: owner
            .core()
            .config
            .active_model()
            .map(|model| model.key.clone()),
        ..Default::default()
    };
    match super::ask::send(owner, None, request) {
        Ok(()) => {
            owner.runtime_mut().questions.insert(id, done);
        }
        Err(error) => done(Err(error)),
    }
}
