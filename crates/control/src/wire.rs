//! What clients, sessions and bridges send each other.
use super::{
    default_message_limit, Action, Image, SessionChange, SessionError, SubmissionId, View, Viewer,
};
use protocol::feed::{Cursor, Earlier, Find, Place, Update, Wanted};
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

/// A request to follow a session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(try_from = "SubscriberFields", into = "SubscriberFields")]
pub struct Subscriber {
    pub at: Following,
    /// The caller is a UI in front of a user. The session counts on it for as
    /// long as it follows.
    pub viewer: Option<Viewer>,
}

/// A [`Subscriber`] as it is sent. A follower waits for what it asked for, so
/// whatever this version does not understand is an error.
#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SubscriberFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<Cursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    through: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<Place>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<Watched>,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewer: Option<Viewer>,
}

impl TryFrom<SubscriberFields> for Subscriber {
    type Error = &'static str;

    fn try_from(fields: SubscriberFields) -> Result<Self, Self::Error> {
        let SubscriberFields {
            since,
            before,
            through,
            after,
            at,
            agent,
            viewer,
        } = fields;
        let wanted = match (before, through, after, at) {
            (None, None, None, None) => None,
            (Some(before), through, None, None) => {
                Some(Wanted::Before(Earlier { before, through }))
            }
            (None, None, Some(after), None) => Some(Wanted::After { after }),
            (None, None, None, Some(at)) => Some(Wanted::At { at }),
            _ => return Err("expected one of before, after and at"),
        };
        let at = Following {
            since,
            wanted,
            agent,
        };
        Ok(Self { at, viewer })
    }
}

impl From<Subscriber> for SubscriberFields {
    fn from(Subscriber { at, viewer }: Subscriber) -> Self {
        let Following {
            since,
            wanted,
            agent,
        } = at;
        let fields = Self {
            since,
            agent,
            viewer,
            ..Self::default()
        };
        match wanted {
            None => fields,
            Some(Wanted::Before(Earlier { before, through })) => Self {
                before: Some(before),
                through,
                ..fields
            },
            Some(Wanted::After { after }) => Self {
                after: Some(after),
                ..fields
            },
            Some(Wanted::At { at }) => Self {
                at: Some(at),
                ..fields
            },
        }
    }
}

impl From<Following> for Subscriber {
    fn from(at: Following) -> Self {
        Self { at, viewer: None }
    }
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
    /// Nobody waits for the answer to the request `id` any more. A search and a
    /// call to a function stop.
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
    let earlier = Earlier {
        before: 9,
        through: Some(2),
    };
    let everything = [
        Wanted::before(9),
        Wanted::Before(earlier),
        Wanted::After { after: 7 },
        Wanted::At { at: Place::Start },
        Wanted::At {
            at: Place::Entry(4),
        },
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
        let follow = Operation::Follow(Subscriber { at, viewer: None });
        let sent = serde_json::json!(follow);
        let heard: Operation = serde_json::from_value(sent.clone()).unwrap();
        let Operation::Follow(Subscriber { at, .. }) = &heard else {
            panic!("{heard:?}")
        };
        assert_eq!(at.wanted, wanted);
        assert_eq!(serde_json::json!(heard), sent);
    }
}

#[test]
fn a_request_for_entries_that_this_version_does_not_understand_is_refused() {
    let follow = |fields: Value| serde_json::from_value::<Subscriber>(fields);
    for unknown in [
        serde_json::json!({"at": {"message": 3}}),
        serde_json::json!({"before": "first"}),
        serde_json::json!({"before": 3, "after": 1}),
        serde_json::json!({"through": 3}),
        serde_json::json!({"between": [1, 3]}),
    ] {
        assert!(follow(unknown.clone()).is_err(), "{unknown}");
    }
    assert!(follow(serde_json::json!({})).is_ok());
}
