//! How a client reaches a [`Session`](super::Session): commands through a
//! [`SessionHandle`], what happens through [`SessionEvents`].

use std::path::PathBuf;

use super::work::Work;
use protocol::{Content, EngineEvent, HistoryItem};
use smelt_core::host::{
    SessionChange, SessionError, SubmissionState, TurnAnswer, TurnReceipt, TurnReply,
};
use smelt_core::messages::MessageKind;
use smelt_core::permissions::DirectoryAccess;
use tokio::sync::{mpsc, oneshot};

/// What a client asks of a session. All but queued work is served right away.
pub(super) enum Command {
    Queue(Work),
    /// The whole turn, or just the submission a receipt names.
    Cancel(Option<TurnReceipt>),
    Answer {
        request_id: u64,
        approval: Approval,
    },
    Change(SessionChange, oneshot::Sender<Result<(), String>>),
    Info(oneshot::Sender<SessionInfo>),
    Snapshot(oneshot::Sender<smelt_control::Snapshot>),
    Turn(
        u64,
        oneshot::Sender<Result<smelt_control::TurnRecord, SessionError>>,
    ),
    Turns(
        u64,
        usize,
        oneshot::Sender<Result<smelt_control::TurnPage, SessionError>>,
    ),
    Observe(oneshot::Sender<crate::session_host::observe::Observer>),
    Ask(String, oneshot::Sender<Result<String, String>>),
    List(
        smelt_session::SessionListQuery,
        oneshot::Sender<Result<smelt_session::SessionListPage, String>>,
    ),
    History(oneshot::Sender<Result<Vec<HistoryItem>, String>>),
    Attach(mpsc::UnboundedSender<SessionEvent>),
}

/// What a client sends a turn.
pub enum Prompt {
    /// Text as the user typed it: its `@path` references expand to the
    /// files they name.
    Typed(String),
    /// Content as it is.
    Content(Content),
    /// An event the user did not write, such as another agent's message.
    Note(protocol::HistoryNote),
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

pub(crate) type ShellWriter = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;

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

/// A single submission. Keeping its receipt does not keep the session alive.
#[derive(Clone)]
pub struct Receipt {
    turn: TurnReceipt,
    commands: mpsc::WeakUnboundedSender<Command>,
}

impl Receipt {
    pub fn state(&self) -> SubmissionState {
        self.turn.state()
    }

    pub async fn wait(&self) -> Result<TurnAnswer, SessionError> {
        self.turn.clone().wait().await
    }

    /// True means the cancellation was queued, not that the turn was interrupted.
    pub fn cancel(&self) -> bool {
        self.turn.inspect(SubmissionState::pending)
            && self
                .commands
                .upgrade()
                .is_some_and(|tx| tx.send(Command::Cancel(Some(self.turn.clone()))).is_ok())
    }
}

const ENDED: &str = "the session ended";

impl SessionHandle {
    /// The receipt follows this turn across client attachments. Dropping it
    /// does not affect execution or the normal [`SessionEvent::TurnEnded`].
    pub fn send(&self, prompt: impl Into<Prompt>) -> Receipt {
        let (reply, receipt) = TurnReply::channel();
        let work = Work::Prompt {
            prompt: prompt.into(),
            reply: Some(reply),
            from_client: true,
        };
        if let Err(mpsc::error::SendError(Command::Queue(Work::Prompt {
            reply: Some(reply),
            ..
        }))) = self.commands.send(Command::Queue(work))
        {
            reply.finish(Err(ENDED.into()));
        }
        Receipt {
            turn: receipt,
            commands: self.commands.downgrade(),
        }
    }

    /// Adds `content` to the running turn at its next model request. Once the
    /// turn ends without reading it, it starts the next one.
    pub fn steer(&self, content: impl Into<Content>) {
        let _ = self.commands.send(Command::Queue(Work::Prompt {
            prompt: Prompt::Content(content.into()),
            reply: None,
            from_client: true,
        }));
    }

    /// Cancels the running turn. An idle session ignores it.
    pub fn cancel(&self) {
        let _ = self.commands.send(Command::Cancel(None));
    }

    /// Answers [`SessionEvent::Approval`] `request_id`.
    pub fn answer(&self, request_id: u64, approval: Approval) {
        let _ = self.commands.send(Command::Answer {
            request_id,
            approval,
        });
    }

    async fn change(&self, change: SessionChange) -> Result<(), String> {
        self.request(|reply| Command::Change(change, reply)).await?
    }

    /// Switches to a registered mode from the next turn.
    pub async fn set_mode(&self, mode: protocol::AgentMode) -> Result<(), String> {
        self.change(SessionChange::SetMode { mode }).await
    }

    pub async fn set_model(&self, model: impl Into<String>) -> Result<(), String> {
        self.change(SessionChange::SetModel {
            model: model.into(),
        })
        .await
    }

    pub async fn set_reasoning(&self, effort: protocol::ReasoningEffort) -> Result<(), String> {
        self.change(SessionChange::SetReasoning { effort }).await
    }

    pub async fn set_fast_mode(&self, enabled: bool) -> Result<(), String> {
        self.change(SessionChange::SetFastMode { enabled }).await
    }

    pub async fn attach_project(&self, path: impl Into<PathBuf>) -> Result<(), String> {
        self.change(SessionChange::AttachProject { path: path.into() })
            .await
    }

    pub async fn detach_project(&self, path: impl Into<PathBuf>) -> Result<(), String> {
        self.change(SessionChange::DetachProject { path: path.into() })
            .await
    }

    pub async fn grant_directory(
        &self,
        path: impl Into<PathBuf>,
        access: DirectoryAccess,
    ) -> Result<(), String> {
        self.change(SessionChange::GrantDirectory {
            path: path.into(),
            access,
        })
        .await
    }

    pub async fn revoke_directory(&self, path: impl Into<PathBuf>) -> Result<(), String> {
        self.change(SessionChange::RevokeDirectory { path: path.into() })
            .await
    }

    /// Closes the stored session and continues `open` instead, once the
    /// running turn ends.
    pub async fn open(&self, open: Open) -> Result<SessionInfo, String> {
        self.request(|reply| Command::Queue(Work::Open(open, reply)))
            .await?
    }

    /// Remove the user prompt at `index` in `history()` and everything
    /// that follows. Like `open`, waits until the active turn ends.
    pub async fn rewind(&self, index: usize) -> Result<(), String> {
        self.request(|reply| Command::Queue(Work::Rewind(index, reply)))
            .await?
    }

    /// Inspect the live owner, including while it is running a turn.
    pub async fn snapshot(&self) -> Result<smelt_control::Snapshot, String> {
        self.request(Command::Snapshot).await
    }

    /// Read an exact completion in this opening of the conversation.
    pub async fn turn(&self, turn: u64) -> Result<smelt_control::TurnRecord, SessionError> {
        self.request(|reply| Command::Turn(turn, reply)).await?
    }

    /// Catch up after a gap in the live event stream.
    pub async fn turns(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<smelt_control::TurnPage, SessionError> {
        self.request(|reply| Command::Turns(after, limit, reply))
            .await?
    }

    /// Subscribe without replacing the primary client or taking over approvals.
    pub async fn observe(&self) -> Result<crate::session_host::observe::Observer, String> {
        self.request(Command::Observe).await
    }

    /// Ask a private text-only question about the current conversation.
    pub async fn ask(&self, question: impl Into<String>) -> Result<String, String> {
        self.request(|reply| Command::Ask(question.into(), reply))
            .await?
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
        self.request(|reply| {
            Command::Queue(Work::Shell {
                command: command.to_owned(),
                stdout: Box::new(stdout),
                stderr: Box::new(stderr),
                reply,
            })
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
        self.request(|reply| Command::Queue(Work::Close(reply)))
            .await?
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
