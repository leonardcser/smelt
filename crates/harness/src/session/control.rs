//! Who controls the session from other processes, and when they may end it.

use super::turn::TurnEnd;
use super::Session;
use crate::control::{Access, Endpoint};
use protocol::session::{Actor, EndedHow, SessionError};
use smelt_core::part::Part;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitIntent {
    Stop,
    /// Whatever still runs or is unsent.
    StopNow,
    Restart,
}

impl Session {
    pub fn session_control(&mut self, enabled: Option<bool>) -> bool {
        if enabled.is_some() {
            self.control_override = enabled;
            self.sync_control();
        }
        let endpoint = self.clients.control.as_ref();
        endpoint.is_some_and(Endpoint::controls)
    }

    pub(crate) fn accept_messages(&mut self, accept: bool) {
        self.accepts_messages = accept;
        self.sync_control();
    }

    pub(crate) fn sync_control(&mut self) {
        if !self.core.frontend.is_interactive() || !self.platform.is_live_session() {
            return;
        }
        let settings = &self.core.config.settings;
        let access = if self.control_override.unwrap_or(settings.control) {
            Access::Control {
                approver: settings.control_approver.clone(),
            }
        } else if self.accepts_messages {
            Access::Messages
        } else {
            Access::Viewers
        };
        if let Err(error) = Endpoint::sync(&mut self.clients.control, access) {
            self.notify_error(format!("local control: {error}"));
        }
    }

    /// Unless the session has to stop now, local quit checks still apply and
    /// nothing the user has open is lost. A restart brings the UIs elsewhere
    /// back with what they hold.
    pub(crate) fn exit_for_control(
        &mut self,
        intent: ExitIntent,
        how: EndedHow,
    ) -> Result<(), String> {
        if intent != ExitIntent::StopNow {
            if let Some(reason) = self.reason_to_stay(intent) {
                return Err(reason);
            }
        }
        match intent {
            ExitIntent::Restart => self.request_restart(false)?,
            ExitIntent::StopNow if self.quit_is_pending() => {}
            ExitIntent::Stop | ExitIntent::StopNow => self.request_quit(how, None),
        }
        Ok(())
    }

    fn reason_to_stay(&mut self, intent: ExitIntent) -> Option<String> {
        let continues = matches!(intent, ExitIntent::Restart) && self.engine_state().turn_active;
        if self.quit_is_pending() {
            Some("smelt is already exiting".into())
        } else if !continues && self.input_is_busy() {
            Some("background work is running".into())
        } else if self.continuation_is_scheduled() {
            Some("a turn is scheduled to continue".into())
        } else if let Some(held) = self
            .clients
            .viewers
            .holds()
            .filter(|_| matches!(intent, ExitIntent::Stop))
        {
            Some(held.into())
        } else {
            self.with_lua(|lua| smelt_core::lua::with_control(|| lua.quit_reason()))
        }
    }

    /// Who asks to stop something here, by the ID that the caller gave itself. Without
    /// one it is a program that `controls` the session, or its user.
    pub(crate) fn asked_by(&self, from: Option<String>, controls: bool) -> Actor {
        let Some(id) = from else {
            return match controls {
                true => Actor::Program,
                false => Actor::User,
            };
        };
        if id == self.conversation.id() {
            return Actor::Itself;
        }
        let store = self.conversation.open().sessions().store();
        let title = store.session(&id).ok().flatten().and_then(|it| it.title);
        Actor::Session { id, title }
    }

    /// Cancels the turn because `by` asked for it.
    pub(crate) fn cancel_turn(&mut self, by: Actor) {
        protocol::log::entry(
            protocol::log::Level::Info,
            "agent_stop",
            &serde_json::json!({ "reason": "cancelled", "by": by }),
        );
        self.discard_turn(TurnEnd::Cancelled { by: Some(by) });
    }

    /// What runs or waits in the session, as the reason it cannot end now.
    /// Observers and receipt waiters don't count as its work.
    pub fn check_no_work(&self) -> Result<(), SessionError> {
        let id = self.conversation.id();
        let turn_active = self.engine_state().turn_active;
        let lua_works = self.lua.shared().has_pending_operations();
        let core = &self.core;
        let generation = core.lua_generation;
        let approvals = !core.confirms.is_empty();
        let questions = !core.questions.is_empty();
        let agents = core.running_agent_count(id);
        let processes = core.running_process_count();
        let continues = core.has_pending_continuation();
        let queued = self.queue().len();
        let questions_running = self.clients.questions.len();
        let review = self.clients.control.as_ref();
        let reason = if approvals || review.is_some_and(|control| control.has_review(generation)) {
            "a permission request waits for an answer".into()
        } else if questions {
            "a question waits for an answer".into()
        } else if turn_active {
            "a turn is running".into()
        } else if queued != 0 {
            format!("{} queued", counted(queued, "input"))
        } else if agents != 0 {
            format!("{} running", counted(agents, "agent"))
        } else if processes != 0 {
            format!("{} running", counted(processes, "command"))
        } else if continues {
            "background work will continue the conversation".into()
        } else if questions_running != 0 {
            format!("{} running", counted(questions_running, "side question"))
        } else if lua_works {
            "a command or plugin is still working".into()
        } else {
            return Ok(());
        };
        Err(reason.into())
    }

    /// Only the owner decides whether it can safely stop.
    pub(crate) fn check_exit(&mut self, intent: ExitIntent) -> Result<(), SessionError> {
        if intent == ExitIntent::StopNow {
            // It saves what it can on the way out, as when its user quits.
            return Ok(());
        }
        let restarts = intent == ExitIntent::Restart;
        // A restart waits for what a turn runs, then goes on with the turn.
        if !(restarts && self.engine_state().turn_active) {
            self.check_no_work()?;
        }
        let open = self.conversation.open_mut();
        // A save on its way finishes before the owner ends.
        let settled = open.poll_settled();
        let saving = settled.transpose()?.is_none();
        let reason = if open.is_ephemeral() {
            "the session is ephemeral"
        } else if open.is_read_only() {
            "the session is read-only"
        } else if !saving && open.has_unflushed_work() {
            "the session has changes that are not saved"
        } else if restarts && open.document().history().is_empty() {
            "the session has no conversation to resume"
        } else {
            return Ok(());
        };
        Err(reason.into())
    }
}

/// `count` of a thing whose plural only adds an s.
fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}
