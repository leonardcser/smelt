//! Headless-safe runtime core shared by `TuiApp` and `HeadlessApp`.

use super::{
    confirms::Confirms, engine_client::EngineClient, runtime_state::RuntimeState, signals,
    signals::Signals, timers::Timers, NullSink, Osc52Sink, StartupOverrides, SystemSink,
};
use crate::skills::SkillLoader;
use engine::EngineHandle;
use smelt_tools::process::JobSupervisor;
use smelt_tools::workspace::Workspace;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontendKind {
    /// A terminal UI and the session it shows, in one process.
    Tui,
    /// A session that UIs in other processes show.
    Session,
    /// A terminal UI for a session of another process on this machine.
    Viewer,
    /// The same for a session on another machine.
    RemoteViewer,
    /// Channel-driven session without a terminal UI.
    Headless,
}

impl FrontendKind {
    /// Whether a user can be in front of it, here or in a UI elsewhere.
    pub fn is_interactive(self) -> bool {
        self != Self::Headless
    }

    /// Whether this process runs the agent.
    pub fn runs_session(self) -> bool {
        !matches!(self, Self::Viewer | Self::RemoteViewer)
    }

    /// Whether this process draws the UI.
    pub fn shows_ui(self) -> bool {
        !matches!(self, Self::Session | Self::Headless)
    }

    /// Whether the session works on this machine.
    pub fn on_session_machine(self) -> bool {
        self != Self::RemoteViewer
    }
}

/// What a frontend decides about the runtime it builds.
pub struct CoreOptions {
    pub frontend: FrontendKind,
    pub startup_overrides: StartupOverrides,
    /// The project tools may write in.
    pub project: smelt_worktree::ProjectContext,
    pub prompt_inputs: crate::prompt_inputs::PromptInputs,
    pub skills: Option<Arc<SkillLoader>>,
    pub mcp: Option<Arc<smelt_mcp::McpManager>>,
    /// The files and processes the session works on; the same one its Lua
    /// runtime uses.
    pub workspace: Arc<dyn Workspace>,
    /// The launch flags that select the config again, for sessions that this
    /// one starts.
    pub config_args: Vec<String>,
}

impl CoreOptions {
    /// Options without startup overrides, skills or MCP servers.
    pub fn new(
        shared: &crate::lua::LuaShared,
        project: smelt_worktree::ProjectContext,
        prompt_inputs: crate::prompt_inputs::PromptInputs,
    ) -> Self {
        Self {
            frontend: shared.frontend(),
            workspace: shared.workspace(),
            config_args: shared.config_args(),
            startup_overrides: StartupOverrides::default(),
            project,
            prompt_inputs,
            skills: None,
            mcp: None,
        }
    }
}

pub struct Core {
    pub native_session: Option<String>,
    /// The shell commands the native session runs inside its own process.
    pub native_processes: Vec<protocol::NativeProcess>,
    pub agents: crate::agents::Agents,
    /// User actions shown as done while the engine applies them.
    pub actions: crate::actions::Actions,
    pub config: RuntimeState,
    pub startup_overrides: StartupOverrides,
    /// Identity of the committed Lua generation. Candidate callbacks compare
    /// against this before performing runtime-only effects.
    pub lua_generation: u64,
    pub confirms: Confirms,
    pub questions: crate::questions::Questions,
    pub clipboard: crate::Clipboard,
    pub timers: Timers,
    pub signals: Signals,
    pub engine: EngineClient,
    pub frontend: FrontendKind,
    /// What the system prompt is built from, refreshed with `skills`.
    pub prompt_inputs: crate::prompt_inputs::PromptInputs,
    pub skills: Option<Arc<SkillLoader>>,
    pub files: smelt_tools::fs::FileStateCache,
    pub projects: crate::projects::Projects,
    pub workspace_files: crate::workspace_files::WorkspaceFiles,
    /// The files and processes the session works on.
    pub workspace: Arc<dyn Workspace>,
    /// Shell jobs, run in `workspace`.
    pub jobs: JobSupervisor,
    pub session_control: crate::session_control::SessionControl,
    /// Workspace roots and session approvals read by the permission policy.
    pub permissions: crate::permissions::Permissions,
    /// MCP server registry. Shared `Arc` with the engine's
    /// `McpTools`; `None` when the user declared no MCP servers.
    /// Lua introspection reads through this handle without locking out
    /// the engine's tool dispatch path.
    pub mcp: Option<Arc<smelt_mcp::McpManager>>,
    /// Source of monotonic + wall-clock time. Same instance backs the
    /// engine task; swap in [`protocol::clock::VirtualClock`] for tests
    /// that need to drive time deterministically.
    pub clock: Arc<dyn protocol::clock::Clock>,
    /// When this runtime started, on `clock`. [`Core::monotonic_ms`] counts from here.
    started_at: std::time::Instant,
    /// Recent user choices rooted in this runtime's application state path.
    pub recent: crate::state::RecentStore,
    /// Canonical session storage and its derived catalog, rooted in the runtime state path.
    pub sessions: smelt_session::SessionStorage,
    /// This machine, to use other sessions of it and of machines it reaches.
    pub host: smelt_control::Host,
    /// Process-level env snapshot: pid, home, xdg dirs, working directory,
    /// available parallelism. Callers read here instead of touching
    /// `std::env` / `std::process` directly.
    pub env: Arc<crate::env::RuntimeEnv>,
}

impl Core {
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

    pub fn resolve_model(&self, reference: &str) -> Result<crate::ActiveModel, String> {
        let model = crate::config::resolve_model_ref(&self.config.available_models, reference)
            .map_err(|error| error.to_string())?;
        let mut active = crate::ActiveModel::from_resolved(model);
        self.startup_overrides.apply_to_active_model(&mut active);
        Ok(active)
    }

    pub fn select_model(
        &mut self,
        active: crate::ActiveModel,
        source: crate::ModelSelectionSource,
    ) {
        self.config.set_model_selection(
            crate::ModelSelectionState {
                requested_key: Some(active.key.clone()),
                requested_by: source,
                active: Some(active),
            },
            &self.startup_overrides,
        );
    }

    pub fn publish_selection_signals(&mut self) {
        let model = self.config.active_model().map(|model| model.key.clone());
        self.signals.publish_if_changed("model", model);
        self.signals
            .publish_if_changed("mode", self.config.mode.as_str().to_string());
        self.signals.publish_if_changed(
            "reasoning",
            self.config.reasoning_effort.label().to_string(),
        );
    }

    pub fn new(
        config: RuntimeState,
        engine: EngineHandle,
        clock: Arc<dyn protocol::clock::Clock>,
        env: Arc<crate::env::RuntimeEnv>,
        options: CoreOptions,
    ) -> Self {
        let CoreOptions {
            frontend,
            startup_overrides,
            project,
            prompt_inputs,
            skills,
            mcp,
            workspace,
            config_args,
        } = options;
        let cwd = env.cwd().to_str().map(String::from).unwrap_or_default();
        let signals = signals::build_with_builtins(signals::SignalSeeds {
            vim_mode: "Insert".to_string(),
            mode: config.mode.as_str().to_string(),
            model: config.active_model().map(|model| model.key.clone()),
            reasoning: config.reasoning_effort.label().to_string(),
            cwd,
            session_title: String::new(),
            branch: String::new(),
            settings: config.settings.clone(),
        });
        let confirms = Confirms::new();
        let confirms_flag = confirms.is_clear_flag();
        let workspace_files = crate::workspace_files::WorkspaceFiles::new(env.state_dir().clone());
        let recent = crate::state::RecentStore::from_env(&env);
        let sessions = smelt_session::SessionStorage::new(env.state_dir().clone());
        let launcher = env
            .exe()
            .map(|exe| crate::sessions::launcher(exe, env.state_dir(), config_args));
        let host = crate::sessions::host(sessions.clone(), launcher);
        // Read before the struct literal moves `config` into the field below.
        let clipboard =
            crate::Clipboard::new(clipboard_sink(frontend, config.settings.system_clipboard));
        let mut permissions =
            crate::permissions::Permissions::with_credentials(smelt_paths::auth_dir());
        let projects = crate::projects::Projects::new(project);
        permissions.set_projects(&projects);
        Self {
            projects,
            native_session: None,
            native_processes: Vec::new(),
            agents: crate::agents::Agents::default(),
            actions: crate::actions::Actions::default(),
            config,
            startup_overrides,
            lua_generation: 0,
            confirms,
            questions: crate::questions::Questions::default(),
            clipboard,
            timers: Timers::new(Arc::clone(&clock)),
            signals,
            engine: EngineClient::new(engine, confirms_flag),
            frontend,
            prompt_inputs,
            skills,
            files: smelt_tools::fs::FileStateCache::new(),
            workspace_files,
            jobs: JobSupervisor::new(Arc::clone(&workspace)),
            workspace,
            session_control: crate::session_control::SessionControl::default(),
            permissions,
            mcp,
            started_at: clock.instant_now(),
            clock,
            recent,
            sessions,
            host,
            env,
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
        let open = self.prepare_session(records, persistence, origin);
        self.permissions.set_artifacts(open.artifacts_root());
        open
    }

    /// Prepare a candidate without changing the active session's permissions.
    pub fn prepare_session<R: smelt_session::RecordLog>(
        &self,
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
        smelt_session::OpenSession::new(session, records, self.sessions.clone(), persistence)
    }

    /// Start the access of another session, which has `projects` attached.
    /// Observations belong to the conversation, even for sessions in the same directory.
    pub fn reset_session_access(&mut self, projects: crate::projects::SavedProjects) {
        self.permissions.clear_approvals();
        self.reset_projects(projects);
        self.files = smelt_tools::fs::FileStateCache::new();
    }

    /// The past moment `at` in Unix milliseconds.
    pub fn unix_ms_at(&self, at: std::time::Instant) -> u64 {
        let ago = self.clock.instant_now().saturating_duration_since(at);
        protocol::clock::unix_time_ms(self.clock.as_ref()).saturating_sub(ago.as_millis() as u64)
    }

    /// Milliseconds since this runtime started, on the monotonic `clock`. The
    /// one animation clock: `smelt.time.monotonic_ms()` and paint `ctx.now_ms`.
    pub fn monotonic_ms(&self) -> u64 {
        self.clock
            .instant_now()
            .saturating_duration_since(self.started_at)
            .as_millis() as u64
    }

    /// The access level of the MCP tool `name`, when one exists.
    pub fn mcp_tool_access(&self, name: &str) -> Option<crate::permissions::Access> {
        Some(self.mcp.as_ref()?.tool(name)?.access())
    }

    /// Swap the clipboard sink to match the `system_clipboard` setting. Off
    /// installs a [`NullSink`] for the TUI so the kill ring stays purely
    /// internal (no OS clipboard read/write); on restores the frontend's
    /// default sink. Headless always keeps the subprocess clipboard sink.
    pub fn set_system_clipboard_enabled(&mut self, enabled: bool) {
        self.clipboard
            .swap_sink(clipboard_sink(self.frontend, enabled));
    }
}

/// Pick the clipboard sink for `frontend`. The TUI normally uses OSC 52 (works
/// over SSH/tmux), but falls back to a no-op [`NullSink`] when the user turns
/// off `system_clipboard`. Headless always uses the subprocess clipboard.
fn clipboard_sink(frontend: FrontendKind, system_clipboard: bool) -> Box<dyn crate::Sink + Send> {
    match frontend {
        FrontendKind::Headless => Box::new(SystemSink),
        _ if system_clipboard => Box::new(Osc52Sink),
        _ => Box::new(NullSink),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_sink_without_system_clipboard_is_internal_only() {
        // `system_clipboard = false` installs a `NullSink`: it never reads the
        // OS clipboard (so the paste-sync can't clobber the internal kill ring)
        // and its writes are no-ops.
        let mut sink = clipboard_sink(FrontendKind::Tui, false);
        assert_eq!(sink.read(), None);
        assert!(sink.write("anything").is_ok());
    }
}
