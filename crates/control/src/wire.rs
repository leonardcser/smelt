//! Local socket contract shared by the client and the session owner.
use super::{default_message_limit, SessionChange, SessionError, View};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

/// Everything a session answers. Each variant is one `sessions/*` method, the
/// way every client reaches it: Rust, JSON-RPC and Lua.
#[derive(Clone, Serialize, Deserialize, VariantNames)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
#[strum(serialize_all = "snake_case")]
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
    /// Show the session in the caller's terminal, which follows the answer.
    #[cfg(unix)]
    Attach(crate::window::Attach),
    Restart,
    Stop,
    Messages {
        #[serde(default = "default_message_limit")]
        limit: usize,
        before: Option<String>,
        #[serde(default, skip_serializing_if = "View::is_default")]
        view: View,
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

impl Operation {
    /// The `sessions/*` methods that name one session and answer once.
    pub fn methods() -> impl Iterator<Item = &'static str> {
        Self::VARIANTS
            .iter()
            .chain(SessionChange::VARIANTS)
            .copied()
            // Changes are methods of their own. The others keep the connection.
            .filter(|name| !matches!(*name, "change" | "events" | "attach"))
    }

    /// The operation `method` names, or `None` for an unknown one.
    pub fn parse(method: &str, mut params: Value) -> Option<Result<Self, String>> {
        let method = Self::methods().find(|name| *name == method)?;
        Some(match params.as_object_mut() {
            Some(fields) => {
                fields.insert("method".into(), method.into());
                serde_json::from_value(params).map_err(|error| error.to_string())
            }
            None => Err("expected parameters".into()),
        })
    }

    /// Whether what a session saved can answer, without anyone running it.
    pub fn reads_saved(&self) -> bool {
        matches!(
            self,
            Self::Messages { .. }
                | Self::Last
                | Self::Turn { .. }
                | Self::Turns { .. }
                | Self::Submission { .. }
                | Self::Submissions
                | Self::Wait { .. }
        )
    }

    /// Whether the session gets something to work on.
    pub fn gives_work(&self) -> bool {
        matches!(self, Self::Send { .. })
    }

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
    /// The session that asks, as it names itself. A label, not a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}
pub type Reply = Result<Value, SessionError>;

#[test]
fn every_change_is_a_method_and_parses_like_one() {
    let methods: Vec<_> = Operation::methods().collect();
    assert!(methods.contains(&"send") && methods.contains(&"set_mode"));
    let change = Operation::parse("set_mode", serde_json::json!({"mode": "read"}));
    assert!(matches!(change, Some(Ok(Operation::Change(_)))));
    assert!(matches!(
        Operation::parse("get", serde_json::json!({})),
        Some(Ok(Operation::Get))
    ));
    let unknown_field = serde_json::json!({"text": "hi", "nope": 1});
    assert!(matches!(
        Operation::parse("send", unknown_field),
        Some(Err(_))
    ));
    assert!(Operation::parse("events", serde_json::json!({})).is_none());
}
