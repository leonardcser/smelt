//! How a client reaches a [`Session`](super::Session): commands through a
//! [`SessionHandle`], what happens through [`SessionEvents`].

use std::path::PathBuf;

use protocol::{Content, EngineEvent, HistoryItem};
use smelt_core::messages::MessageKind;
use tokio::sync::{mpsc, oneshot};

/// What a client asks of a session.
pub(super) enum Command {
    Send(Prompt),
    Control(super::TurnControl),
    Answer {
        request_id: u64,
        approval: Approval,
    },
    SetMode(String, oneshot::Sender<Result<(), String>>),
    Open(Open, oneshot::Sender<Result<SessionInfo, String>>),
    Info(oneshot::Sender<SessionInfo>),
    List(
        smelt_session::SessionListQuery,
        oneshot::Sender<Result<smelt_session::SessionListPage, String>>,
    ),
    History(oneshot::Sender<Result<Vec<HistoryItem>, String>>),
    Rewind(usize, oneshot::Sender<Result<(), String>>),
    Shell {
        command: String,
        stdout: ShellWriter,
        stderr: ShellWriter,
        reply: oneshot::Sender<Result<Option<i32>, String>>,
    },
    Attach(mpsc::UnboundedSender<SessionEvent>),
    Close(oneshot::Sender<Result<(), String>>),
}

/// What a client sends a turn.
pub enum Prompt {
    /// Text as the user typed it: its `@path` references expand to the
    /// files they name.
    Typed(String),
    /// Content as it is.
    Content(Content),
}

impl From<Content> for Prompt {
    fn from(content: Content) -> Self {
        Self::Content(content)
    }
}

/// Which stored session a session continues.
pub enum Open {
    /// A new one.
    New,
    /// The saved session with this id.
    Resume(String),
    /// Save the current conversation and continue a separate copy.
    Fork,
}

/// What a client reads about a session.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    /// The session saves nothing once closed.
    pub ephemeral: bool,
    /// Where the session works.
    pub cwd: PathBuf,
    pub mode: String,
    /// The modes [`SessionHandle::set_mode`] takes.
    pub modes: Vec<String>,
}

/// A call the policy leaves to the user. Answer its `request_id` once.
pub use smelt_core::ConfirmRequest as ApprovalRequest;

pub use smelt_core::ConfirmChoice as ApprovalChoice;

#[derive(Debug, Clone)]
pub struct Approval {
    pub choice: ApprovalChoice,
    /// Why, for the model.
    pub message: Option<String>,
}

impl Approval {
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            choice: ApprovalChoice::No,
            message: Some(message.into()),
        }
    }
}

pub(super) type ShellWriter = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;

pub use crate::session_host::turn::TurnEnd;

/// What a session tells its client.
#[derive(Debug)]
pub enum SessionEvent {
    /// What the running turn did, or a report about work alongside it. Never
    /// a request to the host, even in a child agent's output.
    Output(EngineEvent),
    /// A call that waits until [`SessionHandle::answer`] answers it.
    Approval(ApprovalRequest),
    /// Something to tell the user.
    Notice { kind: MessageKind, body: String },
    /// The turn [`SessionHandle::send`] started ended.
    TurnEnded(TurnEnd),
}

/// Sends a session commands. Clones reach the same session, which runs until
/// one closes it or every handle is gone.
#[derive(Clone)]
pub struct SessionHandle {
    pub(super) commands: mpsc::UnboundedSender<Command>,
}

const ENDED: &str = "the session ended";

impl SessionHandle {
    /// Runs a turn on `prompt`, after the running one. It ends with
    /// [`SessionEvent::TurnEnded`].
    pub fn send(&self, prompt: impl Into<Prompt>) {
        let _ = self.commands.send(Command::Send(prompt.into()));
    }

    /// Cancels the running turn.
    pub fn cancel(&self) {
        self.control(super::TurnControl::Cancel);
    }

    /// Steer, withdraw or cancel the active turn. Idle sessions ignore turn controls.
    pub fn control(&self, control: super::TurnControl) {
        let _ = self.commands.send(Command::Control(control));
    }

    /// Answers [`SessionEvent::Approval`] `request_id`.
    pub fn answer(&self, request_id: u64, approval: Approval) {
        let _ = self.commands.send(Command::Answer {
            request_id,
            approval,
        });
    }

    /// Switches to mode `name` from the next turn.
    pub async fn set_mode(&self, name: &str) -> Result<(), String> {
        self.request(|reply| Command::SetMode(name.to_owned(), reply))
            .await?
    }

    /// Closes the stored session and continues `open` instead, once the
    /// running turn ends.
    pub async fn open(&self, open: Open) -> Result<SessionInfo, String> {
        self.request(|reply| Command::Open(open, reply)).await?
    }

    /// Remove the user prompt at `index` in `history()` and everything
    /// that follows. Like `open`, waits until the active turn ends.
    pub async fn rewind(&self, index: usize) -> Result<(), String> {
        self.request(|reply| Command::Rewind(index, reply)).await?
    }

    pub async fn info(&self) -> Result<SessionInfo, String> {
        self.request(Command::Info).await
    }

    /// Browse saved conversations without changing which one is open.
    pub async fn list(
        &self,
        query: smelt_session::SessionListQuery,
    ) -> Result<smelt_session::SessionListPage, String> {
        self.request(|reply| Command::List(query, reply)).await?
    }

    /// The model-visible history.
    pub async fn history(&self) -> Result<Vec<HistoryItem>, String> {
        self.request(Command::History).await?
    }

    /// Stream a foreground command into the supplied sinks after the running
    /// turn. Dropping the future cancels it. A signal exit has no code.
    pub async fn shell(
        &self,
        command: &str,
        stdout: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
        stderr: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) -> Result<Option<i32>, String> {
        self.request(|reply| Command::Shell {
            command: command.to_owned(),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            reply,
        })
        .await?
    }

    /// Makes this client the one the session reports to. The previous
    /// client's events end, and calls waiting for approval are asked again.
    pub async fn attach(&self) -> Result<SessionEvents, String> {
        let (events, receiver) = mpsc::unbounded_channel();
        self.commands
            .send(Command::Attach(events))
            .map_err(|_| ENDED.to_owned())?;
        Ok(SessionEvents(receiver))
    }

    /// Saves what is left, waits until it is durable, and ends the session
    /// once the running turn ends. Returns why changes were lost, if they
    /// were.
    pub async fn close(self) -> Result<(), String> {
        self.request(Command::Close).await?
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, String> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(command(reply))
            .map_err(|_| ENDED.to_owned())?;
        answer.await.map_err(|_| ENDED.to_owned())
    }
}

/// What a session reports to its client. Ends when the session ends or
/// another client attaches.
pub struct SessionEvents(pub(super) mpsc::UnboundedReceiver<SessionEvent>);

impl SessionEvents {
    pub async fn next(&mut self) -> Option<SessionEvent> {
        self.0.recv().await
    }

    /// An event the session already reported, without waiting for one.
    pub fn try_next(&mut self) -> Option<SessionEvent> {
        self.0.try_recv().ok()
    }
}
