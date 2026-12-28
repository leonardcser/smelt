//! What a session and a UI have in common: config, services and signals.

use super::{
    runtime_state::RuntimeState, signals, signals::Signals, timers::Timers, StartupOverrides,
};
use smelt_tools::workspace::Workspace;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontendKind {
    /// A Lua subcommand, such as `smelt diff`, with a terminal UI but no
    /// session.
    Command,
    /// A session that UIs in other processes show.
    Session,
    /// A terminal UI for a session of another process on this machine.
    Viewer,
    /// The same for a session on another machine.
    RemoteViewer,
    /// A session that runs one message and that no UI shows.
    Headless,
}

impl FrontendKind {
    /// Whether a user can be in front of it, here or in a UI elsewhere.
    pub fn is_interactive(self) -> bool {
        self != Self::Headless
    }

    /// Whether this process runs the agent.
    pub fn runs_session(self) -> bool {
        matches!(self, Self::Session | Self::Headless)
    }

    /// Whether this process shows the session of another one.
    pub fn shows_session(self) -> bool {
        matches!(self, Self::Viewer | Self::RemoteViewer)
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
    /// The files and processes the session works on; the same one its Lua
    /// runtime uses.
    pub workspace: Arc<dyn Workspace>,
    /// The launch flags that select the config again, for sessions that this
    /// one starts.
    pub config_args: Vec<String>,
}

impl CoreOptions {
    pub fn new(
        shared: &crate::lua::LuaShared,
        startup_overrides: StartupOverrides,
        project: smelt_worktree::ProjectContext,
    ) -> Self {
        Self {
            frontend: shared.frontend(),
            workspace: shared.workspace(),
            config_args: shared.config_args(),
            startup_overrides,
            project,
        }
    }
}

pub struct Core {
    /// What keeps smelt busy besides a turn.
    pub busy: crate::busy::BusyStack,
    pub config: RuntimeState,
    pub startup_overrides: StartupOverrides,
    /// Identity of the committed Lua generation. Candidate callbacks compare
    /// against this before performing runtime-only effects.
    pub lua_generation: u64,
    pub timers: Timers,
    pub signals: Signals,
    pub frontend: FrontendKind,
    pub projects: crate::projects::Projects,
    pub workspace_files: crate::workspace_files::WorkspaceFiles,
    /// The files and processes the session works on.
    pub workspace: Arc<dyn Workspace>,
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
    pub peers: Arc<crate::peers::Peers>,
    /// Process-level env snapshot: pid, home, xdg dirs, working directory,
    /// available parallelism. Callers read here instead of touching
    /// `std::env` / `std::process` directly.
    pub env: Arc<crate::env::RuntimeEnv>,
}

impl Core {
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
        self.set_model_selection(crate::ModelSelectionState {
            requested_key: Some(active.key.clone()),
            requested_by: source,
            active: Some(active),
        });
    }

    pub fn set_model_selection(&mut self, selection: crate::ModelSelectionState) {
        self.config
            .set_model_selection(selection, &self.startup_overrides);
    }

    pub fn new(
        config: RuntimeState,
        clock: Arc<dyn protocol::clock::Clock>,
        env: Arc<crate::env::RuntimeEnv>,
        options: CoreOptions,
    ) -> Self {
        let CoreOptions {
            frontend,
            startup_overrides,
            project,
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
        let workspace_files = crate::workspace_files::WorkspaceFiles::new(env.state_dir().clone());
        let recent = crate::state::RecentStore::from_env(&env);
        let sessions = smelt_session::SessionStorage::new(env.state_dir().clone());
        let peers = Arc::new(crate::peers::Peers::new(clock.clone()));
        let sent = peers.clone();
        let host = crate::sessions::here(env.state_dir(), env.exe(), config_args)
            .on_message_sent(move |from, to| sent.sent(from, to));
        Self {
            projects: crate::projects::Projects::new(project),
            busy: Default::default(),
            config,
            startup_overrides,
            lua_generation: 0,
            timers: Timers::new(Arc::clone(&clock)),
            signals,
            frontend,
            workspace_files,
            workspace,
            started_at: clock.instant_now(),
            clock,
            recent,
            sessions,
            host,
            peers,
            env,
        }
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
}
