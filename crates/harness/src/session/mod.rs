//! The session: it runs the agent and keeps its history, whoever looks at it.
//!
//! It knows no screen, prompt or window. UIs in other processes follow its
//! feed and send it what their users do.

pub(crate) mod actions;
pub mod agent;
mod agent_transcripts;
pub mod api;
mod asks;
pub(crate) mod changes;
mod clients;
pub mod commands;
pub mod config;
pub mod context_window;
pub(crate) mod control;
pub mod conversation;
pub mod custom_commands;
pub mod cwd;
mod drafts;
mod engine_events;
mod exit;
pub(crate) mod feed;
pub mod file_ref;
pub mod handoff;
pub mod history;
mod history_archive;
mod host_dispatch;
mod input;
pub(crate) mod inspect;
mod lifetime;
pub mod lua;
mod managed_models;
mod native_policy;
mod notes;
mod notices;
pub(crate) mod observe;
mod once;
mod pending;
mod permissions;
mod platform_runtime;
mod prompt;
pub mod queue;
mod request_hooks;
mod request_input;
pub mod rewind;
mod run;
pub mod runtime_sync;
mod saved_queue;
mod selection;
pub mod sender;
mod session_info;
pub mod session_load;
mod sleep_inhibit;
pub mod status;
pub(crate) mod submissions;
#[cfg(any(test, feature = "harness"))]
mod testing;
#[cfg(test)]
mod tests;
mod tools;
mod transcript;
pub mod turn;
pub(crate) mod viewers;
pub mod working;

pub use agent::CommandScope;
pub use inspect::models;
pub use lifetime::Stay;
pub use once::Report;
pub use queue::QueuedInput;
pub use run::RunOptions;

use sender::Sender;
use smelt_core::busy::BusyToken;
use smelt_core::lua::{Invocation, LuaController, LuaGeneration, LuaRuntime};
use smelt_core::part::Part;
use smelt_core::prompt_inputs::PromptInputs;
use smelt_core::signals::NoticeEvent;
use smelt_core::{
    Core, CoreOptions, RuntimeSelections, RuntimeState, SessionCore, StartupOverrides,
};
use smelt_lifecycle::{AutoReload, Lifecycle, PreparedProject, WatchPaths, Workspace};
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub struct SessionOptions {
    pub events: Option<(UnboundedSender<Event>, UnboundedReceiver<Event>)>,
    pub managed_models: Option<smelt_core::managed_models::ManagedModels>,
    pub mcp: Option<Arc<smelt_mcp::McpManager>>,
    pub prompt_inputs: Option<PromptInputs>,
    /// Remembered startup selections applied after generation-zero Lua has
    /// declared the final model and mode catalogs.
    pub startup_selections: RuntimeSelections,
    pub persistence: smelt_session::SessionPersistence,
    pub origin: smelt_session::SessionOrigin,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            events: None,
            managed_models: None,
            mcp: None,
            prompt_inputs: None,
            startup_selections: RuntimeSelections::default(),
            persistence: smelt_session::SessionPersistence::Persistent,
            origin: Default::default(),
        }
    }
}

pub struct Session {
    pub core: SessionCore,
    pub conversation: conversation::Conversation,
    pub clients: clients::Clients,
    pub lua: LuaController<LuaRuntime>,
    pub lifecycle: Lifecycle<config::CwdOwner>,
    /// The project the last request ran in, for as long as nothing of it
    /// changes.
    prepared_project: Option<PreparedProject>,
    /// The directory of the opened session, if it is gone.
    unavailable_cwd: Option<std::path::PathBuf>,
    /// Commands that Lua queued.
    commands: VecDeque<Invocation>,
    /// How the session starts smelt again.
    program: smelt_lifecycle::exit::Program,
    /// The requested exit, once there is one.
    exit: Option<exit::Exit>,
    /// Whether `/control` turned local control on or off, until smelt exits.
    pub control_override: Option<bool>,
    /// A plugin takes messages from other agents.
    pub accepts_messages: bool,
    pub pending_session_save: bool,
    pub working: working::WorkingState,
    host_work: host_dispatch::HostWorkState,
    native: engine_events::NativeSession,
    platform: platform_runtime::PlatformRuntime,
    context_window: context_window::ContextWindowController,
    lifetime: lifetime::Lifetime,
    pending_rewind: Option<rewind::PendingRewind>,
    rewind_work: smelt_session::latest_work::LatestWork,
    managed_models: managed_models::ManagedModelState,
    /// Whether a turn already waited for the MCP servers to connect.
    mcp_awaited: bool,
    /// Shows that the first turn still waits for them.
    mcp_wait: Option<BusyToken>,
    /// API base endpoint-shape warnings already surfaced this session.
    pub api_base_normalization_warnings: HashSet<String>,
    /// Mode and reasoning choices the engine has not heard of yet.
    runtime_sync: runtime_sync::RuntimeSync,
    /// The shell command that the user runs with `!`.
    exec: Option<commands::Exec>,
    /// The steer to interrupt the turn for, once that loses nothing.
    interrupting_steer: Option<protocol::SteerId>,
    /// The steer that the agent reads next, as nothing blocks it.
    cleared_steer: Option<protocol::SteerId>,
    /// Takes the input that the request under way gives back.
    sender: Option<Sender>,
    /// Takes the queued input that the engine still holds.
    unqueued_by: Option<Sender>,
    /// When the user last did something, or the session started.
    pub last_input: Instant,
}

#[derive(Debug)]
pub enum Event {
    ManagedModelsRefreshCompleted {
        token: smelt_core::managed_models::RefreshToken,
        outcome: smelt_llm::auth::ManagedModelsRefreshOutcome,
    },
    ManagedModelsRetry {
        provider: smelt_llm::auth::AuthProvider,
        auth_revision: u64,
        desired_revision: u64,
    },
    ClaudeCodeModelsListed(Result<Vec<protocol::ModelMetadata>, String>),
    ManagedAuthChecked {
        snapshots: Vec<(
            smelt_llm::auth::AuthProvider,
            Option<u64>,
            Vec<protocol::ModelMetadata>,
        )>,
    },
    McpStartupReady {
        readiness: smelt_mcp::McpReadiness,
    },
    TurnInputPrepared(Box<agent::TurnInputPrepared>),
    OwnershipRecoveryReady,
    ContextWindow(Box<context_window::ContextWindowUpdate>),
    RewindPrepared(Box<rewind::RewindWorkerResult>),
    /// The shell command that the session ran for its process ended.
    ShellEnded(smelt_core::host::ExitStatus),
    /// A signal asks the process to end.
    Terminate,
}

impl Session {
    pub fn new(
        config: RuntimeState,
        startup_overrides: StartupOverrides,
        engine: engine::EngineHandle,
        lua: LuaRuntime,
        clock: Arc<dyn protocol::clock::Clock>,
        env: Arc<smelt_core::env::RuntimeEnv>,
        options: SessionOptions,
    ) -> Self {
        debug_assert!(
            lua.shared().frontend().runs_session(),
            "the Lua runtime was made for a UI"
        );
        lua.shared().set_clock(Arc::clone(&clock));
        let SessionOptions {
            events,
            managed_models,
            mcp,
            prompt_inputs,
            startup_selections,
            persistence,
            origin,
        } = options;
        let cwd = env.cwd();
        let workspace = Workspace::new(cwd.to_string_lossy().into_owned());
        let project = smelt_worktree::project_context(
            workspace.cwd_path(),
            Some(std::path::Path::new(&config.settings.worktree_root)),
        );
        let started_at = clock.instant_now();
        let managed_models =
            managed_models.unwrap_or_else(smelt_core::managed_models::ManagedModels::empty);
        let mode = config.mode.clone();
        let reasoning_effort = config.reasoning_effort.clone();
        let auto_reload = config.settings.auto_reload;
        let prompt_inputs = prompt_inputs
            .unwrap_or_else(|| PromptInputs::unread(Arc::clone(&env), Default::default()));
        let working = working::WorkingState::new(Arc::clone(&clock));
        let options = CoreOptions::new(lua.shared(), startup_overrides, project);
        let core = Core::new(config, clock, env, options);
        let mut core = SessionCore::new(core, engine, prompt_inputs, mcp);
        let open = core.open_session(
            crate::transcript::SessionTranscript::default(),
            persistence,
            origin,
        );
        let (job_completions, completed_jobs) = tokio::sync::mpsc::unbounded_channel();
        core.jobs.set_completion_sender(job_completions);
        let platform = platform_runtime::PlatformRuntime::new(
            core.frontend
                .is_interactive()
                .then(|| platform_runtime::status_publisher(&core.env))
                .flatten(),
            completed_jobs,
            events,
        );
        let lua = LuaController::new(LuaGeneration::early(lua, Some(&cwd)));
        let watched = WatchPaths::from_manifest(
            lua.manifest.roots.clone(),
            lua.manifest.target_cwd.as_deref(),
        );
        let lifecycle = Lifecycle::new(
            workspace,
            AutoReload::new(auto_reload, watched),
            startup_selections,
        );
        Self {
            core,
            conversation: conversation::Conversation::new(open, mode, reasoning_effort),
            clients: Default::default(),
            lua,
            lifecycle,
            prepared_project: None,
            unavailable_cwd: None,
            commands: VecDeque::new(),
            program: smelt_lifecycle::exit::Program::resolve(),
            exit: None,
            control_override: None,
            accepts_messages: false,
            pending_session_save: false,
            working,
            host_work: Default::default(),
            native: Default::default(),
            context_window: Default::default(),
            platform,
            lifetime: Default::default(),
            pending_rewind: None,
            rewind_work: Default::default(),
            managed_models: managed_models::ManagedModelState::new(managed_models, started_at),
            mcp_awaited: false,
            mcp_wait: None,
            api_base_normalization_warnings: HashSet::new(),
            runtime_sync: Default::default(),
            exec: None,
            interrupting_steer: None,
            cleared_steer: None,
            sender: None,
            unqueued_by: None,
            last_input: started_at,
        }
    }
}

impl Part for Session {
    type Runtime = LuaRuntime;

    fn parts(&self) -> (&Core, &LuaController<LuaRuntime>) {
        (&self.core, &self.lua)
    }

    fn parts_mut(&mut self) -> (&mut Core, &mut LuaController<LuaRuntime>) {
        (&mut self.core, &mut self.lua)
    }

    fn enter<R>(&mut self, body: impl FnOnce() -> R) -> R {
        lua::scope(self, body)
    }

    fn flush_lua_callbacks(&mut self) {
        self.run_queued_lua();
    }

    fn emit_notice(&mut self, notice: NoticeEvent) {
        self.report_notice(&notice);
        self.core.signals.emit_dyn("notice", Rc::new(notice));
    }

    fn queues_lua_work(&self) -> bool {
        !self.commands.is_empty()
    }
}
