//! How the session ends.

use super::handoff::Handoff;
use super::request_hooks::PendingRequest;
use super::turn::TurnEnd;
use super::Session;
use smelt_control::{Afterwards, ControlError, EndedHow, Ending, SubmissionState};
use smelt_core::part::Part;
use smelt_lifecycle::exit::{ExitKind, ExitStatus, NextProcess};
use std::time::Duration;

/// How long the UIs may take to hear that the session ends.
const FAREWELL: Duration = Duration::from_millis(500);

/// The same for the UI that started a session which ends at once.
const FIRST_FAREWELL: Duration = Duration::from_secs(3);

/// A requested exit. The main loop ends at its next pass.
#[derive(Default)]
pub(super) struct Exit {
    kind: ExitKind,
    status: Option<ExitStatus>,
    /// What ended the session first.
    ending: Option<Ending>,
    /// What a restart hands to the new process.
    handoff: Handoff,
    /// The model request where the running turn stopped. The new process sends
    /// it instead, so this one must not answer the engine.
    held: Option<PendingRequest>,
}

impl Session {
    /// Quit at the next pass of the main loop, with `status` if given.
    pub fn request_quit(&mut self, how: EndedHow, status: Option<ExitStatus>) {
        let exit = self.end_as(ExitKind::Quit, how);
        if status.is_some() {
            exit.status = status;
        }
    }

    /// What the session did is not all saved, so it did not succeed.
    pub(super) fn exit_unsaved(&mut self) {
        let exit = self.exit.get_or_insert_default();
        let status = exit.status.get_or_insert_default();
        if status.code == 0 {
            status.code = 1;
        }
    }

    /// Continue the session in a new process of the installed smelt, which its
    /// UIs follow. A running turn goes on there: this process stops before its
    /// next model request, or at its end. `now` cancels it instead.
    pub fn request_restart(&mut self, now: bool) -> Result<(), String> {
        if !self.conversation.is_saved() {
            return Err("this session is not saved, so a restart would lose it".into());
        }
        if !now && self.engine_state().turn_active {
            self.lifetime.restart_after_step = true;
            return Ok(());
        }
        self.lifetime.restart_after_step = false;
        let ending = self.ending_as(EndedHow::Restarting);
        let exit = self.exit.get_or_insert_default();
        if exit.kind == ExitKind::Quit {
            exit.kind = ExitKind::Restart;
            exit.ending = Some(ending);
        }
        Ok(())
    }

    /// Forget a restart that still waits for the running turn.
    pub fn withdraw_restart(&mut self) -> bool {
        std::mem::take(&mut self.lifetime.restart_after_step)
    }

    /// The turn that a restart waited for ended.
    pub(super) fn restart_after_turn(&mut self) {
        if !self.lifetime.restart_after_step || self.engine_state().turn_active {
            return;
        }
        if let Err(error) = self.request_restart(true) {
            self.lifetime.restart_after_step = false;
            self.notify_error(format!("cannot restart: {error}"));
        }
    }

    /// Whether the running turn stops at its next request for a restart. What
    /// would end with this process, but the turn or the user still wait for,
    /// comes first. Then the turn's next request tries again.
    pub(super) fn holds_for_restart(&mut self) -> bool {
        let id = self.conversation.id();
        self.lifetime.restart_after_step
            && !self.quit_is_pending()
            && self.core.confirms.is_empty()
            && self.core.questions.is_empty()
            && self.core.running_agent_count(id) == 0
            && !self.core.has_pending_continuation()
    }

    /// Leave the running turn before `request`, for the next process.
    pub(super) fn hold_turn(&mut self, request: PendingRequest) {
        self.lifetime.restart_after_step = false;
        // Nobody asks the model before the next process does, so what came
        // up during the turn joins the history now.
        self.flush_runtime_sync();
        let notes = self.conversation.pending.take();
        self.apply_history_appends(notes);
        self.queue_mut().settle_turn();
        self.exit = Some(Exit {
            kind: ExitKind::Restart,
            ending: Some(self.ending_as(EndedHow::Restarting)),
            held: Some(request),
            ..Exit::default()
        });
    }

    /// End what runs, now that the session quits. A held turn stays as it is,
    /// and what is queued stays with the session.
    pub(super) fn stop_for_exit(&mut self) {
        if self.turn_is_held() {
            return;
        }
        let queued = self.queue_mut().take_for_interrupt();
        let by = self.exit.as_ref().and_then(|exit| exit.ending.as_ref());
        let by = by.and_then(|ending| ending.how.by());
        self.discard_turn(TurnEnd::Cancelled { by });
        self.queue_mut().restore_interrupted(queued);
    }

    fn turn_is_held(&self) -> bool {
        self.exit.as_ref().is_some_and(|exit| exit.held.is_some())
    }

    /// Keep running in the background, and show the session `next` in the UIs
    /// of this one.
    pub fn request_detach(&mut self, next: Option<String>) -> Result<(), String> {
        let next = next.ok_or("the session runs in the background already")?;
        self.send_viewers_to(next)?;
        self.user_left(Afterwards::Keep);
        Ok(())
    }

    /// Collect what the new process needs if a restart ends the session.
    pub(super) async fn prepare_restart(&mut self) {
        if !self.restarts() {
            return;
        }
        let handoff = self.hand_off().await;
        if let Some(exit) = &mut self.exit {
            exit.handoff = handoff;
        }
    }

    /// The turn that stopped for a restart, for the process that goes on.
    pub(super) fn turn_to_hand_off(&self) -> Option<super::handoff::HeldTurn> {
        self.turn_is_held().then(|| self.held_turn())
    }

    /// End as `kind`. A plain quit leaves the kind of an exit that is under way.
    pub(super) fn end_as(&mut self, kind: ExitKind, how: EndedHow) -> &mut Exit {
        let ending = self.ending_as(how);
        let exit = self.exit.get_or_insert_default();
        if kind != ExitKind::Quit {
            exit.kind = kind;
        }
        exit.ending.get_or_insert(ending);
        exit
    }

    fn ending_as(&self, how: EndedHow) -> Ending {
        Ending {
            at_ms: protocol::clock::unix_time_ms(self.core.clock.as_ref()),
            how,
        }
    }

    /// How the process ends, once it does.
    pub(super) fn ending(&self) -> Option<Ending> {
        self.exit.as_ref()?.ending.clone()
    }

    /// Why this process does nothing more. After a restart, another one does.
    pub(crate) fn gone(&self) -> ControlError {
        match self.ended().ending {
            None => ControlError::Disconnected,
            ended => ControlError::NotRunning { ended },
        }
    }

    /// Tells whoever waits for queued input, which is saved with the session,
    /// that this process does not get to it.
    pub(super) fn leave_queue(&self) {
        for (_, input) in self.queue().pending() {
            if let Some(reply) = input.reply() {
                let error = self.gone().into();
                reply.settle(SubmissionState::Failed { error });
            }
        }
    }

    /// The last word to whoever follows the session.
    pub(super) async fn tell_followers_the_end(&mut self) {
        use crate::control::Endpoint;
        // The UI that started the session may not show it yet.
        let awaited = self.awaits_first_viewer();
        if awaited {
            self.publish_public_status();
        }
        let ended = self.ended();
        self.clients.feed.end(ended);
        let told = async {
            loop {
                self.publish_feed();
                let clients = &mut self.clients;
                let followed = clients.feed.is_followed();
                if !followed && (clients.feed.told() || !awaited) {
                    break;
                }
                tokio::select! {
                    call = Endpoint::receive(&mut clients.control) => call.serve(self).await,
                    () = clients.feed.left(), if followed => {}
                }
            }
        };
        let patience = if awaited { FIRST_FAREWELL } else { FAREWELL };
        let _ = tokio::time::timeout(patience, told).await;
    }

    pub(super) fn ended(&self) -> protocol::feed::Ended {
        let ExitStatus { code, message } = self.exit_status().cloned().unwrap_or_default();
        protocol::feed::Ended {
            restarts: self.restarts(),
            code,
            message,
            ending: self.ending().filter(|_| !self.restarts()),
        }
    }

    pub fn quit_is_pending(&self) -> bool {
        self.exit.is_some()
    }

    pub(super) fn restarts(&self) -> bool {
        self.exit_kind() == ExitKind::Restart
    }

    /// Why the process ends, once it does.
    pub fn exit_kind(&self) -> ExitKind {
        self.exit.as_ref().map(|exit| exit.kind).unwrap_or_default()
    }

    /// Ends Lua at process exit. Returns the errors of its handlers.
    pub fn shutdown_lua(&mut self) -> Vec<String> {
        self.end_lua(self.exit_kind().reason())
    }

    /// Exit status and message requested by `smelt.quit(opts)`, if any.
    pub fn exit_status(&self) -> Option<&ExitStatus> {
        self.exit.as_ref()?.status.as_ref()
    }

    /// The command that reopens this session, or `None` while there is
    /// nothing to resume. Resuming restores the session's model, mode and
    /// reasoning effort, so the command needs no other flags.
    pub fn resume_argv(&self) -> Option<Vec<String>> {
        let conversation = &self.conversation;
        (conversation.is_saved() && conversation.has_resume_hint_messages())
            .then(|| self.program.resume(conversation.id().to_owned()))
    }

    /// The process to continue in if a restart was requested and no signal
    /// ended this one first.
    pub fn restart(&self) -> Option<NextProcess<'_, Handoff>> {
        let exit = self
            .exit
            .as_ref()
            .filter(|exit| exit.kind == ExitKind::Restart)?;
        Some(NextProcess {
            argv: self
                .program
                .run(self.conversation.id(), self.lifetime.background()),
            selections: Some(&self.core.config),
            handoff: &exit.handoff,
            same_session: true,
        })
    }
}
