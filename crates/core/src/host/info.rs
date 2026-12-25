//! What a session is, as Lua reads it.
use serde::{Deserialize, Serialize};
use smelt_session::{OpenSession, RecordLog};
use smelt_worktree::ProjectContext;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub artifact_dir: PathBuf,
    pub ephemeral: bool,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub first_user_message: Option<Arc<str>>,
    pub parent_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub cwd: Option<String>,
    pub history_count: usize,
    pub message_count: usize,
    pub message_count_approximate: bool,
    pub turn_count: usize,
    pub compaction_count: usize,
    pub usage: protocol::TokenUsage,
    pub worktree: WorktreeInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub managed: bool,
    pub project: String,
    pub branch: String,
    pub name: String,
    /// As shown to the user.
    pub path: String,
}

impl SessionInfo {
    pub fn read<R: RecordLog>(
        open: &OpenSession<R>,
        project: &ProjectContext,
        home: &Path,
    ) -> Self {
        let session = open.session();
        let history = open.document().history();
        let message_count = history.message_count();
        Self {
            id: session.id.clone(),
            artifact_dir: open.artifact_dir(),
            ephemeral: open.is_ephemeral(),
            title: session.title.clone(),
            slug: session.slug.clone(),
            first_user_message: session.first_user_message.clone(),
            parent_id: session.parent_id.clone(),
            created_at_ms: session.created_at_ms,
            updated_at_ms: session.updated_at_ms,
            cwd: session.cwd.clone(),
            history_count: history.len(),
            message_count: message_count.unwrap_or(history.len()),
            message_count_approximate: message_count.is_none(),
            turn_count: history.navigation().user_turn_count(),
            compaction_count: session.compaction_count() + history.navigation().compaction_count(),
            usage: session.session_usage.clone(),
            worktree: WorktreeInfo {
                managed: project.managed_worktree,
                project: project.project_name.clone(),
                branch: project.branch.clone(),
                name: project.worktree_name.clone().unwrap_or_default(),
                path: project.display_path(home),
            },
        }
    }
}
