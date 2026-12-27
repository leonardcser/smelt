//! The input that waits for a turn, kept with the session so that it outlives
//! the process.
use super::conversation::Conversation;
use super::queue::{Literal, QueuedInput, QueuedRequest};
use super::turn::is_resumable_turn_error;
use super::CommandScope;
use protocol::history::ImagePlacement;
use protocol::session::TurnPause;
use protocol::Content;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smelt_core::host::TurnReply;
use smelt_kernel::queue::QueueStage;
use smelt_session::turns::Submission;

#[derive(Serialize, Deserialize)]
struct SavedEntry {
    stage: QueueStage,
    input: Saved,
    /// Whoever sent it still finds it under this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission: Option<Submission>,
}

/// The queue of a saved session that `input` waits in, for the process that
/// opens it.
pub(crate) fn queue_of(input: &QueuedInput) -> Value {
    let saved = SavedEntry {
        stage: QueueStage::Turn,
        input: input.into(),
        submission: None,
    };
    serde_json::json!([saved])
}

impl Conversation {
    /// Whether the session holds what is queued now, or what an earlier
    /// process left there.
    pub(crate) fn queue_is_kept(&self) -> bool {
        self.kept_queue
            .is_none_or(|revision| revision == self.queue.revision())
    }

    /// Have the next save hold what is queued now.
    pub(crate) fn keep_queue(&mut self) {
        if self.queue_is_kept() {
            return;
        }
        let waiting = self.queue.pending().map(|(stage, input)| SavedEntry {
            stage,
            input: input.into(),
            submission: input
                .reply()
                .and_then(|reply| self.submissions.waiting(reply))
                .cloned(),
        });
        let waiting: Vec<_> = waiting.collect();
        let saved = (!waiting.is_empty()).then(|| serde_json::json!(waiting));
        self.document_mut().set_queue(saved);
        self.kept_queue = Some(self.queue.revision());
    }

    /// Take up what an earlier process of the session left: its queue, and why
    /// its last turn stopped. What a user typed waits for them. Only the
    /// process that writes the session may do so.
    pub(crate) fn restore_waiting(&mut self) {
        if self.kept_queue.is_some() || self.open().is_read_only() {
            return;
        }
        let document = self.document();
        // A provider limit may be long over.
        let pause = document
            .turns()
            .last()
            .and_then(|turn| turn.end?.pause)
            .filter(|pause| !is_resumable_turn_error(pause.kind));
        let saved = document.session().queue.as_ref();
        let saved: Vec<Value> = saved
            .and_then(|saved| Vec::deserialize(saved.as_ref()).ok())
            .unwrap_or_default();
        self.turns.pause = pause;
        let saved = saved
            .into_iter()
            .filter_map(|entry| serde_json::from_value(entry).ok());
        for SavedEntry {
            stage,
            input,
            submission,
        } in saved
        {
            let (reply, receipt) = TurnReply::channel();
            if let Some(submission) = submission {
                self.submissions.track(submission, receipt);
            }
            self.queue.try_push(stage, input.into_input(reply));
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

/// An input as its session keeps it for a later process.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Saved {
    Literal {
        content: Content,
        sent_at_ms: u64,
        /// It starts a turn of its own.
        turn: bool,
    },
    Request {
        display: String,
        content: Content,
        sent_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<Box<CommandScope>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<ImagePlacement>,
    },
    Command {
        display: String,
        line: String,
        sent_at_ms: u64,
    },
    Delivery {
        note: protocol::HistoryNote,
    },
}

impl From<&QueuedInput> for Saved {
    fn from(input: &QueuedInput) -> Self {
        match input {
            QueuedInput::Literal(literal) => Self::Literal {
                content: literal.content.clone(),
                sent_at_ms: literal.sent_at_ms,
                turn: literal.reply.is_some(),
            },
            QueuedInput::Request(request) => Self::Request {
                display: request.submission.display.clone(),
                content: request.submission.content.clone(),
                sent_at_ms: request.sent_at_ms,
                command: request.command.clone(),
                images: request.submission.placement.clone(),
            },
            // The later process prepares it again.
            QueuedInput::PreparingCommand(command) => Self::Command {
                display: command.display.clone(),
                line: command.display.clone(),
                sent_at_ms: command.sent_at_ms,
            },
            QueuedInput::Command {
                display,
                line,
                sent_at_ms,
            } => Self::Command {
                display: display.clone(),
                line: line.clone(),
                sent_at_ms: *sent_at_ms,
            },
            QueuedInput::Delivery(note) => Self::Delivery { note: note.clone() },
        }
    }
}

impl Saved {
    fn into_input(self, reply: TurnReply) -> QueuedInput {
        match self {
            Self::Literal {
                content,
                sent_at_ms,
                turn,
            } => QueuedInput::Literal(Literal {
                content,
                sent_at_ms,
                reply: turn.then_some(reply),
            }),
            Self::Request {
                display,
                content,
                sent_at_ms,
                command,
                images,
            } => QueuedInput::Request(Box::new(QueuedRequest {
                submission: smelt_core::typed::Submission {
                    display,
                    content,
                    placement: images,
                },
                sent_at_ms,
                command,
            })),
            Self::Command {
                display,
                line,
                sent_at_ms,
            } => QueuedInput::Command {
                display,
                line,
                sent_at_ms,
            },
            Self::Delivery { note } => QueuedInput::Delivery(note),
        }
    }
}
