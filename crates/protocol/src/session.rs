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
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Row {
    pub role: Role,
    pub text: String,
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

#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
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
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlError {
    UnknownSession,
    StaleTurn,
    TurnRunning,
    TurnExpired,
    UnknownTurn,
    UnknownSubmission,
    SubmissionConflict,
    ResponseTooLarge,
    /// The session runs another version of smelt.
    Unsupported,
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
            Self::Control(kind) => f.write_str(match kind {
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
            }),
            Self::Turn { turn, pause } => match pause.kind {
                Some(ModelErrorKind::Cancelled) => write!(f, "turn {turn} cancelled"),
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
