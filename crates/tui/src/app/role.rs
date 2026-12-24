//! What the app does with its screen.

use super::viewer::Viewer;
use super::TuiApp;

pub(crate) enum Role {
    /// Runs the session it shows.
    Session,
    /// Shows a session that another process runs, maybe on another machine.
    Viewer(Box<Viewer>),
    /// Runs a Lua subcommand, such as `smelt diff`, without a session. The Lua
    /// launch inputs name it.
    Command(smelt_core::lua::CommandArgs),
}

impl Role {
    pub(super) fn runs_session(&self) -> bool {
        matches!(self, Self::Session)
    }

    /// Whether the screen is one of a session, with a transcript and a prompt.
    pub(super) fn shows_session(&self) -> bool {
        !matches!(self, Self::Command(_))
    }
}

impl TuiApp {
    /// Whether this process runs the agent: its turns, tools, model catalog,
    /// session control and `smelt status` entry.
    pub(crate) fn runs_session(&self) -> bool {
        self.role.runs_session()
    }

    pub(crate) fn shows_session(&self) -> bool {
        self.role.shows_session()
    }

    pub(super) fn viewer_mut(&mut self) -> Option<&mut Viewer> {
        match &mut self.role {
            Role::Viewer(viewer) => Some(viewer),
            _ => None,
        }
    }

    pub(crate) fn viewer(&self) -> Option<&Viewer> {
        match &self.role {
            Role::Viewer(viewer) => Some(viewer),
            _ => None,
        }
    }
}
