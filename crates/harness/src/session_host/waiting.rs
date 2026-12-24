//! The input that waits for a turn, kept with the session so that it outlives
//! the process.
use super::schedule::SessionInput;
use super::turn::is_resumable_turn_error;
use super::SessionRuntime;
use protocol::session::TurnPause;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smelt_core::host::TurnReply;
use smelt_kernel::queue::QueueStage;
use smelt_session::turns::Submission;
use smelt_session::RecordLog;

#[derive(Serialize, Deserialize)]
struct Saved {
    stage: QueueStage,
    /// In the form of the frontend that queued it.
    input: Value,
    /// Whoever sent it still finds it under this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission: Option<Submission>,
}

impl<R: RecordLog, I: SessionInput> SessionRuntime<R, I> {
    /// Whether the session holds what is queued now, or what an earlier
    /// process left there.
    pub fn queue_is_kept(&self) -> bool {
        let kept = self.kept_queue;
        !I::KEPT || kept.is_none_or(|revision| revision == self.queue.revision())
    }

    /// Have the next save hold what is queued now.
    pub fn keep_queue(&mut self) {
        if self.queue_is_kept() {
            return;
        }
        let waiting = self.queue.pending().filter_map(|(stage, input)| {
            Some(Saved {
                stage,
                input: input.save()?,
                submission: input
                    .reply()
                    .and_then(|reply| self.submissions.waiting(reply))
                    .cloned(),
            })
        });
        let waiting: Vec<_> = waiting.collect();
        let saved = (!waiting.is_empty()).then(|| serde_json::json!(waiting));
        self.open.document_mut().set_queue(saved);
        self.kept_queue = Some(self.queue.revision());
    }

    /// Take up what an earlier process of the session left: its queue, and why
    /// its last turn stopped. What a user typed waits for them. Only the
    /// process that writes the session may do so.
    pub fn restore_waiting(&mut self) {
        if self.kept_queue.is_some() || self.open.is_read_only() {
            return;
        }
        let document = self.open.document();
        // A provider limit may be long over.
        self.turns.pause = document
            .turns()
            .last()
            .and_then(|turn| turn.end?.pause)
            .filter(|pause| !is_resumable_turn_error(pause.kind));
        let saved = document.session().queue.clone();
        let saved: Vec<Saved> = saved
            .and_then(|saved| Vec::deserialize(saved.as_ref()).ok())
            .unwrap_or_default();
        for Saved {
            stage,
            input,
            submission,
        } in saved
        {
            let (reply, receipt) = TurnReply::channel();
            if let Some(input) = I::restore(input, reply) {
                if let Some(submission) = submission {
                    self.submissions.track(submission, receipt);
                }
                self.queue.try_push(stage, input);
            }
        }
        self.kept_queue = Some(self.queue.revision());
        if self.queue.has_waiting() && self.queue.returns_to_user() {
            self.turns.pause.get_or_insert(TurnPause {
                kind: Some(protocol::ModelErrorKind::Cancelled),
                retry_at_ms: None,
            });
        }
    }
}
