//! What a client or another program queues for a session, in order.
use super::handle::{Open, Prompt, SessionInfo, ShellWriter};
use crate::session_host::schedule::{Literal, SessionInput};
use smelt_core::host::TurnReply;
use smelt_kernel::queue::QueueInput;
use tokio::sync::oneshot;

pub enum Work {
    Prompt {
        prompt: Prompt,
        /// A steer has none: it joins the running turn when it still can.
        reply: Option<TurnReply>,
        /// The attached client hears when the turn it started ends.
        from_client: bool,
    },
    Open(Open, oneshot::Sender<Result<SessionInfo, String>>),
    Rewind(usize, oneshot::Sender<Result<(), String>>),
    Shell {
        command: String,
        stdout: ShellWriter,
        stderr: ShellWriter,
        reply: oneshot::Sender<Result<Option<i32>, String>>,
    },
    Close(oneshot::Sender<Result<(), String>>),
}

impl From<Literal> for Work {
    fn from(literal: Literal) -> Self {
        Self::Prompt {
            prompt: literal.content.into(),
            reply: literal.reply,
            from_client: false,
        }
    }
}

impl QueueInput for Work {
    fn is_ready(&self) -> bool {
        true
    }

    fn can_queue_for_request(&self) -> bool {
        matches!(self, Self::Prompt { reply: None, .. })
    }

    fn steer_input(&self) -> Option<protocol::StartTurnInput> {
        match self {
            Self::Prompt {
                prompt: Prompt::Content(content),
                reply: None,
                ..
            } => Some(protocol::StartTurnInput::user(content.clone())),
            Self::Prompt {
                prompt: Prompt::Note(note),
                reply: None,
                ..
            } => Some(protocol::StartTurnInput::Note { note: note.clone() }),
            _ => None,
        }
    }

    fn returns_to_user(&self) -> bool {
        false
    }
}

impl SessionInput for Work {
    fn reply(&self) -> Option<&TurnReply> {
        match self {
            Self::Prompt { reply, .. } => reply.as_ref(),
            _ => None,
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Prompt {
                prompt: Prompt::Content(content),
                ..
            } => content.text_content().into_owned(),
            Self::Prompt {
                prompt: Prompt::Note(note),
                ..
            } => note.text().to_owned(),
            Self::Prompt {
                prompt: Prompt::Typed(text),
                ..
            } => text.clone(),
            Self::Shell { command, .. } => format!("!{command}"),
            Self::Open(..) | Self::Rewind(..) | Self::Close(..) => String::new(),
        }
    }

    fn sent_at_ms(&self) -> Option<u64> {
        None
    }

    /// Whoever sent it waits on this process.
    const KEPT: bool = false;

    fn save(&self) -> Option<serde_json::Value> {
        None
    }

    fn restore(_: serde_json::Value, _: TurnReply) -> Option<Self> {
        None
    }
}
