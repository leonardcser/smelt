//! The agent modes registered with `smelt.mode.register`. A mode sets the
//! most a tool call may do without asking, and what happens to calls that
//! need more.

use crate::permissions::Access;
use std::sync::Arc;

/// What happens to a call that needs more access than its mode allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Above {
    Ask,
    Deny,
}

impl Above {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// One registered mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    pub name: protocol::AgentMode,
    pub label: String,
    pub icon: String,
    pub hl_group: String,
    /// What the model is told when the session enters this mode.
    pub note: String,
    /// The most a call may do without asking.
    pub access: Access,
    pub above: Above,
}

/// A snapshot of the registered modes in cycle order. Readers can release
/// the registry lock without copying every mode's label, icon and note.
#[derive(Debug, Clone, Default)]
pub struct Modes(Arc<Vec<Mode>>);

impl Modes {
    pub fn get(&self, name: &str) -> Option<&Mode> {
        self.0.iter().find(|mode| mode.name.as_str() == name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Mode> {
        self.0.iter()
    }

    pub fn names(&self) -> Vec<protocol::AgentMode> {
        self.0.iter().map(|mode| mode.name.clone()).collect()
    }
}

impl FromIterator<Mode> for Modes {
    fn from_iter<I: IntoIterator<Item = Mode>>(modes: I) -> Self {
        Self(Arc::new(modes.into_iter().collect()))
    }
}
