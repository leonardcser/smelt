//! What a session has besides its [`Core`]: the engine, and all it tells and
//! asks.

use crate::confirms::Confirms;
use crate::permissions::{Access, Permissions};
use crate::projects::SavedProjects;
use crate::prompt_inputs::PromptInputs;
use crate::Core;
use smelt_tools::fs::FileStateCache;
use smelt_tools::process::JobSupervisor;
use std::sync::Arc;

pub struct SessionCore {
    core: Core,
    pub engine: engine::EngineHandle,
    /// Shell jobs, run in the workspace.
    pub jobs: JobSupervisor,
    pub native_session: Option<String>,
    /// The shell commands the native session runs inside its own process.
    pub native_processes: Vec<protocol::NativeProcess>,
    pub agents: crate::agents::Agents,
    /// User actions shown as done while the engine applies them.
    pub actions: crate::actions::Actions,
    pub confirms: Confirms,
    pub questions: crate::questions::Questions,
    /// What the system prompt is built from.
    pub prompt_inputs: PromptInputs,
    /// What the agent read of the files it may edit.
    pub files: FileStateCache,
    /// Lets the commands of the agent start sessions.
    pub session_control: crate::session_control::SessionControl,
    /// What the user approved.
    pub permissions: Permissions,
    /// The MCP servers, which `engine` offers the tools of.
    pub mcp: Option<Arc<smelt_mcp::McpManager>>,
}

impl std::ops::Deref for SessionCore {
    type Target = Core;

    fn deref(&self) -> &Core {
        &self.core
    }
}

impl std::ops::DerefMut for SessionCore {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

impl SessionCore {
    pub fn new(
        core: Core,
        engine: engine::EngineHandle,
        prompt_inputs: PromptInputs,
        mcp: Option<Arc<smelt_mcp::McpManager>>,
    ) -> Self {
        Self {
            jobs: JobSupervisor::new(Arc::clone(&core.workspace)),
            core,
            engine,
            native_session: None,
            native_processes: Vec::new(),
            agents: Default::default(),
            actions: Default::default(),
            confirms: Confirms::default(),
            questions: Default::default(),
            prompt_inputs,
            files: FileStateCache::new(),
            session_control: Default::default(),
            permissions: Permissions::with_credentials(smelt_paths::auth_dir()),
            mcp,
        }
    }

    /// Explicit launch choices win. A headless session's access policy belongs
    /// to its host, never to the conversation it opens.
    pub fn session_selections(&self, session: &smelt_session::Session) -> crate::RuntimeSelections {
        let startup = &self.startup_overrides;
        crate::RuntimeSelections {
            mode: session
                .mode
                .as_deref()
                .filter(|_| self.frontend.is_interactive() && startup.mode.is_none())
                .and_then(protocol::AgentMode::parse),
            model: session
                .model
                .as_ref()
                .filter(|_| startup.model.is_none())
                .cloned(),
            model_source: crate::ModelSelectionSource::Session,
            reasoning_effort: session
                .reasoning_effort
                .as_ref()
                .filter(|_| startup.reasoning_effort.is_none())
                .cloned(),
        }
    }

    /// Opens a new session in the working directory that saves through
    /// `persistence`, and lets tools write its artifacts.
    pub fn open_session<R: smelt_session::RecordLog>(
        &mut self,
        records: R,
        persistence: smelt_session::SessionPersistence,
        origin: smelt_session::SessionOrigin,
    ) -> smelt_session::OpenSession<R> {
        let mut session = smelt_session::Session::new(self.env.pid(), self.env.cwd());
        if let Some(id) = origin.id {
            session.id = id;
        }
        session.started_by = origin.started_by;
        session.fast_mode = Some(self.config.settings.fast_mode);
        let open =
            smelt_session::OpenSession::new(session, records, self.sessions.clone(), persistence);
        self.permissions.set_artifacts(open.artifacts_root());
        open
    }

    /// Start the access of another session, which has `projects` attached.
    /// Observations belong to the conversation, even for sessions in the same directory.
    pub fn reset_session_access(&mut self, projects: SavedProjects) {
        self.permissions.clear_approvals();
        self.reset_projects(projects);
        self.files = FileStateCache::new();
    }

    /// The access level of the MCP tool `name`, when one exists.
    pub fn mcp_tool_access(&self, name: &str) -> Option<Access> {
        Some(self.mcp.as_ref()?.tool(name)?.access())
    }
}
