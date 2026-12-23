//! Recent-pick memory for model / mode / reasoning effort.
//!
//! Not config - config lives in `init.lua`. This is the "what was I
//! using last" memory, analogous to Vim's shada / Neovim's session
//! info: a fresh launch lands where you left off, while `init.lua`
//! still owns the actual configuration.

use crate::json_store::JsonStore;
use protocol::{AgentMode, ReasoningEffort};
use serde::Deserialize;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Deserialize)]
pub struct Recent {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub selected_model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone)]
pub struct RecentStore {
    state_root: PathBuf,
}

impl RecentStore {
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
        }
    }

    pub fn from_env(env: &crate::env::RuntimeEnv) -> Self {
        Self::new(env.state_dir().clone())
    }

    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    pub fn load(&self) -> Recent {
        let data = self.store().read().unwrap_or_default();
        serde_json::from_value(data.into()).unwrap_or_default()
    }

    pub fn set_mode(&self, mode: AgentMode) -> io::Result<()> {
        self.store().set("mode", mode.as_str().into())
    }

    pub fn set_selected_model(&self, key: String) -> io::Result<()> {
        self.store().set("selected_model", key.into())
    }

    pub fn set_reasoning_effort(&self, effort: ReasoningEffort) -> io::Result<()> {
        self.store()
            .set("reasoning_effort", serde_json::to_value(effort)?)
    }

    fn store(&self) -> JsonStore {
        JsonStore::new(self.state_root.join("recent.json"))
    }
}

impl Recent {
    pub fn mode(&self) -> Option<AgentMode> {
        AgentMode::parse(&self.mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_test_state_dir<T>(f: impl FnOnce(&Path) -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        f(dir.path())
    }

    #[test]
    fn reasoning_memory_distinguishes_absent_from_explicit_off() {
        let absent: Recent = serde_json::from_str("{}").unwrap();
        let explicit: Recent = serde_json::from_str(r#"{"reasoning_effort":"off"}"#).unwrap();

        assert_eq!(absent.reasoning_effort, None);
        assert_eq!(explicit.reasoning_effort, Some(ReasoningEffort::Off));
    }

    #[test]
    fn recent_picks_are_restored() {
        with_test_state_dir(|state_root| {
            let store = RecentStore::new(state_root);
            let mode = AgentMode::parse("write").unwrap();
            store.set_mode(mode.clone()).unwrap();
            store
                .set_selected_model("anthropic/claude".to_string())
                .unwrap();
            store.set_reasoning_effort(ReasoningEffort::Off).unwrap();

            let recent = store.load();
            assert_eq!(recent.mode(), Some(mode));
            assert_eq!(recent.selected_model.as_deref(), Some("anthropic/claude"));
            assert_eq!(recent.reasoning_effort, Some(ReasoningEffort::Off));
        });
    }

    #[test]
    fn persistence_failures_are_returned() {
        with_test_state_dir(|state_root| {
            std::fs::create_dir(state_root.join("recent.lock")).unwrap();
            let store = RecentStore::new(state_root);

            let error = store
                .set_selected_model("anthropic/claude".to_string())
                .unwrap_err();

            assert!(error.to_string().contains("open lock"));
            assert!(error.to_string().contains("recent.lock"));
        });
    }
}
