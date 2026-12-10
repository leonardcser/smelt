//! The link between a smelt session and the ACP session holding its
//! conversation, so a new agent process can resume it.

use protocol::{AgentCommand, HistoryIdentity};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, PartialEq)]
struct Link {
    session_id: String,
    /// The agent that holds the session.
    agent: AgentCommand,
    /// The workspace the session runs in.
    cwd: PathBuf,
    /// Key of the history the agent's session matches.
    history: String,
}

/// The link lives with the session's other files, so it goes when the session does.
fn path(artifact_dir: &Path) -> PathBuf {
    artifact_dir.join("acp-session.json")
}

/// The agent session that holds `history`, if `agent` keeps it in `cwd`.
pub(super) fn load(
    artifact_dir: &Path,
    agent: &AgentCommand,
    cwd: &Path,
    history: &HistoryIdentity,
) -> Option<String> {
    let link: Link = serde_json::from_slice(&std::fs::read(path(artifact_dir)).ok()?).ok()?;
    (link.agent == *agent && link.cwd == cwd && link.history == history.key())
        .then_some(link.session_id)
}

pub(super) fn save(
    artifact_dir: &Path,
    session_id: &str,
    agent: &AgentCommand,
    cwd: &Path,
    history: &HistoryIdentity,
) -> Result<(), String> {
    let link = Link {
        session_id: session_id.into(),
        agent: agent.clone(),
        cwd: cwd.into(),
        history: history.key(),
    };
    let bytes = serde_json::to_vec(&link).map_err(|e| e.to_string())?;
    smelt_paths::write_atomic(&path(artifact_dir), &bytes)
        .map_err(|e| format!("could not save the agent session link: {e}"))
}

/// Unlinks the agent session, which may hold more than smelt saw.
pub(super) fn invalidate(artifact_dir: &Path) {
    let _ = std::fs::remove_file(path(artifact_dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_resumes_only_its_history_with_its_agent_in_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let agent = AgentCommand {
            program: "agy".into(),
            args: vec!["acp".into()],
            ..Default::default()
        };
        let history = HistoryIdentity::default();
        let cwd = Path::new("/work");
        save(dir.path(), "s1", &agent, cwd, &history).unwrap();
        assert_eq!(
            load(dir.path(), &agent, cwd, &history).as_deref(),
            Some("s1")
        );
        assert_eq!(
            load(dir.path(), &agent, Path::new("/other"), &history),
            None
        );
        let other = AgentCommand {
            program: "gemini".into(),
            ..Default::default()
        };
        assert_eq!(load(dir.path(), &other, cwd, &history), None);
        invalidate(dir.path());
        assert_eq!(load(dir.path(), &agent, cwd, &history), None);
    }
}
