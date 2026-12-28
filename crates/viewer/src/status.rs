//! What the session last said that it is like, and what the user did since.
//!
//! The session answers an action, and tells what it is like now, in messages of
//! their own. An update may be older than the answer before it, so only the key
//! in the update tells whether it has the action.

use super::Viewer;
use smelt_control::wire::Operation;
use smelt_control::{Action, ModelInfo, SessionChange, Snapshot};
use smelt_core::host::SessionStatus;
use smelt_core::{ActiveModel, ModelAvailability};

struct Sent {
    /// How an update names it.
    key: String,
    what: What,
    /// The session answered it.
    done: bool,
    /// An update shows it.
    shown: bool,
    /// An update brought the input that it gives back.
    returned: bool,
}

/// What this UI shows of an action by itself.
pub(super) enum What {
    Change(SessionChange),
    /// The text of a message or command. The session may still decide whether it
    /// keeps it after an update came.
    Message(String),
    /// Nothing, but an update that names it shows those before it too.
    Other,
}

impl From<&Action> for What {
    fn from(action: &Action) -> Self {
        match action {
            Action::Submit { prompt, .. } => Self::Message(prompt.text.clone()),
            Action::Operation { operation } => match &**operation {
                Operation::Change(change) => Self::Change(change.clone()),
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

impl Sent {
    fn is_over(&self) -> bool {
        self.shown && (self.done || matches!(self.what, What::Change(_)))
    }
}

/// What the UI knew of an action that turns out to be undone.
#[derive(Default)]
pub(super) struct Undone {
    /// The user could not see yet that the session did it.
    pub waited: bool,
    /// The user has its input back already.
    pub returned: bool,
}

#[derive(Default)]
pub(super) struct Status {
    said: Option<Snapshot>,
    /// What no update shows yet, or may still give input back, oldest first.
    sent: Vec<Sent>,
}

impl Status {
    /// What the session last said, if it said something yet.
    pub(super) fn said(&self) -> Option<&Snapshot> {
        self.said.as_ref()
    }

    pub(super) fn sent(&mut self, key: String, what: What) {
        self.sent.push(Sent {
            key,
            what,
            done: false,
            shown: false,
            returned: false,
        });
    }

    pub(super) fn done(&mut self, key: &str) {
        if let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) {
            sent.done = true;
        }
        self.sent.retain(|sent| !sent.is_over());
    }

    /// An update brought the input that the action `key` gives back. Returns
    /// whether the user does not have it yet.
    pub(super) fn returned(&mut self, key: &str) -> bool {
        let mut sent = self.sent.iter_mut();
        let Some(sent) = sent.find(|sent| sent.key == key && !sent.done && !sent.returned) else {
            return false;
        };
        (sent.what, sent.returned) = (What::Other, true);
        true
    }

    /// The session answered that it did not do it, or gave it back.
    pub(super) fn undone(&mut self, key: &str) -> Undone {
        let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) else {
            return Undone::default();
        };
        let undone = Undone {
            waited: !sent.shown || matches!(sent.what, What::Message(_)),
            returned: sent.returned,
        };
        // An update can still name it.
        (sent.what, sent.done) = (What::Other, true);
        self.sent.retain(|sent| !sent.is_over());
        undone
    }

    /// Takes an update that names the action `last`. Returns whether anything
    /// is different now.
    pub(super) fn update(&mut self, last: Option<&str>, said: Option<Snapshot>) -> bool {
        let before = self.sent.len();
        match last {
            Some(last) => {
                let at = self.sent.iter().position(|sent| sent.key == last);
                for sent in &mut self.sent[..at.map_or(0, |at| at + 1)] {
                    sent.shown = true;
                }
                self.sent.retain(|sent| !sent.is_over());
            }
            // Its connection took none yet, so an earlier one took these.
            None => self.sent.retain(|sent| !sent.done),
        }
        let differs = said.is_some() || self.sent.len() != before;
        if said.is_some() {
            self.said = said;
        }
        differs
    }

    pub(super) fn has_message(&self) -> bool {
        let mut sent = self.sent.iter();
        sent.any(|sent| matches!(sent.what, What::Message(_)))
    }

    /// The messages that no update shows yet.
    pub(super) fn sending(&self) -> impl Iterator<Item = &str> {
        let unshown = self.sent.iter().filter(|sent| !sent.shown);
        unshown.filter_map(|sent| match &sent.what {
            What::Message(text) => Some(text.as_str()),
            What::Change(_) | What::Other => None,
        })
    }

    pub(super) fn changes(&self) -> impl Iterator<Item = &SessionChange> {
        self.sent.iter().filter_map(|sent| match &sent.what {
            What::Change(change) => Some(change),
            What::Message(_) | What::Other => None,
        })
    }
}

impl Viewer {
    /// Whether anything tells what the session is like: itself, or the one that
    /// it starts like.
    pub(super) fn is_known(&self) -> bool {
        self.status().is_some() || self.known.carried.is_some()
    }

    /// What the session is like, with what the user changed since it said so.
    /// While nothing tells, it is as `configured`. `model` finds one of this
    /// machine.
    pub fn shown_status(
        &self,
        configured: impl FnOnce() -> SessionStatus,
        model: impl Fn(&str) -> Option<ActiveModel>,
    ) -> SessionStatus {
        let carried = || Some(self.known.carried.as_ref()?.status.clone());
        let said = self.status().map(status_of);
        // What a running session did not confirm is pending.
        let runs = said.is_some();
        let mut status = said.or_else(carried).unwrap_or_else(configured);
        for change in self.known.status.changes() {
            match change {
                SessionChange::SetMode { mode } => {
                    mode.as_str().clone_into(&mut status.mode);
                    status.mode_pending = runs;
                }
                SessionChange::SetReasoning { effort } => {
                    effort.label().clone_into(&mut status.reasoning);
                    status.reasoning_pending = runs;
                }
                SessionChange::SetFastMode { enabled } => status.fast_mode = *enabled,
                // Another machine has models of its own.
                SessionChange::SetModel { model: key } if self.is_here() => {
                    if let Some(model) = model(key) {
                        status.active_model = Some(model);
                    }
                }
                _ => {}
            }
        }
        status
    }
}

/// The model of a session elsewhere, as far as showing it needs.
fn shown_model(model: &ModelInfo) -> ActiveModel {
    ActiveModel {
        key: model.key.clone(),
        provider_name: model.provider.clone(),
        model_name: model.name.clone(),
        display_name: model.display_name.clone(),
        api_base: String::new(),
        api_key_env: String::new(),
        provider_type: model.provider_type.clone(),
        config: protocol::ModelConfig {
            supports_fast_mode: Some(model.capabilities.fast_mode),
            supported_reasoning_efforts: Some(model.capabilities.reasoning_efforts.clone()),
            default_reasoning_effort: model.capabilities.default_reasoning_effort.clone(),
            ..Default::default()
        },
        catalog: protocol::ModelCatalogMetadata {
            resolved: model.resolved.clone(),
            show_in_picker: model.visible,
            ..Default::default()
        },
        availability: ModelAvailability::Available,
        agent: None,
    }
}

fn status_of(snapshot: &Snapshot) -> SessionStatus {
    SessionStatus {
        active_model: snapshot.model.as_ref().map(shown_model),
        cost: snapshot.cost_usd,
        mode: snapshot.report.session.mode.clone().unwrap_or_default(),
        mode_pending: snapshot.mode_pending,
        reasoning: snapshot.reasoning.clone(),
        reasoning_pending: snapshot.reasoning_pending,
        reasoning_cycle: snapshot.reasoning_cycle.clone(),
        fast_mode: snapshot.fast_mode,
        context_recalculating: snapshot.context.recalculating,
        context_tokens: snapshot.context.tokens,
        context_window: snapshot.context.window,
        context_stale: snapshot.context.stale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_changes() -> Status {
        let mut status = Status::default();
        for key in ["first", "second"] {
            let change = SessionChange::SetFastMode { enabled: true };
            status.sent(key.into(), What::Change(change));
        }
        status
    }

    #[test]
    fn a_change_stays_until_an_update_names_it_or_a_later_action() {
        let mut status = two_changes();
        status.done("first");
        status.done("second");
        assert!(!status.update(Some("before both"), None));
        assert_eq!(status.changes().count(), 2);
        assert!(status.update(Some("first"), None));
        assert_eq!(status.changes().count(), 1);
        assert!(status.update(Some("second"), None));
        assert!(!status.update(Some("second"), None));

        let mut status = two_changes();
        assert!(status.update(Some("second"), None));
        assert_eq!(status.changes().count(), 0);
    }

    #[test]
    fn a_new_connection_shows_the_actions_that_an_earlier_one_took() {
        let mut status = two_changes();
        status.done("first");
        assert!(status.update(None, None));
        assert_eq!(status.changes().count(), 1);
        status.undone("second");
        assert_eq!(status.changes().count(), 0);
    }

    #[test]
    fn a_message_stays_until_the_session_took_it_and_an_update_shows_it() {
        let mut status = Status::default();
        status.sent("message".into(), What::Message("text".into()));
        status.update(Some("message"), None);
        assert!(status.has_message());
        status.done("message");
        assert!(!status.has_message());

        status.sent("message".into(), What::Message("text".into()));
        status.done("message");
        assert!(status.has_message());
        status.update(Some("message"), None);
        assert!(!status.has_message());
    }

    #[test]
    fn an_update_that_names_a_cancel_shows_what_came_before_it() {
        let cancelled = |gives_back: bool| {
            let mut status = two_changes();
            status.sent("message".into(), What::Message("text".into()));
            status.done("message");
            status.sent("cancel".into(), What::Other);
            if gives_back {
                status.undone("cancel");
            } else {
                status.done("cancel");
            }
            assert!(status.has_message());
            status.update(Some("cancel"), None);
            status
        };
        for status in [cancelled(false), cancelled(true)] {
            assert!(!status.has_message());
            assert_eq!(status.changes().count(), 0);
        }
    }
}
