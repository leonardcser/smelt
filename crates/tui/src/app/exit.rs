//! How the UI ends once it quits.

use super::handoff::Handoff;
use super::TuiApp;
use smelt_control::{Action, Afterwards};
use smelt_harness::lifecycle::exit::{ExitKind, ExitStatus, NextProcess};

/// A requested exit. The main loop ends at its next pass.
#[derive(Default)]
pub(super) struct Exit {
    kind: ExitKind,
    status: Option<ExitStatus>,
    /// The session on another machine that this UI restarts to show, and what
    /// becomes of the one it leaves for that.
    next: Option<(String, Option<Afterwards>)>,
    /// What a restart hands to the new process.
    handoff: Handoff,
}

impl TuiApp {
    /// Quit at the next pass of the main loop, with `status` if given.
    pub(crate) fn request_quit(&mut self, status: Option<ExitStatus>) {
        let exit = self.exit.get_or_insert_default();
        if status.is_some() {
            exit.status = status;
        }
    }

    pub(super) fn exit_as(&mut self, kind: ExitKind) {
        self.exit.get_or_insert_default().kind = kind;
    }

    /// Has the session go on in a new process of the installed smelt, which its
    /// UIs follow. `now` cancels a running turn instead of continuing it there.
    pub(crate) fn request_restart(&mut self, now: bool) -> Result<(), String> {
        let restarts = self.act_in_session("restart the session", Action::Restart { now });
        restarts
            .then_some(())
            .ok_or_else(|| "only a session can restart".into())
    }

    /// Leave this terminal, or show the session `next` in it, and keep the one
    /// shown now running in the background.
    pub(crate) fn request_detach(&mut self, next: Option<String>) -> Result<(), String> {
        let Some(viewer) = self.viewer() else {
            return Err("only a session can run in the background".into());
        };
        if let Some(session) = next {
            self.show_saved_session(&session, Some(Afterwards::Keep));
            return Ok(());
        }
        let resume = smelt_tools::process::shell_join(&self.program.resume(viewer.address()));
        let message = resume
            .map(|resume| format!("detached; the session keeps running. attach with:\n{resume}"));
        self.exit_as(ExitKind::Detach);
        self.request_quit(Some(ExitStatus { code: 0, message }));
        Ok(())
    }

    /// The command that reopens the session, or `None` while there is nothing
    /// to resume.
    pub(crate) fn resume_argv(&self) -> Option<Vec<String>> {
        let viewer = self.viewer()?;
        let resumable = viewer.is_saved() && !self.transcript.is_empty();
        resumable.then(|| self.program.resume(viewer.address()))
    }

    /// Show the session at `address`, on another machine than the one shown
    /// now, in a new process of this UI. What Lua reaches there, and what this
    /// machine has of it, is settled when a UI loads.
    pub(super) fn restart_on(&mut self, address: String, leaves: Option<Afterwards>) {
        let exit = self.exit.get_or_insert_default();
        exit.kind = ExitKind::Restart;
        exit.next = Some((address, leaves));
    }

    /// What becomes of the session once this UI is gone. `None` if that decides
    /// nothing, such as when the next process of this UI shows it again.
    pub(super) fn leaves_session_to(&self) -> Option<Afterwards> {
        match self.exit_kind() {
            ExitKind::Restart => self.exit.as_ref()?.next.as_ref()?.1,
            // Whoever shows it beside others closed it, not the user.
            ExitKind::Terminated | ExitKind::Closed if self.previews() => None,
            ExitKind::Quit | ExitKind::Terminated => Some(Afterwards::End),
            ExitKind::Closed => Some(Afterwards::Finish),
            ExitKind::Detach => Some(Afterwards::Keep),
        }
    }

    /// Collect what the new process needs if a restart ends this one.
    pub(super) fn prepare_restart(&mut self) {
        if self.exit_kind() != ExitKind::Restart {
            return;
        }
        let handoff = self.hand_off();
        if let Some(exit) = &mut self.exit {
            exit.handoff = handoff;
        }
    }

    pub(crate) fn quit_is_pending(&self) -> bool {
        self.exit.is_some()
    }

    /// Why the UI ends, once it does.
    pub fn exit_kind(&self) -> ExitKind {
        self.exit.as_ref().map(|exit| exit.kind).unwrap_or_default()
    }

    /// Exit status and message requested by `smelt.quit(opts)`, if any.
    pub fn exit_status(&self) -> Option<&ExitStatus> {
        self.exit.as_ref()?.status.as_ref()
    }

    /// The process to continue in if a restart was requested and no signal
    /// ended this one first.
    pub fn restart(&self) -> Option<NextProcess<'_, Handoff>> {
        let exit = self
            .exit
            .as_ref()
            .filter(|exit| exit.kind == ExitKind::Restart)?;
        let viewer = self.viewer()?;
        let address = match &exit.next {
            Some((address, _)) => address.clone(),
            None => viewer.address(),
        };
        let mut argv = self.program.resume(address);
        if viewer.previews() {
            argv.push("--preview".into());
        }
        Some(NextProcess {
            argv,
            selections: None,
            handoff: &exit.handoff,
            same_session: exit.next.is_none(),
        })
    }
}
