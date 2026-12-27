//! What sessions saved, read without anyone running them.
use crate::wire::{Operation, Reply};
use crate::SessionError;
use protocol::session::Ending;
use protocol::UsageTotal;
use serde::{Deserialize, Serialize};

/// The saved sessions of this machine. Its methods may block.
pub trait Store: Send + Sync {
    /// The exact ID of the session that `selector` names or begins.
    fn find(&self, selector: &str) -> Result<String, SessionError>;

    /// Answers what [`Operation::reads_saved`] allows. It answers
    /// [`ControlError::TurnRunning`](crate::ControlError::TurnRunning) while an
    /// owner that this process cannot reach works on what was asked for.
    fn read(&self, session: &str, operation: Operation) -> Reply;

    /// Why no process answers for `session`.
    fn silence(&self, session: &str) -> SessionError;

    /// Every session, or those that `started_by` started, newest first.
    fn list(&self, started_by: Option<&str>) -> Result<Vec<SavedSession>, SessionError>;

    /// The sessions whose conversation contains `text`.
    fn search(&self, text: &str) -> Result<Vec<Match>, SessionError>;

    /// The usage of every session, deleted ones included, oldest first.
    fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageGroup>, SessionError>;
}

/// Which calls to models to add up, and what to tell apart. By default, all of
/// them make one total.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageQuery {
    /// In milliseconds since the Unix epoch.
    pub since_ms: Option<u64>,
    /// Only the calls before this.
    pub until_ms: Option<u64>,
    pub by: Vec<UsageBy>,
}

/// What a [`UsageQuery`] tells apart. Longer times are sums of days.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageBy {
    /// Calls before yesterday may count as made in the first hour of their day.
    Hour,
    /// In UTC.
    Day,
    Provider,
    Model,
    Project,
    Session,
}

/// The calls that share everything a [`UsageQuery`] tells apart. The rest is
/// `None`, like what is unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageGroup {
    /// When the hour or the day starts.
    pub start_ms: Option<u64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Unknown once the session is deleted.
    pub project: Option<SavedProject>,
    pub session: Option<String>,
    #[serde(flatten)]
    pub total: UsageTotal,
}

/// A saved session, whether or not it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub id: String,
    pub title: Option<String>,
    pub slug: Option<String>,
    /// The start of the first user message.
    pub subtitle: Option<String>,
    pub mode: Option<String>,
    pub cwd: Option<String>,
    pub project: Option<SavedProject>,
    /// The linked worktree it ran in.
    pub worktree: Option<String>,
    /// The directory or the worktree it ran in is gone.
    pub gone: bool,
    pub parent_id: Option<String>,
    /// The session that started it, as it named itself.
    pub started_by: Option<String>,
    /// How it ended. `None` while it runs, or if that is unknown.
    #[serde(default)]
    pub ended: Option<Ending>,
    pub updated_at_ms: u64,
    pub created_at_ms: u64,
    pub size_bytes: Option<u64>,
}

/// The project a session ran in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedProject {
    pub name: String,
    /// The main checkout, or the directory itself outside Git.
    pub root: String,
}

/// A session that a search found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    pub session: String,
    /// The latest item of the history that matches.
    pub history_index: usize,
    /// Whether anything the user wrote matches.
    pub user_match: bool,
}
