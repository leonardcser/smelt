//! What clients, sessions and bridges send each other.
use super::{
    default_message_limit, Action, Image, SessionChange, SessionError, SubmissionId, View, Viewer,
};
use protocol::feed::{Cursor, Earlier, Place, Update, Wanted};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

/// Everything a session answers. Each variant is one `sessions/*` method, the
/// way every client reaches it: Rust, JSON-RPC and Lua.
#[derive(Clone, Debug, Serialize, Deserialize, VariantNames)]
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
    /// Send what comes after `since`, and keep sending until the caller leaves.
    Follow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<Cursor>,
        /// Send the entries before this one first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
        /// See [`Earlier::through`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        through: Option<u64>,
        /// Send the entries after this one first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
        /// Send the entries around this place first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Place>,
        /// Send the transcript of this agent too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Watched>,
        /// The caller is a UI in front of a user. The session counts on it for
        /// as long as it follows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer: Option<Viewer>,
    },
    Restart,
    Stop {
        /// End what runs and drop what the user left unsent, instead of
        /// refusing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
    },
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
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
    /// Do what a user does in a UI that shows the session.
    Act {
        action: Action,
        /// Makes a retry of the same request do nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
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
            .filter(|name| !matches!(*name, "change" | "events" | "follow"))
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

    /// Whether the answer goes on for as long as the caller listens.
    pub fn streams(&self) -> bool {
        matches!(self, Self::Events | Self::Follow { .. })
    }

    /// Whether the answer waits for work that has no time limit.
    pub fn waits_for_completion(&self) -> bool {
        matches!(
            self,
            Self::Usage { refresh: Some(_) }
                | Self::Ask { .. }
                | Self::Wait { .. }
                | Self::Run { .. }
                | Self::Act { .. }
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub session: String,
    pub operation: Operation,
    /// The session that asks, as it names itself. A label, not a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}
pub type Reply = Result<Value, SessionError>;

/// An agent whose transcript a follower gets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watched {
    /// The session of the agent.
    pub session: String,
    /// What the follower has seen of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Cursor>,
}

/// What a follower has and asks for, which decides what the session sends it
/// next. Both ends of a connection keep it.
#[derive(Clone, Debug, Default)]
pub struct Following {
    /// What it has seen.
    pub since: Option<Cursor>,
    /// The entries that it asks for.
    pub wanted: Option<Wanted>,
    /// The agent that it watches.
    pub agent: Option<Watched>,
}

impl Following {
    /// The follower says `say`. Returns whether that changes what it gets next.
    pub fn say(&mut self, say: &Say) -> bool {
        match say {
            Say::Act { .. } | Say::Forget { .. } => return false,
            Say::Earlier(_) | Say::Later { .. } | Say::At { .. } => self.wanted = say.wanted(),
            Say::Watch { agent } => {
                self.agent = agent.clone().map(|session| Watched {
                    session,
                    since: None,
                });
            }
            Say::StartOver => {
                self.since = None;
                self.wanted = None;
            }
        }
        true
    }

    /// The follower gets `update`.
    pub fn take(&mut self, update: &Update) {
        self.since = Some(update.cursor.clone());
        let page = update.page.as_ref();
        self.wanted = self.wanted.filter(|wanted| {
            let answered = page.is_some_and(|page| page.wanted.answers(wanted));
            !answered && (!update.reset || wanted.outlasts_reset())
        });
        if let (Some(watched), Some(update)) = (&mut self.agent, &update.agent) {
            if watched.session == update.session {
                watched.since = Some(update.cursor.clone());
            }
        }
    }

    /// Asks for what comes next.
    pub fn next(self, viewer: Option<Viewer>) -> Operation {
        let (mut before, mut through, mut after, mut at) = (None, None, None, None);
        match self.wanted {
            Some(Wanted::Before(earlier)) => {
                (before, through) = (Some(earlier.before), earlier.through);
            }
            Some(Wanted::After { after: known }) => after = Some(known),
            Some(Wanted::At { at: place }) => at = Some(place),
            None => {}
        }
        Operation::Follow {
            since: self.since,
            before,
            through,
            after,
            at,
            agent: self.agent,
            viewer,
        }
    }
}

/// What a follower says on the connection that shows it the session.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "say", rename_all = "snake_case")]
pub enum Say {
    /// Do what its user did. An [`Answer`] comes back once it is done, which
    /// may be after those to later ones.
    Act {
        #[serde(default)]
        id: u64,
        /// COMPAT(act-session): only sessions of 0.12 read it.
        #[serde(default)]
        session: String,
        action: Action,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Nobody waits for the answer to the request `id` any more. A call to a
    /// function stops.
    Forget { id: u64 },
    /// Send entries that come before the ones it has.
    Earlier(Earlier),
    /// Send the entries that come after this one.
    Later { after: u64 },
    /// Send the entries around this place.
    At { at: Place },
    /// Send the transcript of the agent whose session is `agent` too, from its
    /// start, in place of the one of any other.
    Watch {
        #[serde(default)]
        agent: Option<String>,
    },
    /// Send everything again.
    StartOver,
}

impl Say {
    /// The entries that it asks for.
    pub fn wanted(&self) -> Option<Wanted> {
        match self {
            Self::Earlier(earlier) => Some(Wanted::Before(*earlier)),
            Self::Later { after } => Some(Wanted::After { after: *after }),
            Self::At { at } => Some(Wanted::At { at: *at }),
            _ => None,
        }
    }
}

impl From<Wanted> for Say {
    fn from(wanted: Wanted) -> Self {
        match wanted {
            Wanted::Before(earlier) => Self::Earlier(earlier),
            Wanted::After { after } => Self::Later { after },
            Wanted::At { at } => Self::At { at },
        }
    }
}

/// What a request to follow names, of which only one can be.
pub fn wanted(before: Option<Earlier>, after: Option<u64>, at: Option<Place>) -> Option<Wanted> {
    let before = before.map(Wanted::Before);
    let after = after.map(|after| Wanted::After { after });
    at.map(|at| Wanted::At { at }).or(after).or(before)
}

/// What the function that the request `part_of` calls gives to one of its
/// callbacks, before the [`Answer`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Part {
    pub part_of: u64,
    pub part: Value,
}

/// The answer to the request with the ID `answer`, among the updates.
#[derive(Debug, Serialize, Deserialize)]
pub struct Answer {
    pub answer: u64,
    pub reply: Reply,
}

/// What a start left behind.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Started {
    /// The address of the session, as the machine that was asked sees it.
    pub session: String,
    /// The task it got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionId>,
}

impl From<crate::Started> for Started {
    fn from(started: crate::Started) -> Self {
        Self {
            session: started.session.address(),
            submission: started.task.map(|task| task.id().clone()),
        }
    }
}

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
