//! What a session waits for its user to decide.
//!
//! Every request is plain data, so any UI can show it. The first answer
//! settles it, and it leaves the feed's `requests` for everyone.
use crate::{Access, StyledLines};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ask {
    /// May the agent call this tool? The answer is an [`Approval`].
    Tool {
        request: String,
        call: Box<ToolRequest>,
    },
    /// A program wants to change the session, and its approver decides.
    Change { request: String, operation: Value },
    /// A question of a tool or plugin. A UI that does not know `name` can show
    /// `data` as it is. The answer is whatever the name calls for, or null
    /// when the user dismisses it.
    Question {
        request: String,
        name: String,
        data: Value,
    },
}

/// A tool call that waits for the user.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolRequest {
    /// The entry of the transcript that shows the call has the same ID.
    #[serde(default)]
    pub call_id: String,
    pub tool: String,
    pub summary: StyledLines,
    pub args: HashMap<String, Value>,
    /// The access the call needs; allowing the tool for this session approves
    /// it up to this one.
    pub access: Access,
    /// The path the call touches that needs the most access, for display.
    pub path: Option<String>,
    /// `read` or `write`: what the call does to `path`.
    pub intent: Option<String>,
    /// An `ask` rule protects `path`.
    pub protected: bool,
    /// The directory that can be allowed for this session, for display.
    pub scope: Option<String>,
    /// What the call would do, as a smelt layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
}

/// The answer to an [`Ask::Tool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub choice: ConfirmChoice,
    /// What to tell the model. A denial without it also stops the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Approval {
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            choice: ConfirmChoice::No,
            message: Some(message.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmChoice {
    /// Run this call.
    Yes,
    /// Block this call.
    No,
    /// Run this call, and let the tool run at up to this call's access
    /// without asking until the session ends.
    Session,
    /// Run this call, and let calls beneath its path run at up to this
    /// call's access without asking until the session ends.
    SessionPath,
}

impl ConfirmChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Session => "session",
            Self::SessionPath => "session_path",
        }
    }

    pub fn parse(choice: &str) -> Option<Self> {
        [Self::Yes, Self::No, Self::Session, Self::SessionPath]
            .into_iter()
            .find(|known| known.as_str() == choice)
    }
}

impl Ask {
    pub fn request(&self) -> &str {
        match self {
            Self::Tool { request, .. }
            | Self::Change { request, .. }
            | Self::Question { request, .. } => request,
        }
    }
}
