//! Which session the UI shows next.

use super::asks::RequestView;
use super::{Known, Opening, Viewer};
use protocol::{AgentMode, ReasoningEffort};
use smelt_control::{Afterwards, Client, SessionChange, Start};
use smelt_core::host::SessionStatus;
use smelt_core::ActiveModel;
use std::ffi::OsString;
use std::path::PathBuf;

/// The launch flags for the sessions that a UI starts.
#[derive(Clone, Default)]
pub struct SessionFlags {
    pub all: Vec<OsString>,
    /// Only for new ones. A saved one knows itself what these choose.
    pub new: Vec<OsString>,
}

impl SessionFlags {
    pub fn for_new(&self) -> Vec<OsString> {
        [&self.all[..], &self.new[..]].concat()
    }
}

/// How a new session starts, until it says so itself.
pub(super) struct Carried {
    pub cwd: String,
    pub status: SessionStatus,
}

/// A session to show in place of the one shown now. See [`Viewer::show_next`].
pub struct Next {
    client: Client,
    opening: Opening,
    carried: Option<Carried>,
    /// What its user chose for the one before.
    choices: Vec<SessionChange>,
}

impl std::fmt::Debug for Next {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Next").field(&self.address()).finish()
    }
}

impl Next {
    fn new(client: Client, opening: Opening) -> Self {
        Self {
            client,
            opening,
            carried: None,
            choices: Vec::new(),
        }
    }

    /// The address that shows it from this machine.
    pub fn address(&self) -> String {
        self.client.address()
    }
}

impl Viewer {
    /// The address of `session`, as the shown one names it, if that is on
    /// another machine than the shown one.
    pub fn on_other_machine(&self, session: &str) -> Option<String> {
        let next = self.client.host().session(session);
        (next.host().name() != self.host()).then(|| next.address())
    }

    /// The saved or running `session` on the machine of the shown one. A preview
    /// runs it in the background, so it stays while its user looks at others.
    pub fn saved(&self, session: &str) -> Next {
        let client = self.client.host().session(session);
        let opening = match self.previews() {
            true => Opening::Start(Box::new(Start {
                resume: Some(session.to_owned()),
                ..Start::default()
            })),
            false => self.opens_again(),
        };
        Next::new(client, opening)
    }

    /// A new session with a `key`, which starts like the shown one, whose status
    /// the user sees as `status`. It stays like a saved one.
    pub fn new_session(&self, key: String, status: SessionStatus) -> Next {
        let choices = match self.is_known() {
            true => choices(&status),
            false => self.changes(),
        };
        let carried = self.cwd().map(|cwd| Carried {
            cwd: cwd.to_owned(),
            status: status.starts_over(),
        });
        let cwd = self.cwd().map(PathBuf::from);
        let host = self.client.host();
        let (client, opening) = if self.previews() {
            let start = Start {
                key: Some(key),
                cwd,
                ..Start::default()
            };
            let session = start.keyed_session().expect("it has a key");
            (host.session(&session), Opening::Start(Box::new(start)))
        } else {
            let client = host.new_session(&key);
            let flags = self.flags.for_new();
            (client, Opening::New { key, flags, cwd })
        };
        Next {
            carried,
            choices,
            ..Next::new(client, opening)
        }
    }

    /// The session of `client`, which was shown before.
    pub(super) fn back_to(&self, client: Client) -> Next {
        Next::new(client, self.opens_again())
    }

    /// How to run a session again that was shown before or is saved.
    pub(super) fn opens_again(&self) -> Opening {
        Opening::Saved {
            flags: self.flags.all.clone(),
        }
    }

    /// Shows `next` from now on, of which this UI knows nothing yet. `leaves`
    /// tells what becomes of the one before, if the user leaves it. What was sent
    /// there still gets its answer. Returns the requests that this UI showed.
    pub fn show_next(
        &mut self,
        next: Next,
        leaves: Option<Afterwards>,
    ) -> Vec<(String, RequestView)> {
        let Next {
            client,
            opening,
            carried,
            choices,
        } = next;
        self.client = client.as_user();
        self.line.show(&self.client, opening, leaves);
        self.queue_revision += 1;
        let known = Known {
            carried,
            ..Known::default()
        };
        let before = std::mem::replace(&mut self.known, known);
        for change in choices {
            self.change(change);
        }
        before.asked.into_iter().collect()
    }
}

/// The changes that make a session work as `status` says.
fn choices(status: &SessionStatus) -> Vec<SessionChange> {
    let model = status.active_model.as_ref();
    let supports_fast_mode = model.is_some_and(ActiveModel::fast_mode_supported);
    let model = model.map(|model| SessionChange::SetModel {
        model: model.key.clone(),
    });
    let mode = AgentMode::parse(&status.mode);
    let effort = ReasoningEffort::parse(&status.reasoning);
    let enabled = status.fast_mode;
    [
        // What a model supports decides about the others.
        model,
        mode.map(|mode| SessionChange::SetMode { mode }),
        effort.map(|effort| SessionChange::SetReasoning { effort }),
        (supports_fast_mode || !enabled).then_some(SessionChange::SetFastMode { enabled }),
    ]
    .into_iter()
    .flatten()
    .collect()
}
