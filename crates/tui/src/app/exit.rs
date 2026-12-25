//! How the app ends once it quits.

use smelt_harness::session_host::requests::PendingRequest;
use smelt_harness::session_host::{turn::TurnEnd, SessionFrontend};

use smelt_core::host::SessionOps;

use super::handoff::Handoff;
use super::TuiApp;

/// How long followers elsewhere may take to hear that the session ends.
const FAREWELL: std::time::Duration = std::time::Duration::from_millis(500);

/// The same for the UI that started a session which ends at once.
const FIRST_FAREWELL: std::time::Duration = std::time::Duration::from_secs(3);

/// What ends the app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExitKind {
    /// The user, or Lua through `smelt.quit()`, quit.
    #[default]
    Quit,
    /// `smelt.restart()` continues the session in a new process.
    Restart,
    /// The session goes on in the background.
    Detach,
    /// The terminal closed.
    Closed,
    /// A signal ended the app.
    Terminated,
}

impl ExitKind {
    /// `reason` of the exit-time `unload` event.
    fn reason(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Restart => "restart",
            Self::Detach => "detach",
            Self::Closed | Self::Terminated => "terminated",
        }
    }
}

/// How the process should exit after the app quits, from `smelt.quit(opts)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuitExit {
    pub code: i32,
    pub message: Option<String>,
}

/// What a restart continues in.
pub struct NextProcess<'a> {
    /// The command that shows or runs the session.
    pub argv: Vec<String>,
    pub selections: &'a smelt_core::RuntimeState,
    pub handoff: &'a Handoff,
    /// The launch flags of this process are about its session, so another one
    /// does not get them.
    pub same_session: bool,
}

/// A requested exit. The main loop ends at its next pass.
#[derive(Default)]
pub(crate) struct Exit {
    kind: ExitKind,
    status: Option<QuitExit>,
    /// The session on another machine that this UI restarts to show.
    next: Option<String>,
    /// What a restart hands to the new process.
    handoff: Handoff,
    /// The model request where the running turn stopped. The new process sends
    /// it instead, so this one must not answer the engine.
    held: Option<PendingRequest>,
}

impl TuiApp {
    /// Quit at the next pass of the main loop, with `status` if given.
    pub(crate) fn request_quit(&mut self, status: Option<QuitExit>) {
        let exit = self.exit.get_or_insert_default();
        if status.is_some() {
            exit.status = status;
        }
    }

    /// Continue the session in a new process of the installed smelt, which UIs
    /// elsewhere follow. A running turn goes on there: this process stops
    /// before its next model request, or at its end. `now` cancels it instead.
    pub(crate) fn request_restart(&mut self, now: bool) -> Result<(), String> {
        let action = smelt_control::Action::Restart { now };
        if self.act_elsewhere("restart the session", action) {
            return Ok(());
        }
        if !self.shows_session() {
            return Err("only a session can restart".into());
        }
        if self.restart_argv().is_none() {
            return Err("this session is not saved, so a restart would lose it".into());
        }
        if !now && self.engine_state().turn_active {
            self.lifetime.restart_after_step = true;
            return Ok(());
        }
        self.lifetime.restart_after_step = false;
        let exit = self.exit.get_or_insert_default();
        if exit.kind == ExitKind::Quit {
            exit.kind = ExitKind::Restart;
        }
        Ok(())
    }

    /// Forget a restart that still waits for the running turn.
    pub(crate) fn withdraw_restart(&mut self) -> bool {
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

    /// Whether the running turn stops at `request` for a restart. What would
    /// end with this process, but the turn or the user still wait for, comes
    /// first. Then the turn's next request tries again.
    pub(super) fn holds_for_restart(&mut self) -> bool {
        let id = self.session_id();
        self.lifetime.restart_after_step
            && !self.quit_is_pending()
            && self.core.confirms.is_clear()
            && self.core.questions.is_empty()
            && self.core.running_agent_count(&id) == 0
            && !self.core.has_pending_continuation()
    }

    /// Leave the running turn before `request`, for the next process.
    pub(super) fn hold_turn(&mut self, request: PendingRequest) {
        self.lifetime.restart_after_step = false;
        // Nobody asks the model before the next process does, so what came
        // up during the turn joins the history now.
        self.flush_runtime_sync();
        let notes = self.conversation.runtime.pending.take();
        self.apply_history_appends(notes);
        self.queue_mut().settle_turn();
        self.exit = Some(Exit {
            kind: ExitKind::Restart,
            held: Some(request),
            ..Exit::default()
        });
    }

    /// End what runs, now that the app quits. A held turn stays as it is, and
    /// what is queued stays with the session.
    pub(super) fn stop_for_exit(&mut self) {
        if self.turn_is_held() {
            return;
        }
        let queued = self.queue_mut().take_for_interrupt();
        self.discard_turn(TurnEnd::Cancelled);
        self.queue_mut().restore_interrupted(queued);
    }

    fn turn_is_held(&self) -> bool {
        self.exit.as_ref().is_some_and(|exit| exit.held.is_some())
    }

    /// Leave this terminal, or show the session `next` in it, and keep this
    /// session running in the background.
    pub(crate) fn request_detach(&mut self, next: Option<String>) -> Result<(), String> {
        if self.viewer().is_some() {
            match next {
                Some(session) => self.show_other_session(session),
                None => {
                    let message = self.detached_hint();
                    self.exit_as(ExitKind::Detach);
                    self.request_quit(Some(QuitExit { code: 0, message }));
                }
            }
            return Ok(());
        }
        if !self.runs_session() {
            return Err("only a session can run in the background".into());
        }
        if self.screen.visible() {
            return Err("this session runs in its terminal and ends with it".into());
        }
        let next = next.ok_or("the session runs in the background already")?;
        self.send_viewers_to(next)?;
        self.lifetime.keep_in_background();
        Ok(())
    }

    fn detached_hint(&self) -> Option<String> {
        let resume = self.conversation.reopen_argv()?;
        let resume = smelt_tools::process::shell_join(&resume)?;
        Some(format!(
            "detached; the session keeps running. attach with:\n{resume}"
        ))
    }

    fn restart_argv(&self) -> Option<Vec<String>> {
        let Some(viewer) = self.viewer() else {
            return self.conversation.restart_argv();
        };
        let mut argv = match self.exit.as_ref().and_then(|exit| exit.next.clone()) {
            Some(address) => self.conversation.show_argv(address),
            None => self.conversation.reopen_argv()?,
        };
        if viewer.previews() {
            argv.push("--preview".into());
        }
        Some(argv)
    }

    /// Collect what the new process needs if a restart ends the app.
    pub(super) async fn prepare_restart(&mut self) {
        if self.exit_kind() != ExitKind::Restart {
            return;
        }
        let mut handoff = self.hand_off().await;
        handoff.turn = self.turn_is_held().then(|| self.held_turn());
        if let Some(exit) = &mut self.exit {
            exit.handoff = handoff;
        }
    }

    pub(super) fn exit_as(&mut self, kind: ExitKind) {
        self.exit.get_or_insert_default().kind = kind;
    }

    /// Show the session at `address`, on another machine than the one shown
    /// now, in a new process of this UI. What Lua reaches there, and what this
    /// machine has of it, is settled when a UI loads.
    pub(super) fn restart_on(&mut self, address: String) {
        let exit = self.exit.get_or_insert_default();
        exit.kind = ExitKind::Restart;
        exit.next = Some(address);
    }

    /// Whether the next process shows another session than this one.
    pub(super) fn moves_on(&self) -> bool {
        self.exit.as_ref().is_some_and(|exit| exit.next.is_some())
    }

    /// The last word to whoever follows the session from elsewhere.
    pub(super) async fn tell_followers_the_end(&mut self) {
        use smelt_harness::{control::Endpoint, session_host::feed};
        if !self.runs_session() {
            return;
        }
        let QuitExit { code, message } = self.quit_exit().cloned().unwrap_or_default();
        let ended = protocol::feed::Ended {
            restarts: self.exit_kind() == ExitKind::Restart,
            code,
            message,
        };
        // The UI that started the session may not show it yet.
        let awaited = self.awaits_first_viewer();
        if awaited {
            self.publish_public_status();
        }
        self.conversation.runtime.feed.end(ended);
        let told = async {
            loop {
                feed::publish(self);
                let runtime = &mut self.conversation.runtime;
                let followed = runtime.feed.is_followed();
                if !followed && (runtime.feed.told() || !awaited) {
                    break;
                }
                tokio::select! {
                    call = Endpoint::receive(&mut runtime.control) => call.serve(self).await,
                    () = runtime.feed.left(), if followed => {}
                }
            }
        };
        let patience = if awaited { FIRST_FAREWELL } else { FAREWELL };
        let _ = tokio::time::timeout(patience, told).await;
    }

    pub(crate) fn quit_is_pending(&self) -> bool {
        self.exit.is_some()
    }

    pub(super) fn exit_kind(&self) -> ExitKind {
        self.exit.as_ref().map(|exit| exit.kind).unwrap_or_default()
    }

    /// `reason` of the exit-time `unload` event.
    pub(super) fn exit_reason(&self) -> &'static str {
        self.exit_kind().reason()
    }

    /// The session that the app shows.
    pub fn shown_session(&self) -> &str {
        &self.conversation.session().id
    }

    /// Exit status and message requested by `smelt.quit(opts)`, if any.
    pub fn quit_exit(&self) -> Option<&QuitExit> {
        self.exit.as_ref()?.status.as_ref()
    }

    /// The process to continue in if a restart was requested and no signal
    /// ended the app first.
    pub fn restart(&self) -> Option<NextProcess<'_>> {
        let exit = self.exit.as_ref()?;
        if exit.kind != ExitKind::Restart {
            return None;
        }
        Some(NextProcess {
            argv: self.restart_argv()?,
            selections: &self.core.config,
            handoff: &exit.handoff,
            same_session: exit.next.is_none(),
        })
    }
}
