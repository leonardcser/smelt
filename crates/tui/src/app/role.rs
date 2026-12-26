//! What the UI does with its screen.

use super::viewer::Viewer;
use super::TuiApp;

pub(crate) enum Role {
    /// Shows a session, which runs in another process, maybe on another
    /// machine.
    Viewer(Box<Viewer>),
    /// Runs a Lua subcommand, such as `smelt diff`, without a session. The Lua
    /// launch inputs name it.
    Command(smelt_core::lua::CommandArgs),
}

impl Role {
    /// Whether the screen is one of a session, with a transcript and a prompt.
    pub(super) fn shows_session(&self) -> bool {
        matches!(self, Self::Viewer(_))
    }
}

impl TuiApp {
    pub(crate) fn shows_session(&self) -> bool {
        self.role.shows_session()
    }

    pub(super) fn viewer_mut(&mut self) -> Option<&mut Viewer> {
        match &mut self.role {
            Role::Viewer(viewer) => Some(viewer),
            Role::Command(_) => None,
        }
    }

    pub(crate) fn viewer(&self) -> Option<&Viewer> {
        match &self.role {
            Role::Viewer(viewer) => Some(viewer),
            Role::Command(_) => None,
        }
    }
}
