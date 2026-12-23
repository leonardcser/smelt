//! Local socket contract shared by the client and the session owner.
use super::{default_message_limit, SessionChange, SessionError};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Get,
    Models,
    Providers,
    Modes,
    Permissions,
    Submissions,
    Turn {
        turn: u64,
    },
    Turns {
        #[serde(default)]
        after: u64,
        #[serde(default = "super::default_turn_limit")]
        limit: usize,
    },
    Usage {
        refresh: Option<String>,
    },
    Events,
    Restart,
    Stop,
    Messages {
        #[serde(default = "default_message_limit")]
        limit: usize,
        before: Option<String>,
    },
    Submission {
        submission: String,
    },
    Wait {
        submission: String,
    },
    Withdraw {
        submission: String,
    },
    Last,
    Commands,
    Run {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Requests,
    Send {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default)]
        wait: bool,
    },
    Ask {
        text: String,
    },
    /// Tell the model something another agent says, without a user's authority.
    Message {
        from: String,
        text: String,
    },
    Steer {
        text: String,
        turn: u64,
    },
    Cancel {
        turn: u64,
    },
    Answer {
        request: String,
        allow: bool,
        signature: String,
    },
    #[serde(untagged)]
    Change(SessionChange),
}

/// The `sessions/*` methods that name one session, each an [`Operation`].
pub const METHODS: &[&str] = &[
    "answer",
    "ask",
    "attach_project",
    "cancel",
    "commands",
    "detach_project",
    "get",
    "grant_directory",
    "last",
    "message",
    "messages",
    "models",
    "modes",
    "permissions",
    "providers",
    "requests",
    "restart",
    "revoke_directory",
    "run",
    "send",
    "set_fast_mode",
    "set_mode",
    "set_model",
    "set_reasoning",
    "steer",
    "stop",
    "submission",
    "submissions",
    "turn",
    "turns",
    "usage",
    "wait",
    "withdraw",
];

impl Operation {
    /// Whether the answer waits for work that has no time limit.
    pub fn waits_for_completion(&self) -> bool {
        matches!(
            self,
            Self::Usage { refresh: Some(_) }
                | Self::Ask { .. }
                | Self::Wait { .. }
                | Self::Send { wait: true, .. }
                | Self::Run { .. }
        )
    }
}

#[derive(Serialize, Deserialize)]
pub struct Envelope {
    pub session: String,
    pub operation: Operation,
}
pub type Reply = Result<serde_json::Value, SessionError>;
