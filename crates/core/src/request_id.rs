//! The names of what a session asks its user.

use std::fmt;
use std::sync::LazyLock;

/// Names one request. No other process has the same names, so an answer that
/// comes too late finds nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestId {
    Tool(u64),
    Question(u64),
    Change(u64),
}

static PROCESS: LazyLock<String> = LazyLock::new(smelt_llm::random_uuid);

impl RequestId {
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.strip_prefix(PROCESS.as_str())?.strip_prefix(':')?;
        let (kind, id) = name.split_once(':')?;
        let id = id.parse().ok()?;
        match kind {
            "tool" => Some(Self::Tool(id)),
            "question" => Some(Self::Question(id)),
            "change" => Some(Self::Change(id)),
            _ => None,
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, id) = match self {
            Self::Tool(id) => ("tool", id),
            Self::Question(id) => ("question", id),
            Self::Change(id) => ("change", id),
        };
        write!(f, "{}:{kind}:{id}", *PROCESS)
    }
}
