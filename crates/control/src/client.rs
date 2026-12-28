//! A session, whichever process or machine runs it.
use super::{
    wire::{Envelope, Reply},
    Acted, Action, ModeInfo, ModelInfo, Operation, Page, Permissions, Prompt, ProviderInfo,
    Snapshot, SubmissionId, SubmissionInfo, SubmissionState, TurnAnswer, Usage, View,
};
use crate::follow::Follow;
use crate::host::Place;
use crate::local::{self, HANDOVER};
use crate::stream::{Next, Stream};
use crate::wire::Subscriber;
use crate::{ControlError, Host, SessionChange, SessionError, ViewerPresence, Watch};
use protocol::feed::Cursor;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A session, whichever process runs it on its host. Requests find it again
/// after a restart; they never reach another session. If the host has a
/// [`Store`](crate::Store), its results stay readable while nobody has it open.
#[derive(Clone)]
pub struct Client {
    host: Host,
    session: String,
    from: Option<String>,
    /// It asks as the user in front of a UI, whom control does not limit.
    as_user: bool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("session", &self.address())
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub desc: Option<String>,
    pub args: Vec<String>,
    pub busy: String,
    pub headless: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Request {
    Tool {
        request: String,
        tool: String,
        args: std::collections::HashMap<String, Value>,
        provider: Option<String>,
        access: protocol::Access,
    },
    Change {
        request: String,
        operation: Value,
    },
}

impl Request {
    pub fn id(&self) -> &str {
        match self {
            Self::Tool { request, .. } | Self::Change { request, .. } => request,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Decision {
    Accepted { accepted: bool },
    Pending(Request),
}

/// One submission to one session. Dropping this or a waiter never cancels work.
#[derive(Clone, Debug)]
pub struct Receipt {
    client: Client,
    admission: Submission,
}

impl Receipt {
    pub fn id(&self) -> &SubmissionId {
        &self.admission.submission
    }
    pub fn acknowledgement(&self) -> &Submission {
        &self.admission
    }
    pub fn session(&self) -> &str {
        self.client.session()
    }
    pub async fn state(&self) -> Result<SubmissionState, SessionError> {
        self.client.submission(self.id().as_str()).await
    }
    pub async fn wait(&self) -> Result<TurnAnswer, SessionError> {
        self.client.wait(self.id().as_str()).await
    }
    pub async fn cancel(&self) -> Result<Decision, SessionError> {
        self.client.withdraw(self.id().as_str()).await
    }
}

/// The exact identity is never the caller's reusable retry key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Submission {
    pub submission: SubmissionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub accepted: bool,
}

/// Names one request, whichever process of whichever machine sends it.
pub(crate) fn request_key() -> String {
    static SENT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        now.unwrap_or_default().as_nanos(),
        SENT.fetch_add(1, Ordering::Relaxed)
    )
}

impl Client {
    pub(crate) fn on(host: Host, session: impl Into<String>) -> Self {
        Self {
            host,
            session: session.into(),
            from: None,
            as_user: false,
        }
    }

    /// Where the session lives. [`Host::session`] reaches others there.
    pub fn host(&self) -> &Host {
        &self.host
    }

    /// The ID that its host knows the session by.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The session as the host this client came from names it.
    pub fn address(&self) -> String {
        self.host.address(&self.session)
    }

    /// Name the session that asks. Submissions keep the name as a label.
    pub fn from_session(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Ask with the authority of the user in front of a UI that shows the
    /// session. Control limits other programs, not them.
    pub fn as_user(mut self) -> Self {
        self.as_user = true;
        self
    }

    pub async fn status(&self) -> Result<Snapshot, SessionError> {
        self.invoke(Operation::Get).await
    }
    pub async fn models(&self) -> Result<Vec<ModelInfo>, SessionError> {
        self.invoke(Operation::Models).await
    }
    pub async fn modes(&self) -> Result<Vec<ModeInfo>, SessionError> {
        self.invoke(Operation::Modes).await
    }
    pub async fn providers(&self) -> Result<Vec<ProviderInfo>, SessionError> {
        self.invoke(Operation::Providers).await
    }
    pub async fn usage(&self, refresh: Option<String>) -> Result<Usage, SessionError> {
        self.invoke(Operation::Usage { refresh }).await
    }
    pub async fn permissions(&self) -> Result<Permissions, SessionError> {
        self.invoke(Operation::Permissions).await
    }
    pub async fn submissions(&self) -> Result<Vec<SubmissionInfo>, SessionError> {
        self.invoke(Operation::Submissions).await
    }
    /// Read a finished turn, regardless of which frontend started it.
    pub async fn turn(&self, turn: u64) -> Result<crate::TurnRecord, SessionError> {
        self.invoke(Operation::Turn { turn }).await
    }
    /// Reconcile after a disconnect. Check `expired_through` before advancing.
    pub async fn turns(&self, after: u64, limit: usize) -> Result<crate::TurnPage, SessionError> {
        self.invoke(Operation::Turns { after, limit }).await
    }
    /// End the session, unless it works or its user has something open.
    pub async fn stop(&self) -> Result<Decision, SessionError> {
        self.invoke(Operation::Stop { now: false }).await
    }
    /// End the session whatever it does. What is saved stays.
    pub async fn stop_now(&self) -> Result<Decision, SessionError> {
        self.invoke(Operation::Stop { now: true }).await
    }
    pub async fn restart(&self) -> Result<Decision, SessionError> {
        self.invoke(Operation::Restart).await
    }

    pub fn watch(&self) -> Watch {
        self.host.watch().only(&self.session)
    }

    /// Everything the session shows, and then each change to it. With the
    /// cursor of an earlier update, only what came after it.
    pub async fn follow(&self, since: Option<Cursor>) -> Result<Follow, SessionError> {
        let follower = Subscriber {
            since,
            ..Subscriber::default()
        };
        Follow::open(self.clone(), follower).await
    }

    /// The same for the UI `viewer`, which the session counts on until this
    /// is dropped.
    pub fn show(&self, viewer: ViewerPresence) -> Follow {
        Follow::new(self.clone(), Some(viewer))
    }

    pub(crate) async fn updates(&self, follower: Subscriber) -> Result<Stream, SessionError> {
        self.stream(Operation::Follow(follower)).await
    }

    pub async fn events(&self) -> Result<EventStream, SessionError> {
        Ok(EventStream {
            session: self.address(),
            stream: self.stream(Operation::Events).await?,
        })
    }

    async fn stream(&self, operation: Operation) -> Result<Stream, SessionError> {
        let envelope = self.envelope(operation);
        match &self.host.0 {
            Place::Here(local) => {
                let (_, connection) = local::live(&local.here, envelope).await?;
                Ok(Stream::Socket(connection))
            }
            Place::Door(_) => Err("a sandboxed command cannot follow a session".into()),
            Place::Remote(remote) => remote.stream(envelope).await,
        }
    }

    fn envelope(&self, operation: Operation) -> Envelope {
        let limited = !operation.streams() && !matches!(operation, Operation::Act { .. });
        let operation = if self.as_user && limited {
            let operation = Box::new(operation);
            Operation::Act {
                action: Action::Operation { operation },
                key: None,
            }
        } else {
            operation
        };
        Envelope {
            session: self.session.clone(),
            operation,
            from: self.from.clone(),
        }
    }

    /// Run one operation, however the session can answer it now.
    pub async fn call(&self, operation: Operation) -> Reply {
        let message = matches!(operation, Operation::Message { .. });
        let envelope = self.envelope(operation);
        let reply = match &self.host.0 {
            Place::Here(local) => local::call(&local.here, envelope).await,
            Place::Door(door) => door.call(envelope).await,
            Place::Remote(remote) => remote.call(envelope).await,
        }?;
        if message && reply["accepted"] == true {
            if let (Some(observe), Some(from)) = (&self.host.1.sent, &self.from) {
                observe(from, &self.session);
            }
        }
        Ok(reply)
    }

    async fn invoke<T: serde::de::DeserializeOwned>(
        &self,
        operation: Operation,
    ) -> Result<T, SessionError> {
        serde_json::from_value(self.call(operation).await?)
            .map_err(|e| SessionError::Message(format!("invalid session response: {e}")))
    }

    pub async fn messages(
        &self,
        view: View,
        limit: usize,
        before: Option<String>,
    ) -> Result<Page, SessionError> {
        self.invoke(Operation::Messages {
            view,
            limit,
            before,
        })
        .await
    }
    pub async fn last(&self) -> Result<Option<String>, SessionError> {
        self.invoke(Operation::Last).await
    }
    pub async fn ask(&self, text: impl Into<String>) -> Result<String, SessionError> {
        self.invoke(Operation::Ask { text: text.into() }).await
    }
    /// Do what a user does in a UI that shows the session.
    ///
    /// A request that lost its connection goes out again. The session does it
    /// once. A UI uses [`Follow::handle`], which keeps the order.
    pub async fn act(&self, action: Action) -> Result<Acted, SessionError> {
        let repeats = !matches!(action, Action::Call { .. });
        let key = Some(request_key()).filter(|_| repeats);
        let deadline = tokio::time::Instant::now() + HANDOVER;
        loop {
            let (action, key) = (action.clone(), key.clone());
            match self.invoke(Operation::Act { action, key }).await {
                Err(SessionError::Control(
                    ControlError::Disconnected | ControlError::UnknownSession,
                )) if repeats && tokio::time::Instant::now() < deadline => {}
                reply => return reply,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Tell the model what the agent `from` says. It reads the message in the
    /// running turn or starts one, and knows it does not come from the user.
    pub async fn message(
        &self,
        from: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Message {
            from: from.into(),
            text: text.into(),
        })
        .await
    }
    /// Wait only for admission, not for the turn to finish.
    pub async fn submit(&self, prompt: impl Into<Prompt>) -> Result<Receipt, SessionError> {
        self.admit(prompt.into(), None).await
    }

    /// Retrying the same key and prompt returns the same receipt while retained.
    pub async fn submit_keyed(
        &self,
        prompt: impl Into<Prompt>,
        key: impl Into<String>,
    ) -> Result<Receipt, SessionError> {
        self.admit(prompt.into(), Some(key.into())).await
    }

    async fn admit(&self, prompt: Prompt, key: Option<String>) -> Result<Receipt, SessionError> {
        let Prompt { text, images, .. } = prompt;
        let admission = self.invoke(Operation::Send { text, images, key });
        let admission = admission.await?;
        Ok(Receipt {
            client: self.clone(),
            admission,
        })
    }

    /// Follow an earlier submission without sending another prompt.
    pub fn receipt(&self, id: SubmissionId) -> Receipt {
        Receipt {
            client: self.clone(),
            admission: Submission {
                submission: id,
                key: None,
                accepted: true,
            },
        }
    }
    /// Submit `prompt` and wait for its answer.
    pub async fn send(&self, prompt: impl Into<Prompt>) -> Result<TurnAnswer, SessionError> {
        self.submit(prompt).await?.wait().await
    }
    pub async fn submission(&self, id: &str) -> Result<SubmissionState, SessionError> {
        self.invoke(Operation::Submission {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn wait(&self, id: &str) -> Result<TurnAnswer, SessionError> {
        self.invoke(Operation::Wait {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn withdraw(&self, id: &str) -> Result<Decision, SessionError> {
        self.invoke(Operation::Withdraw {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn steer(
        &self,
        turn: u64,
        text: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Steer {
            turn,
            text: text.into(),
        })
        .await
    }
    pub async fn cancel(&self, turn: u64) -> Result<Decision, SessionError> {
        self.invoke(Operation::Cancel { turn }).await
    }
    pub async fn commands(&self) -> Result<Vec<CommandInfo>, SessionError> {
        self.invoke(Operation::Commands).await
    }
    pub async fn run(&self, command: String, args: Vec<String>) -> Result<Decision, SessionError> {
        self.invoke(Operation::Run { command, args }).await
    }
    pub async fn change(&self, change: SessionChange) -> Result<Decision, SessionError> {
        self.invoke(Operation::Change(change)).await
    }
    pub async fn requests(&self) -> Result<Vec<Request>, SessionError> {
        self.invoke(Operation::Requests).await
    }
    /// Decide the request with ID `request`. The approver makes `signature`
    /// with [`sign`](super::sign), so its key can stay on another machine.
    pub async fn answer(
        &self,
        request: impl Into<String>,
        allow: bool,
        signature: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Answer {
            request: request.into(),
            allow,
            signature: signature.into(),
        })
        .await
    }
}

pub struct EventStream {
    session: String,
    stream: Stream,
}

impl EventStream {
    pub async fn next(&mut self) -> Result<Option<super::LiveEvent>, String> {
        loop {
            let value = match self.stream.next().await.map_err(|e| e.to_string())? {
                Next::Value(value) => value,
                Next::Lost if matches!(self.stream, Stream::Remote(_)) => {
                    return Err("connection to the machine of the session lost".into())
                }
                Next::Lost | Next::Gone => return Ok(None),
                Next::Answer { .. } | Next::Part { .. } => continue,
            };
            // A newer owner may report events this version does not know.
            if let Ok(event) = serde_json::from_value::<super::Event>(value) {
                return Ok(Some(super::LiveEvent {
                    session: self.session.clone(),
                    event,
                }));
            }
        }
    }
}
