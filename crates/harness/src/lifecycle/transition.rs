//! What a part of smelt is about to load its config again for.

use smelt_core::lua::BringUpKind;
use std::path::PathBuf;

/// How much of the agent's inputs a reload refreshes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReloadScope {
    /// The Lua config only: auto-reload after a config edit.
    Config,
    /// The Lua config, AGENTS.md, skills, system prompt inputs and the
    /// active model's context window: `/reload`.
    Full,
}

/// Why the cwd changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CwdCause {
    /// The user, the agent or a plugin moves the session.
    Move,
    /// A loaded session brings back its own cwd.
    Restore,
    /// The directory was renamed, and the session follows it.
    Rename,
}

impl CwdCause {
    /// The name the `cwd_changed` event reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Restore => "restore",
            Self::Rename => "rename",
        }
    }

    /// Whether the session records the new cwd. A restored one is its own.
    pub(crate) fn updates_session(self) -> bool {
        self != Self::Restore
    }
}

pub struct CwdChange<O> {
    pub target: PathBuf,
    pub cause: CwdCause,
    /// Who waits for the change.
    pub owner: O,
}

/// A requested Lua transition.
///
/// Requests merge: the fuller reload wins, a cwd change absorbs a pending
/// reload and keeps its scope, and the latest cwd target wins.
pub struct LuaTransition<O> {
    pub reload: Option<ReloadScope>,
    /// The reload commits before the running turn's next provider request
    /// instead of after the turn.
    pub during_turn: bool,
    pub cwd: Option<CwdChange<O>>,
}

impl<O> LuaTransition<O> {
    pub fn reload(scope: ReloadScope) -> Self {
        Self {
            reload: Some(scope),
            during_turn: false,
            cwd: None,
        }
    }

    pub fn cwd(change: CwdChange<O>) -> Self {
        Self {
            reload: None,
            during_turn: false,
            cwd: Some(change),
        }
    }

    /// Merge `next` into this transition. Returns the cwd change it replaced.
    pub(super) fn merge(&mut self, next: Self) -> Option<CwdChange<O>> {
        self.reload = self.reload.max(next.reload);
        self.during_turn |= next.during_turn;
        next.cwd.and_then(|cwd| self.cwd.replace(cwd))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.reload.is_none() && self.cwd.is_none()
    }
}

/// What bringing up one generation loads and commits.
pub(super) struct BringUp {
    pub(super) kind: BringUpKind,
    pub(super) reload: Option<ReloadScope>,
    /// The project cwd the generation loads for.
    pub(super) target: PathBuf,
    /// Why the cwd becomes `target` with the generation, if it does.
    pub(super) cwd: Option<CwdCause>,
}

impl BringUp {
    pub(super) fn launch(target: PathBuf) -> Self {
        Self {
            kind: BringUpKind::Launch,
            reload: None,
            target,
            cwd: None,
        }
    }

    /// Whether a running generation is replaced: it settles first, hands over
    /// its `smelt.state` and fires its `unload` event.
    pub(super) fn replaces_running(&self) -> bool {
        self.kind != BringUpKind::Launch
    }

    /// Whether AGENTS.md, skills and system prompt inputs reload. A changed
    /// cwd always reloads them; otherwise only a full reload does.
    pub(super) fn refresh_agent_inputs(&self) -> bool {
        self.cwd.is_some() || self.reload == Some(ReloadScope::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cwd(target: &str) -> LuaTransition<()> {
        LuaTransition::cwd(CwdChange {
            target: target.into(),
            cause: CwdCause::Move,
            owner: (),
        })
    }

    #[test]
    fn full_reload_wins_in_either_order() {
        for (first, second) in [
            (ReloadScope::Config, ReloadScope::Full),
            (ReloadScope::Full, ReloadScope::Config),
        ] {
            let mut transition = LuaTransition::<()>::reload(first);
            assert!(transition.merge(LuaTransition::reload(second)).is_none());
            assert_eq!(transition.reload, Some(ReloadScope::Full));
        }
    }

    #[test]
    fn cwd_change_absorbs_reload_and_latest_target_wins() {
        let mut transition = LuaTransition::reload(ReloadScope::Full);
        assert!(transition.merge(cwd("/first")).is_none());
        let displaced = transition.merge(cwd("/second")).expect("displaced");

        assert_eq!(displaced.target, std::path::Path::new("/first"));
        assert_eq!(transition.reload, Some(ReloadScope::Full));
        assert_eq!(
            transition.cwd.map(|change| change.target),
            Some("/second".into())
        );
    }
}
