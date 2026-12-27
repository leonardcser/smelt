//! Session values shared by owners, observers and clients. No I/O or policy.
use crate::{AgentMode, ModelErrorKind, ReasoningEffort};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicReason {
    Permission,
    Question,
    TurnComplete,
    Error,
    Auth,
    Setup,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    /// Only in [`View::Full`].
    Tool,
}

/// Which part of a conversation a read returns. No view holds notes meant only
/// for the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, strum::EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum View {
    /// What the user typed and the assistant answered.
    #[default]
    Display,
    /// The same rows with user input as the model read it, such as the prompt
    /// a command expanded to.
    Content,
    /// [`Self::Content`] with reasoning, tool calls and their results.
    Full,
}

impl View {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub role: Role,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRow>,
    /// The call a tool row answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRow {
    pub id: String,
    pub name: String,
    /// JSON.
    pub arguments: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub rows: Vec<Row>,
    /// Pass back unchanged to read older rows. None means the start was reached.
    pub before: Option<String>,
    /// One source item exceeded the byte budget and was skipped to make progress.
    pub skipped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryAccess {
    Read,
    Write,
}

impl DirectoryAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, strum::VariantNames)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
#[strum(serialize_all = "snake_case")]
pub enum SessionChange {
    SetModel {
        model: String,
    },
    SetReasoning {
        effort: ReasoningEffort,
    },
    SetFastMode {
        enabled: bool,
    },
    SetMode {
        mode: AgentMode,
    },
    AttachProject {
        path: PathBuf,
    },
    DetachProject {
        path: PathBuf,
    },
    GrantDirectory {
        path: PathBuf,
        access: DirectoryAccess,
    },
    RevokeDirectory {
        path: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnPause {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ModelErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

/// Only a submission that started has a turn ID and a terminal cause.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionError {
    Message(String),
    Control(ControlError),
    Turn {
        turn: u64,
        #[serde(flatten)]
        pause: TurnPause,
        /// Unknown for a turn that made way for another message or a restart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancelled_by: Option<Actor>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlError {
    UnknownSession,
    /// The session is saved, but no process runs it.
    NotRunning {
        /// Unknown if an older smelt ran it last, or none ever did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended: Option<Ending>,
    },
    StaleTurn,
    TurnRunning,
    TurnExpired,
    UnknownTurn,
    UnknownSubmission,
    SubmissionConflict,
    ResponseTooLarge,
    /// The session runs another version of smelt.
    Unsupported,
    /// The session runs a smelt from before other terminals could show it.
    Outdated,
    /// The owner ended before it answered.
    Disconnected,
}

/// How a session ended. A restart does not end it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ending {
    pub at_ms: u64,
    #[serde(flatten)]
    pub how: EndedHow,
}

/// Who stopped a session or its turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// In a UI that showed the session.
    User,
    /// Another session, as it named itself. A label, not proof.
    Session {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// A program that named no session, such as `smelt session stop` in a shell.
    Program,
    /// The session itself.
    Itself,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub enum EndedHow {
    /// It was told to end.
    Stopped {
        by: Actor,
    },
    /// Its user left, and it had nothing left to do.
    Left,
    /// It went unused for as long as it may.
    Idle,
    /// The UI that it waited for did not come back.
    Disconnected,
    /// It did the one thing it was started for.
    Done,
    Failed,
    /// A signal ended its process.
    Signal,
    /// Another process was to go on with it.
    Restarting,
    /// Its process was gone without a word, some time after it saved last.
    Crashed,
}

impl EndedHow {
    /// Who stopped what still ran in it. A restart does not say who asked.
    pub fn by(&self) -> Option<Actor> {
        match self {
            Self::Stopped { by } => Some(by.clone()),
            Self::Left => Some(Actor::User),
            Self::Restarting => None,
            _ => Some(Actor::Itself),
        }
    }
}

impl std::fmt::Display for Actor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::User => f.write_str("the user"),
            Self::Session { id, title: None } => write!(f, "session {id}"),
            Self::Session {
                id,
                title: Some(title),
            } => write!(f, "session {id} \"{title}\""),
            Self::Program => f.write_str("a command outside smelt"),
            Self::Itself => f.write_str("the session itself"),
        }
    }
}

impl std::fmt::Display for EndedHow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stopped { by: Actor::User } => "the user closed it",
            Self::Stopped { by: Actor::Itself } => "it ended itself",
            Self::Stopped { by } => return write!(f, "{by} stopped it"),
            Self::Left => "the user left it",
            Self::Idle => "it went unused for too long",
            Self::Disconnected => "its terminal did not come back",
            Self::Done => "it finished its task",
            Self::Failed => "it failed",
            Self::Signal => "a signal ended its process",
            Self::Restarting => "it was about to restart",
            Self::Crashed => "its process crashed or was killed",
        })
    }
}

/// How long before `now_ms` something happened, for a person to read.
fn ago(at_ms: u64, now_ms: u64) -> String {
    let minutes = now_ms.saturating_sub(at_ms) / 60_000;
    let (count, unit) = match minutes {
        0 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

impl From<ControlError> for SessionError {
    fn from(kind: ControlError) -> Self {
        Self::Control(kind)
    }
}
impl std::error::Error for SessionError {}
impl SessionError {
    pub fn details(&self) -> Option<serde_json::Value> {
        match self {
            Self::Message(_) => None,
            Self::Control(_) | Self::Turn { .. } => Some(serde_json::json!(self)),
        }
    }
}
impl From<String> for SessionError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}
impl From<&str> for SessionError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}
impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Control(ControlError::NotRunning { ended: None }) => {
                f.write_str("the session is saved but not running")
            }
            Self::Control(ControlError::NotRunning { ended: Some(ended) }) => {
                let now = crate::clock::unix_ms(std::time::SystemTime::now());
                write!(
                    f,
                    "the session is saved but not running: {}, {}",
                    ended.how,
                    ago(ended.at_ms, now)
                )?;
                match ended.how.by() {
                    Some(Actor::User) => f.write_str("; resume it only if the user asks"),
                    _ => Ok(()),
                }
            }
            Self::Control(kind) => f.write_str(match kind {
                ControlError::NotRunning { .. } => unreachable!("handled above"),
                ControlError::UnknownSession => "no live session with this ID accepts control",
                ControlError::StaleTurn => "turn is no longer active",
                ControlError::TurnRunning => "turn has not finished",
                ControlError::TurnExpired => "turn is outside the retention window",
                ControlError::UnknownTurn => "unknown turn",
                ControlError::UnknownSubmission => "unknown or expired submission",
                ControlError::SubmissionConflict => "retry key already used for different text",
                ControlError::ResponseTooLarge => "session response exceeds the frame limit",
                ControlError::Unsupported => {
                    "the session's smelt version does not support this request"
                }
                ControlError::Outdated => {
                    "the session runs an older smelt; restart it in its own terminal"
                }
                ControlError::Disconnected => "session disconnected; outcome unknown",
            }),
            Self::Turn {
                turn,
                pause,
                cancelled_by,
            } => match pause.kind {
                Some(ModelErrorKind::Cancelled) => match cancelled_by {
                    Some(by) => write!(f, "turn {turn} cancelled by {by}"),
                    None => write!(f, "turn {turn} cancelled"),
                },
                Some(kind) => write!(f, "turn {turn} failed: {}", kind.as_str()),
                None => write!(f, "turn {turn} failed"),
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnAnswer {
    pub turn: u64,
    pub text: Option<String>,
    /// The turn completed, but a rewind removed its answer from the history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_omitted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SubmissionState {
    Queued,
    Preparing,
    Running { turn: u64 },
    Complete(TurnAnswer),
    Failed { error: SessionError },
    Withdrawn,
}
impl SubmissionState {
    pub fn pending(&self) -> bool {
        matches!(self, Self::Queued | Self::Preparing | Self::Running { .. })
    }

    /// What someone waiting for the submission hears once it settled.
    pub fn result(self) -> Option<Result<TurnAnswer, SessionError>> {
        Some(match self {
            Self::Complete(answer) => Ok(answer),
            Self::Failed { error } => Err(error),
            Self::Withdrawn => Err("submission withdrawn or cancelled".into()),
            Self::Queued | Self::Preparing | Self::Running { .. } => return None,
        })
    }
}

/// An identity the session issued, distinct from a caller's retry key.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SubmissionId(String);

impl SubmissionId {
    pub fn new(random: u64) -> Self {
        Self(format!("sub_{random:016x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SubmissionId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        // Never bind a receipt to a caller-chosen name, even on restore.
        if !id
            .strip_prefix("sub_")
            .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("expected a submission ID the session issued, not a retry key");
        }
        Ok(Self(id))
    }
}

impl Page {
    /// The text of the newest assistant row.
    pub fn last_answer(self) -> Option<String> {
        let mut newest_first = self.rows.into_iter().rev();
        newest_first
            .find(|row| row.role == Role::Assistant)
            .map(|row| row.text)
    }
}

/// One submission in a listing.
#[derive(Debug, Serialize, Deserialize)]
pub struct SubmissionInfo {
    pub submission: SubmissionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The session that sent it, as it named itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub state: String,
    pub turn: Option<u64>,
}

/// How many turns a session keeps the results of.
pub const MAX_TURNS: usize = 128;

/// The same completion is reported by live events and catch-up reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSummary {
    pub turn: u64,
    pub outcome: Outcome,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause: Option<TurnPause>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnRecord {
    #[serde(flatten)]
    pub summary: TurnSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_by: Option<Actor>,
    pub text: Option<String>,
    pub text_omitted: bool,
}

/// Oldest first. Continue after the last returned turn, not a wall clock.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnPage {
    pub turns: Vec<TurnSummary>,
    pub more: bool,
    pub expired_through: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Complete,
    Cancelled,
    Failed,
}

impl Outcome {
    pub fn is_interrupted(self) -> bool {
        !matches!(self, Self::Complete)
    }
}
