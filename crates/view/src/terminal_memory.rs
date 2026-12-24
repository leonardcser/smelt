//! What smelt learned about a terminal, kept across launches so the first
//! frame does not wait for an answer the terminal gave before.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
struct Memory<T> {
    terminal: String,
    answer: T,
}

/// The `topic` answer remembered for this terminal.
pub fn recall<T: DeserializeOwned>(state_root: &Path, topic: &str) -> Option<T> {
    let bytes = std::fs::read(path(state_root, topic)).ok()?;
    let memory: Memory<T> = serde_json::from_slice(&bytes).ok()?;
    (memory.terminal == identity()).then_some(memory.answer)
}

/// Remembers the `topic` answer of this terminal, in place of the last one.
pub fn remember<T: Serialize>(state_root: &Path, topic: &str, answer: T) -> std::io::Result<()> {
    let memory = Memory {
        terminal: identity(),
        answer,
    };
    std::fs::write(path(state_root, topic), serde_json::to_vec(&memory)?)
}

fn path(state_root: &Path, topic: &str) -> PathBuf {
    state_root.join(format!("{topic}.json"))
}

/// Tells terminals apart as well as the environment allows. Over ssh, the
/// client's address stands in for the terminal's name.
fn identity() -> String {
    let var = |name| smelt_term::env::var(name).unwrap_or_default();
    let tmux = smelt_term::env::var_os("TMUX").is_some();
    let client = var("SSH_CLIENT");
    let client = client.split(' ').next().unwrap_or_default();
    format!(
        "{}|{}|tmux={tmux}|{client}",
        var("TERM"),
        var("TERM_PROGRAM")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_recalled_only_for_the_same_terminal() {
        let state = tempfile::tempdir().unwrap();
        remember(state.path(), "graphics", true).unwrap();
        assert_eq!(recall(state.path(), "graphics"), Some(true));

        let other = Memory {
            terminal: "another-terminal".into(),
            answer: true,
        };
        let json = serde_json::to_vec(&other).unwrap();
        std::fs::write(path(state.path(), "graphics"), json).unwrap();
        assert_eq!(recall::<bool>(state.path(), "graphics"), None);
    }
}
