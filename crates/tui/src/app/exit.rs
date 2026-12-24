//! How the app ends once it quits.

use super::handoff::Handoff;
use super::TuiApp;

/// What ends the app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExitKind {
    /// The user, or Lua through `smelt.quit()`, quit.
    #[default]
    Quit,
    /// `smelt.restart()` continues the session in a new process.
    Restart,
    /// The window goes on with another session.
    #[cfg(unix)]
    Switch,
    /// A signal or the lost terminal ended the app, not the user.
    Terminated,
}

impl ExitKind {
    /// `reason` of the exit-time `unload` event.
    fn reason(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Restart => "restart",
            #[cfg(unix)]
            Self::Switch => "switch",
            Self::Terminated => "terminated",
        }
    }
}

/// How the process should exit after the app quits, from `smelt.quit(opts)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuitExit {
    pub code: i32,
    pub message: Option<String>,
}

/// A requested exit. The main loop ends at its next pass.
#[derive(Default)]
pub(crate) struct Exit {
    kind: ExitKind,
    status: Option<QuitExit>,
    /// The session that the window shows next.
    #[cfg(unix)]
    to: Option<String>,
    /// What a restart hands to the new process.
    handoff: Handoff,
}

impl TuiApp {
    /// Quit at the next pass of the main loop, with `status` if given.
    pub(crate) fn request_quit(&mut self, status: Option<QuitExit>) {
        let exit = self.exit.get_or_insert_default();
        if status.is_some() {
            exit.status = status;
        }
    }

    pub(crate) fn request_restart(&mut self) -> Result<(), String> {
        if !self.agent_session() {
            return Err("a Lua subcommand cannot restart".into());
        }
        if self.conversation.restart_argv().is_none() {
            return Err("this session is not saved, so a restart would lose it".into());
        }
        let exit = self.exit.get_or_insert_default();
        if exit.kind == ExitKind::Quit {
            exit.kind = ExitKind::Restart;
        }
        Ok(())
    }

    /// Quit, and let the window show `session`.
    #[cfg(unix)]
    pub(super) fn request_exit_to(&mut self, session: String) {
        let exit = self.exit.get_or_insert_default();
        exit.kind = ExitKind::Switch;
        exit.to = Some(session);
    }

    /// The session that the window shows next, unless a signal ended the app.
    #[cfg(unix)]
    pub(super) fn exit_to(&self) -> Option<&str> {
        let exit = self.exit.as_ref()?;
        exit.to.as_deref().filter(|_| exit.kind == ExitKind::Switch)
    }

    /// Collect what the new process needs if a restart ends the app.
    pub(super) async fn prepare_restart(&mut self) {
        if self.exit_kind() != ExitKind::Restart {
            return;
        }
        let handoff = self.hand_off().await;
        if let Some(exit) = &mut self.exit {
            exit.handoff = handoff;
        }
    }

    pub(super) fn terminate(&mut self) {
        self.exit.get_or_insert_default().kind = ExitKind::Terminated;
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

    /// Exit status and message requested by `smelt.quit(opts)`, if any.
    pub fn quit_exit(&self) -> Option<&QuitExit> {
        self.exit.as_ref()?.status.as_ref()
    }

    /// The resume command, current selections and state to hand over if
    /// `smelt.restart()` requested a restart and no signal ended the app first.
    pub fn restart(&self) -> Option<(Vec<String>, &smelt_core::RuntimeState, &Handoff)> {
        let exit = self.exit.as_ref()?;
        if exit.kind != ExitKind::Restart {
            return None;
        }
        Some((
            self.conversation.restart_argv()?,
            &self.core.config,
            &exit.handoff,
        ))
    }
}
