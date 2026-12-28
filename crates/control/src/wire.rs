//! What clients, sessions and bridges send each other.
use super::{
    default_message_limit, Action, Image, SessionChange, SessionError, SubmissionId, View,
    ViewerPresence,
};
use protocol::feed::{Cursor, Find, Update, Wanted};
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
    /// Send what comes next, and keep sending until the caller leaves.
    Follow(Subscriber),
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
    /// The next entry of the transcript that may show some text.
    FindEntry(Find),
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

    /// Whether it changes nothing, so it can run again when the answer is lost.
    pub fn only_reads(&self) -> bool {
        self.reads_saved() || matches!(self, Self::FindEntry(_))
    }

    /// Whether the session gets something to work on.
    pub fn gives_work(&self) -> bool {
        matches!(self, Self::Send { .. })
    }

    /// Whether the answer goes on for as long as the caller listens.
    pub fn streams(&self) -> bool {
        matches!(self, Self::Events | Self::Follow(_))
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
    /// The entries that it asks for, which come first.
    pub wanted: Option<Wanted>,
    /// The agent that it watches.
    pub agent: Option<Watched>,
}

/// A request to follow a session. The follower waits for what it asks for, so
/// whatever this version does not understand is an error.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Subscriber {
    /// What it has seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<Cursor>,
    /// The entries that it asks for, which come first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wanted: Option<Wanted>,
    /// The agent that it watches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<Watched>,
    /// The caller is a UI in front of a user. The session counts on it for as
    /// long as it follows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer: Option<ViewerPresence>,
}

impl Subscriber {
    pub fn new(at: Following, viewer: Option<ViewerPresence>) -> Self {
        Self {
            since: at.since,
            wanted: at.wanted,
            agent: at.agent,
            viewer,
        }
    }

    /// What it has and asks for, and the UI that it is, if it is one.
    pub fn split(self) -> (Following, Option<ViewerPresence>) {
        let at = Following {
            since: self.since,
            wanted: self.wanted,
            agent: self.agent,
        };
        (at, self.viewer)
    }
}

impl Following {
    /// The follower says `say`. Returns whether that changes what it gets next.
    pub fn say(&mut self, say: &Say) -> bool {
        match say {
            Say::Act { .. } | Say::Forget { .. } => return false,
            Say::Page { wanted } => self.wanted = Some(*wanted),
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
            let answered = page.is_some_and(|page| page.wanted == *wanted);
            !answered && (!update.reset || wanted.outlasts_reset())
        });
        if let (Some(watched), Some(update)) = (&mut self.agent, &update.agent) {
            if watched.session == update.session {
                watched.since = Some(update.cursor.clone());
            }
        }
    }
}

/// What a follower says on the connection that shows it the session.
#[derive(Clone, Debug, Serialize, Deserialize, VariantNames)]
#[serde(tag = "say", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Say {
    /// Do what its user did. An [`Answer`] comes back once it is done, which
    /// may be after those to later ones.
    Act {
        #[serde(default)]
        id: u64,
        action: Action,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Nobody waits for the answer to the request `id` any more. A search and a
    /// call to a function stop.
    Forget { id: u64 },
    /// Send these entries, in place of any others that it still waits for.
    Page { wanted: Wanted },
    /// Send the transcript of the agent whose session is `agent` too, from its
    /// start, in place of the one of any other.
    Watch {
        #[serde(default)]
        agent: Option<String>,
    },
    /// Send everything again.
    StartOver,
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

#[test]
fn a_request_to_follow_keeps_everything_that_a_follower_asks_for() {
    use protocol::feed::Place;
    let everything = [
        Wanted::Before(9),
        Wanted::After(7),
        Wanted::At(Place::Start),
        Wanted::At(Place::Entry(4)),
    ];
    for wanted in everything.map(Some).into_iter().chain([None]) {
        let at = Following {
            since: Some(Cursor("1.2".into())),
            wanted,
            agent: Some(Watched {
                session: "agent".into(),
                since: None,
            }),
        };
        let follow = Operation::Follow(Subscriber::new(at, None));
        let sent = serde_json::json!(follow);
        let heard: Operation = serde_json::from_value(sent.clone()).unwrap();
        let Operation::Follow(follower) = &heard else {
            panic!("{heard:?}")
        };
        assert_eq!(follower.wanted, wanted);
        assert_eq!(serde_json::json!(heard), sent);
    }
}

#[test]
fn a_request_for_entries_that_this_version_does_not_understand_is_refused() {
    let follow = |fields: Value| serde_json::from_value::<Subscriber>(fields);
    for unknown in [
        serde_json::json!({"wanted": {"at": {"message": 3}}}),
        serde_json::json!({"wanted": {"before": "first"}}),
        serde_json::json!({"wanted": {"before": 3, "after": 1}}),
        serde_json::json!({"wanted": {"between": [1, 3]}}),
        serde_json::json!({"before": 3}),
    ] {
        assert!(follow(unknown.clone()).is_err(), "{unknown}");
    }
    assert!(follow(serde_json::json!({})).is_ok());
}
