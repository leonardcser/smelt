//! What the session last said that it is like, and what the user did since.
//!
//! The session answers an action, and tells what it is like now, in messages of
//! their own. An update may be older than the answer before it, so only the key
//! in the update tells whether it has the action.

use super::Viewer;
use smelt_control::wire::Operation;
use smelt_control::{Action, ModelInfo, Prompt, Queued, SessionChange, Snapshot};
use smelt_core::commands::{parse_command_line, session_command_line, ParsedCommand};
use smelt_core::host::{Queues, SessionStatus};
use smelt_core::lua::CommandBusyBehavior;
use smelt_core::typed::{self, Submission};
use smelt_core::{ActiveModel, ModelAvailability};
use smelt_kernel::queue::QueueStage;
use smelt_transcript::transcript_model::Block;
use std::time::SystemTime;

struct Sent {
    /// How an update names it.
    key: String,
    /// Its place among everything that the user sent.
    number: u64,
    what: What,
    /// The session did it.
    done: bool,
    /// An update shows it.
    shown: bool,
}

/// What this UI shows of an action by itself.
pub(super) enum What {
    Change(SessionChange),
    /// The session may still decide whether it keeps the message after an
    /// update came.
    Message(Lands),
    /// Nothing, but an update that names it shows those before it too.
    Other,
}

/// Where the session puts what the user sends, as far as this UI knows.
pub(super) enum Lands {
    /// It waits for the session to start, which then decides.
    Start(Queued),
    Queue(Queued),
    /// It starts, and this block joins the transcript.
    Transcript(Box<Block>),
    /// It is a command, and only the session knows what comes of it.
    Command,
}

impl Sent {
    fn is_over(&self) -> bool {
        self.shown && (self.done || !matches!(self.what, What::Message(_)))
    }
}

#[derive(Default)]
pub(super) struct Status {
    said: Option<Snapshot>,
    /// What no update shows yet, oldest first.
    sent: Vec<Sent>,
    /// How many the user sent so far.
    count: u64,
}

impl Status {
    /// What the session last said, if it said something yet.
    pub(super) fn said(&self) -> Option<&Snapshot> {
        self.said.as_ref()
    }

    pub(super) fn sent(&mut self, key: String, what: What) {
        self.count += 1;
        self.sent.push(Sent {
            key,
            number: self.count,
            what,
            done: false,
            shown: false,
        });
    }

    pub(super) fn done(&mut self, key: &str) {
        if let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) {
            sent.done = true;
        }
        self.sent.retain(|sent| !sent.is_over());
    }

    /// The session did not do it, or gave it back. Returns whether it still
    /// waited for that.
    pub(super) fn undone(&mut self, key: &str) -> bool {
        let Some(sent) = self.sent.iter_mut().find(|sent| sent.key == key) else {
            return false;
        };
        // An update can still name it.
        (sent.what, sent.done) = (What::Other, true);
        self.sent.retain(|sent| !sent.is_over());
        true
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

    /// The messages that no update shows yet, with the number of each.
    fn unshown(&self) -> impl Iterator<Item = (u64, &Lands)> {
        let unshown = self.sent.iter().filter(|sent| !sent.shown);
        unshown.filter_map(|sent| match &sent.what {
            What::Message(lands) => Some((sent.number, lands)),
            What::Change(_) | What::Other => None,
        })
    }

    /// Those that wait in the session, or for it to start.
    pub(super) fn queued(&self) -> impl Iterator<Item = &Queued> {
        self.unshown().filter_map(|(_, lands)| match lands {
            Lands::Start(queued) | Lands::Queue(queued) => Some(queued),
            Lands::Transcript(_) | Lands::Command => None,
        })
    }

    /// Whether one of them waits in the queue of the session.
    pub(super) fn has_queued(&self) -> bool {
        let mut unshown = self.unshown();
        unshown.any(|(_, lands)| matches!(lands, Lands::Queue(_)))
    }

    /// Those that join the transcript, with the number of each.
    pub(super) fn started(&self) -> impl Iterator<Item = (u64, &Block)> {
        self.unshown().filter_map(|(number, lands)| match lands {
            Lands::Transcript(block) => Some((number, &**block)),
            Lands::Start(_) | Lands::Queue(_) | Lands::Command => None,
        })
    }

    /// Whether one of them starts a turn.
    pub(super) fn starts_turn(&self) -> bool {
        let mut started = self.started();
        started.any(|(_, block)| matches!(block, Block::User { .. }))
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

    /// What this UI shows of `action` until an update does.
    pub(super) fn shown_of(&self, action: &Action) -> What {
        match action {
            Action::Submit { prompt, steer } => What::Message(self.lands(prompt, *steer)),
            Action::Operation { operation } => match &**operation {
                Operation::Change(change) => What::Change(change.clone()),
                _ => What::Other,
            },
            _ => What::Other,
        }
    }

    fn lands(&self, prompt: &Prompt, steer: bool) -> Lands {
        let stage = match steer {
            true => QueueStage::Request,
            false => QueueStage::Turn,
        };
        let queued = |stage: QueueStage| Queued {
            stage: stage.as_str().to_owned(),
            text: prompt.text.clone(),
            sent_at_ms: None,
        };
        if self.status().is_none() {
            return Lands::Start(queued(stage));
        }
        let knows = |name: &str| self.command(name).is_some();
        match session_command_line(prompt, knows).map(parse_command_line) {
            Some(ParsedCommand::Shell { script }) if !script.is_empty() => {
                return Lands::Transcript(Box::new(Block::Exec {
                    command: script.to_owned(),
                    output: String::new().into(),
                }));
            }
            Some(ParsedCommand::Slash { name, .. })
                if self.queues().commands && self.command_waits(name) => {}
            Some(_) => return Lands::Command,
            None => {}
        }
        if let Some(stage) = self.waits_as(stage) {
            return Lands::Queue(queued(stage));
        }
        let Submission {
            content,
            display,
            placement,
        } = Submission::from(&typed::attached(prompt.clone()));
        let now = protocol::clock::unix_ms(SystemTime::now());
        let (display, placement) = (Some(display.as_str()), placement.as_ref());
        let block = Block::user_message(&content, display, placement, false, Some(now));
        Lands::Transcript(Box::new(block))
    }

    /// What a message for `stage` waits for if the user sends it now. `None` if it
    /// starts a turn.
    pub fn waits_as(&self, stage: QueueStage) -> Option<QueueStage> {
        let queues = self.queues();
        let stage = match queues.steers {
            true => stage,
            false => QueueStage::Turn,
        };
        queues.messages.then_some(stage)
    }

    /// What the session queues if the user sends it now.
    fn queues(&self) -> Queues {
        let turn = &self.known.turn;
        let starts = self.known.status.starts_turn();
        // COMPAT(turn-queues): a session of 0.12 does not tell.
        turn.queues.filter(|_| !starts).unwrap_or(Queues {
            messages: self.works() || turn.turn_active,
            commands: self.works() || turn.turn_active,
            steers: starts || turn.turn_active,
        })
    }

    /// The command `name` of the session.
    fn command(&self, name: &str) -> Option<&serde_json::Value> {
        let commands = self.known.commands.as_array()?;
        commands.iter().find(|command| command["name"] == name)
    }

    /// Whether the command `name` waits for other work, whatever its arguments.
    fn command_waits(&self, name: &str) -> bool {
        let command = self.command(name);
        command.is_some_and(|command| {
            let busy = command["busy"].as_str().map(CommandBusyBehavior::parse);
            command["busy_varies"] != true && matches!(busy, Some(Ok(busy)) if busy.queues())
        })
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
        status.sent("message".into(), What::Message(Lands::Command));
        status.update(Some("message"), None);
        assert!(status.has_message());
        status.done("message");
        assert!(!status.has_message());

        status.sent("message".into(), What::Message(Lands::Command));
        status.done("message");
        assert!(status.has_message());
        status.update(Some("message"), None);
        assert!(!status.has_message());
    }

    #[test]
    fn an_update_that_names_a_cancel_shows_what_came_before_it() {
        let cancelled = |gives_back: bool| {
            let mut status = two_changes();
            status.sent("message".into(), What::Message(Lands::Command));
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
