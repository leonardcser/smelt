//! Shared Lua state: the `Arc<LuaShared>` that outlives callbacks and lets tokio tasks post resume payloads.

use super::command_line::{CommandArgs, CommandSpec, FlagSpec, FlagValue};
use super::hooks::HookRegistry;
use super::registry::Registry;
use super::{LuaHandle, LuaHandleLedger, LuaTaskRuntime, TaskEvent};
use crate::messages::Notice;
use smelt_tools::file_rules::FileRules;
use smelt_transcript::transcript_model::ViewState;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Lua-allocated `BufId`s start here so they can never collide with the
/// Rust-side block-buffer id space (which begins at 1 and grows slowly).
/// The id range is how `smelt_edit::buf_owner` tells Lua buffers, which
/// retire with their generation, from the host's.
pub const LUA_BUF_ID_BASE: u64 = 1u64 << 32;

/// Boot-time phase. Used by Lua API guards to refuse phase-sensitive
/// calls outside their valid window (e.g. `cli.register_flag` only runs
/// in `Early`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// `early.lua` is being evaluated. Only a restricted `smelt` table
    /// is visible; phase-sensitive APIs (`builtins`, `cli`, future
    /// pre-boot interceptors) are usable here.
    Early = 0,
    /// Autoload has run and `init.lua` is being evaluated. Full `smelt`
    /// surface is available.
    Init = 1,
    /// Steady state - the agent is running. Plugins added at this stage
    /// (e.g. from a `/cmd` handler) execute the same way as `Init`.
    Running = 2,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Early => "early",
            Phase::Init => "init",
            Phase::Running => "running",
        }
    }
    fn from_u8(n: u8) -> Self {
        match n {
            0 => Phase::Early,
            1 => Phase::Init,
            _ => Phase::Running,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandBusyBehavior {
    Run,
    Reject,
    QueueRequest,
    QueueCommand,
}

impl CommandBusyBehavior {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "run" => Ok(Self::Run),
            "reject" => Ok(Self::Reject),
            "queue_request" => Ok(Self::QueueRequest),
            "queue_command" => Ok(Self::QueueCommand),
            other => Err(format!(
                "invalid busy behavior {other:?}; expected run, reject, queue_request, or queue_command"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CommandBusyBehavior::Run => "run",
            CommandBusyBehavior::Reject => "reject",
            CommandBusyBehavior::QueueRequest => "queue_request",
            CommandBusyBehavior::QueueCommand => "queue_command",
        }
    }

    /// Whether the command waits for the agent instead of running at once.
    pub fn queues(self) -> bool {
        matches!(self, Self::QueueRequest | Self::QueueCommand)
    }
}

pub struct RegisteredCommand {
    pub handle: LuaHandle,
    pub description: Option<String>,
    pub args: Vec<String>,
    pub args_fn: Option<LuaHandle>,
    /// Completion providers keyed by positional index or `rest`.
    pub complete: Option<LuaHandle>,
    pub busy: CommandBusyBehavior,
    pub busy_fn: Option<LuaHandle>,
    pub startup_ok: bool,
    pub headless: bool,
    pub control: bool,
    /// If true, hidden from the completer but still dispatchable by name.
    pub hidden: bool,
    /// It acts for the agent, so a UI elsewhere has the session run it.
    pub in_session: bool,
    /// How the handler reads operands and flags.
    pub spec: Option<CommandSpec>,
}

impl RegisteredCommand {
    pub fn available(&self, frontend: crate::FrontendKind) -> bool {
        self.headless || frontend.is_interactive()
    }
}

pub struct RegisteredWinRenderer {
    pub handle: LuaHandle,
    pub dirty: bool,
    /// Content width and window bounds used by the last render. A popup
    /// can switch sides of its input without changing size.
    pub rendered_geometry: Option<[u16; 5]>,
}

/// One tool registered with `smelt.tools.register`.
pub struct RegisteredTool {
    /// The definition table as registered, for `smelt.tools.get`.
    pub definition: LuaHandle,
    /// What the engine and the model see.
    pub spec: protocol::ToolDef,
    pub access: ToolAccess,
    pub watchdog: ToolWatchdog,
    pub execute: LuaHandle,
    pub paths: Option<LuaHandle>,
    /// Without one, `smelt.tools.default_summary` describes a call.
    pub summary: Option<LuaHandle>,
    pub prepare: Option<LuaHandle>,
    pub preflight: Option<LuaHandle>,
    pub preview: Option<LuaHandle>,
    pub preview_output: Option<LuaHandle>,
}

/// What a call of a tool may change.
pub enum ToolAccess {
    Fixed(crate::permissions::Access),
    /// `access(args, mode)`, for tools whose arguments decide it.
    Declared(LuaHandle),
}

/// When a tool call that has not finished is cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolWatchdog {
    pub timeout_ms: u64,
    pub max_ms: u64,
    /// The argument that sets the deadline of a call.
    pub arg: String,
    pub arg_scale_ms: u64,
    pub grace_ms: u64,
}

impl Default for ToolWatchdog {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            max_ms: 600_000,
            arg: "timeout_ms".into(),
            arg_scale_ms: 1,
            grace_ms: 0,
        }
    }
}

impl ToolWatchdog {
    /// The deadline of a call with `args`, or `None` when it may run forever.
    pub fn deadline_ms(&self, args: &HashMap<String, serde_json::Value>) -> Option<u64> {
        let timeout_ms = args
            .get(&self.arg)
            .and_then(serde_json::Value::as_u64)
            .map_or(self.timeout_ms, |requested| {
                requested.saturating_mul(self.arg_scale_ms.max(1))
            })
            .min(self.max_ms.max(1))
            .saturating_add(self.grace_ms);
        (timeout_ms > 0).then_some(timeout_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGroupSpec {
    pub name: String,
    pub priority: i64,
    pub min: usize,
    /// None keeps the group off until settings give it a view.
    pub default_view: Option<ViewState>,
    pub selector: TranscriptGroupSelector,
    pub bucket: Option<TranscriptGroupBucket>,
    /// Blocks a run continues through when a matching block follows.
    pub through: Vec<TranscriptGroupSelector>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGroupSelector {
    pub kind: Option<String>,
    pub name: Option<String>,
    pub names: Vec<String>,
    pub terminal: Option<bool>,
    pub fields: Vec<TranscriptGroupFieldMatch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGroupFieldMatch {
    pub field: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGroupBucket {
    pub fields: Vec<String>,
}

pub const MAX_LUA_WORK_PER_PUMP: usize = 256;
pub const LUA_WORK_BATCH: usize = 64;
const LUA_PUMP_TIME: std::time::Duration = std::time::Duration::from_millis(8);

struct LuaWorkQuota {
    remaining: usize,
    deadline: Option<std::time::Instant>,
}

impl LuaWorkQuota {
    fn available(&self) -> bool {
        self.remaining > 0
            && self
                .deadline
                .is_none_or(|deadline| std::time::Instant::now() < deadline)
    }
}

/// Nested drivers share one quota; only the root driver resets it on return.
pub struct LuaWorkGuard {
    shared: Arc<LuaShared>,
    pub root: bool,
}

impl Drop for LuaWorkGuard {
    fn drop(&mut self) {
        if self.root {
            *self
                .shared
                .work_quota
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
        }
    }
}

/// All shared state between Lua closures and the app loop.
pub struct LuaShared {
    pub commands: Mutex<Registry<RegisteredCommand>>,
    /// Send+Sync mirror of `commands`' key set. Host code can recognize a
    /// command without touching the `!Send` Lua handler stored with it.
    pub command_names: crate::commands::CommandNames,
    pub keymaps: Mutex<super::keymaps::Keymaps>,
    /// Canonical single-token expansion for `<leader>` in keymap registrations.
    /// Matches nvim's default leader (`\\`) unless user config sets another token.
    pub keymap_leader: Mutex<String>,
    /// Retained per-window render callbacks keyed by raw `WinId.0`. A callback
    /// runs after registration, explicit invalidation, or a resolved size change;
    /// its backing buffer remains authoritative between runs.
    pub win_renderers: Mutex<HashMap<u64, RegisteredWinRenderer>>,
    /// Set when Lua may have changed what windows show, until the host
    /// schedules the frame that paints it.
    frame_requested: AtomicBool,
    pub tools: Mutex<Registry<RegisteredTool>>,
    pub(crate) tool_preparations: Mutex<HashMap<protocol::InvocationId, ToolPreparation>>,
    pub transcript_renderer: Mutex<Option<LuaHandle>>,
    pub transcript_groups: Mutex<Registry<TranscriptGroupSpec>>,
    /// Default views that tool presentations declare, by tool name.
    pub transcript_tool_views: Mutex<HashMap<String, ViewState>>,
    /// Transcript block roles bound to each vim block-motion key (`[u`, `]u`).
    pub transcript_block_kinds: Mutex<HashMap<char, Vec<&'static str>>>,
    /// Rows at the top of the transcript viewport that overlays cover; block
    /// jumps and reveals keep their target below them.
    pub transcript_top_inset: AtomicU64,
    pub callbacks: Mutex<HashMap<u64, LuaHandle>>,
    /// Callbacks registered for `smelt.engine.ask`. Separate from
    /// `callbacks` so auxiliary dispatch cannot accidentally fire a
    /// paint/win/overlay handler that happens to share an id namespace:
    /// the two maps allocate ids from the same `next_id` counter but each
    /// call_id only ever lands in one of them.
    pub ask_callbacks: Mutex<HashMap<u64, AskCallbacks>>,
    /// Generation-local follow-up or pause recovery, scoped by session and continuation token.
    /// Separate from busy work so the scheduler can still observe idle time.
    pub scheduled_continuation: Mutex<Option<(String, u64)>>,
    /// Lives on the shared arc (not `LuaTaskRuntime`) so a coroutine inside `drive_tasks`
    /// can mint an id without re-entering the `tasks` mutex.
    next_external_id: AtomicU64,
    pub tasks: Mutex<LuaTaskRuntime>,
    work_quota: Mutex<Option<LuaWorkQuota>>,
    /// Resume-events for Lua coroutines; pumped on wakeup/tick.
    pub task_inbox: Mutex<VecDeque<TaskEvent>>,
    /// Cross-thread inbox: other threads push `(external_id, value)`; the
    /// main loop builds each value and resumes its task.
    pub resume_inbox: Arc<Mutex<VecDeque<(u64, ResumeValue)>>>,
    /// Host work whose payload is not yet in `resume_inbox`.
    jobs_in_flight: Arc<AtomicUsize>,
    /// Wakes the main loop when a coroutine resume payload is queued.
    waker: Waker,
    pub providers: Mutex<Registry<crate::config::ProviderConfig>>,
    /// Agent modes registered with `smelt.mode.register`.
    pub modes: Mutex<Registry<crate::modes::Mode>>,
    /// Path rules set with `smelt.permissions.paths`.
    pub path_rules: Mutex<crate::permissions::RuleSet>,
    /// What searches look at, set with `smelt.files.rules`.
    pub file_rules: Mutex<FileRuleSets>,
    /// The sandbox of each running tool call: the commands it starts run in
    /// it. Released with the call's preparation.
    pub(crate) call_sandboxes: Mutex<HashMap<protocol::InvocationId, CallSandbox>>,
    pub mcp_configs: Mutex<Registry<smelt_mcp::McpServerConfig>>,
    /// Generation-local desired LSP declaration. Loading Lua never mutates the
    /// stable manager; the app applies this value only after commit.
    pub lsp_config: Mutex<crate::lsp::LspConfig>,
    pub settings_overrides: Mutex<HashMap<String, crate::config::SettingValue>>,
    pub defaults: Mutex<crate::config::DefaultsConfig>,
    pub remember: Mutex<crate::config::RememberConfig>,
    /// Bundled `smelt.<dotted>` module names the user has opted out of via
    /// `smelt.builtins.disable{}` in `early.lua`. Read by `autoload_modules`
    /// to skip the matching `require()` calls. Names use the dotted module
    /// form, e.g. `"smelt.tools.web_search"`, `"smelt.commands.compact"`.
    pub disabled_modules: Mutex<HashSet<String>>,
    /// CLI flag specs registered from `early.lua` via `smelt.cli.register_flag`.
    /// The main binary reads this after the early phase and parses argv with
    /// these flags next to its own.
    pub cli_flag_specs: Mutex<Vec<FlagSpec>>,
    /// CLI flag *values* parsed from argv after `early.lua` declared them.
    /// Populated by the main binary; read by `smelt.cli.get(name)`.
    pub cli_flag_values: Mutex<HashMap<String, FlagValue>>,
    /// Subcommands registered from `early.lua` via `smelt.cli.register_command`.
    pub cli_command_specs: Mutex<Vec<CommandSpec>>,
    /// The Lua subcommand this process was launched for. Populated by the
    /// main binary; read by `smelt.cli.command()`.
    pub cli_command: Mutex<Option<CommandArgs>>,
    /// Every callback-list surface, grouped under one struct so registration
    /// and cleanup use one shared pattern.
    pub hooks: Hooks,
    /// Filesystem subscriptions registered through `smelt.fs.watch`.
    pub watchers: Mutex<crate::lua::watchers::Watchers>,
    /// Child processes started through `smelt.process.spawn`. Dropping an
    /// entry kills its process. `next_child_id` mints fresh ids.
    pub children: Mutex<HashMap<u64, crate::lua::children::ChildEntry>>,
    pub next_child_id: AtomicU64,
    /// Whether this generation is live: external effects apply and
    /// live-only APIs work. Cleared while it loads as a candidate; its VM
    /// reads the same flag.
    live: Arc<AtomicBool>,
    candidate_skills: Mutex<Option<Arc<crate::skills::SkillLoader>>>,
    staged_logs: Mutex<Vec<(protocol::log::Level, String, serde_json::Value)>>,
    staged_notices: Mutex<Vec<Notice>>,
    /// Environment writes made while external effects are staged. `None`
    /// records a removal. Applied when the generation activates.
    staged_env: Mutex<BTreeMap<String, Option<String>>>,
    /// Runtime-owned home used by path expansion and display callbacks.
    runtime_home: Mutex<PathBuf>,
    /// The user `init.lua` this runtime loads, if any. Mirrors the runtime's
    /// load paths for API callbacks.
    init_lua_path: Mutex<Option<PathBuf>>,
    /// The command-line arguments that select this runtime's config.
    config_args: Mutex<Vec<String>>,
    /// Runtime-owned project cwd used by candidate and committed generations.
    project_cwd: Mutex<PathBuf>,
    /// Current boot phase. Phase-sensitive APIs use this to gate their
    /// behavior (refuse-when-late or warn-when-late). Defaults to `Early`;
    /// the runtime promotes it to `Init` before autoload and `Running` once
    /// the agent loop is live.
    phase: AtomicU8,
    generation_id: AtomicU64,
    /// Services every generation of the session shares.
    pub session: SessionServices,
}

pub(crate) struct ToolPreparation {
    pub scope: super::task::TaskScope,
    pub value: mlua::Table,
    pub tool: String,
    pub workspace: Option<crate::projects::WorkspaceUpdate>,
}

/// The sandbox the commands of one tool call run in: the most the call may
/// do without asking, in the mode it runs in.
#[derive(Debug, Clone)]
pub(crate) struct CallSandbox {
    pub access: crate::permissions::Access,
    pub mode: protocol::AgentMode,
}

/// Registry entry for one `smelt.engine.ask` request. Response and
/// streaming callbacks share a lifecycle: deltas may fire many times, and
/// the final response removes the whole entry.
pub struct AskCallbacks {
    pub response: Option<LuaHandle>,
    pub delta: Option<LuaHandle>,
    pub rejected: Option<LuaHandle>,
    /// `smelt.Guard` table; once it is dead no callback fires.
    pub guard: Option<LuaHandle>,
}

/// Every hook-registry surface bundled into one struct. New callback streams
/// get a field here rather than a fresh `HookRegistry` on `LuaShared`.
#[derive(Default)]
pub struct Hooks {
    /// `smelt.engine.on_response(fn)` registry.
    pub response: Arc<HookRegistry>,
    /// `smelt.engine.on_context_limit(fn)` registry. Engine consults
    /// these in registration order when a provider returns a
    /// context-window error mid-turn; the first hook to return a
    /// non-nil messages array wins. Always uses `name = ""`.
    pub context_limit: Arc<HookRegistry>,
    /// `smelt.engine.on_prepare_request(fn)` registry. Engine
    /// consults these immediately before each model request so plugins
    /// can replace an oversized conversation before the provider sees it.
    /// Always uses `name = ""`.
    pub prepare_request: Arc<HookRegistry>,
    /// `smelt.files.filter(fn)` registry.
    pub file_filter: Arc<HookRegistry>,
}

/// The file rules of the searches the user runs, and of those the agent runs.
pub struct FileRuleSets {
    pub user: Arc<FileRules>,
    pub agent: Arc<FileRules>,
}

impl Default for FileRuleSets {
    fn default() -> Self {
        Self {
            user: Arc::new(FileRules::generated()),
            agent: Arc::new(FileRules::version_control()),
        }
    }
}

/// Launch declarations frozen after the early phase. Every generation of the
/// session installs these after its own early files ran, so CLI flags,
/// subcommands and builtin opt-outs stay what argv was parsed against.
#[derive(Clone, Default)]
pub struct LaunchInputs {
    pub disabled_modules: HashSet<String>,
    pub cli_flag_specs: Vec<FlagSpec>,
    pub cli_flag_values: HashMap<String, FlagValue>,
    pub cli_command_specs: Vec<CommandSpec>,
    pub cli_command: Option<CommandArgs>,
}

/// Services owned by the session. Built once at launch and handed to every
/// Lua generation; everything else on [`LuaShared`] belongs to one
/// generation and starts empty.
#[derive(Clone)]
pub struct SessionServices {
    pub usage: engine::quota::Reports,
    /// Stable session service used by committed LSP calls.
    pub lsp: Arc<crate::lsp::LspManager>,
    pub messages: Arc<Mutex<crate::messages::Messages>>,
    /// Starts at `LUA_BUF_ID_BASE` so Lua-allocated `BufId`s never collide
    /// with Rust-side buffers, nor candidate allocations with resources the
    /// committed generation retains.
    pub next_buf_id: Arc<AtomicU64>,
    pub next_callback_id: Arc<AtomicU64>,
    /// Bumped on every change, so transcript caches never match across
    /// generations.
    pub transcript_renderer_generation: Arc<AtomicU64>,
    pub transcript_groups_generation: Arc<AtomicU64>,
    /// Clock used by transcript rendering without re-entering the scoped
    /// frontend host.
    clock: Arc<Mutex<Arc<dyn protocol::clock::Clock>>>,
    /// Wall-clock limit of one pump; `None` bounds it by work count alone.
    pump_time: Arc<Mutex<Option<std::time::Duration>>>,
    lua_handle_ledger: Arc<LuaHandleLedger>,
    pub(crate) http_client: Arc<smelt_tools::http::Client>,
    /// The files and processes the session works on.
    workspace: Arc<dyn smelt_tools::workspace::Workspace>,
    /// Launch declarations, frozen once argv was parsed against them.
    launch: Arc<std::sync::OnceLock<LaunchInputs>>,
    /// The diffs that UIs elsewhere show.
    pub(crate) kept_diffs: Arc<super::kept_diffs::KeptDiffs>,
    /// What this process is to the session. The launcher knows it before any
    /// config loads.
    frontend: Arc<Mutex<crate::FrontendKind>>,
}

impl Default for SessionServices {
    fn default() -> Self {
        Self::for_frontend(crate::FrontendKind::Tui)
    }
}

impl SessionServices {
    /// Fresh services for a session hosted by `frontend`.
    pub fn for_frontend(frontend: crate::FrontendKind) -> Self {
        Self::in_workspace(
            frontend,
            Arc::new(smelt_tools::workspace::LocalWorkspace::new()),
        )
    }

    /// Create these before loading project Lua, so even startup calls use the session workspace.
    pub fn in_workspace(
        frontend: crate::FrontendKind,
        workspace: Arc<dyn smelt_tools::workspace::Workspace>,
    ) -> Self {
        Self {
            usage: engine::quota::Reports::default(),
            lsp: Arc::new(crate::lsp::LspManager::default()),
            messages: Arc::new(Mutex::new(crate::messages::Messages::new())),
            next_buf_id: Arc::new(AtomicU64::new(LUA_BUF_ID_BASE)),
            next_callback_id: Arc::new(AtomicU64::new(1)),
            transcript_renderer_generation: Arc::new(AtomicU64::new(0)),
            transcript_groups_generation: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(Mutex::new(Arc::new(protocol::clock::RealClock))),
            pump_time: Arc::new(Mutex::new(Some(LUA_PUMP_TIME))),
            lua_handle_ledger: Arc::new(LuaHandleLedger::default()),
            http_client: Arc::new(smelt_tools::http::Client::default()),
            workspace,
            launch: Arc::new(std::sync::OnceLock::new()),
            kept_diffs: Arc::default(),
            frontend: Arc::new(Mutex::new(frontend)),
        }
    }
}

impl Default for LuaShared {
    fn default() -> Self {
        Self::new(&SessionServices::default())
    }
}

impl LuaShared {
    /// The agent that provider `name` runs: by its registered type, or else by
    /// the type its name spells, as for the providers smelt adds itself.
    pub fn agent_of_provider(&self, name: &str) -> Option<smelt_llm::AgentKind> {
        let providers = lock(&self.providers);
        let provider_type = providers
            .get(name)
            .and_then(|provider| provider.provider_type.as_deref())
            .unwrap_or(name);
        smelt_llm::BackendKind::agent_of(provider_type)
    }

    /// Registered providers that run an agent, with the agent.
    pub fn agent_providers(&self) -> Vec<(String, smelt_llm::AgentKind)> {
        let providers = lock(&self.providers);
        providers
            .values()
            .filter_map(|provider| {
                let agent = smelt_llm::BackendKind::agent_of(provider.provider_type.as_deref()?)?;
                Some((provider.name.clone()?, agent))
            })
            .collect()
    }

    /// Registries for one generation of `session`. Session services are
    /// shared; every other field starts empty.
    pub fn new(session: &SessionServices) -> Self {
        Self {
            session: session.clone(),
            commands: Mutex::default(),
            command_names: Arc::new(Mutex::new(HashSet::new())),
            keymaps: Mutex::default(),
            keymap_leader: Mutex::new("\\".to_string()),
            win_renderers: Mutex::new(HashMap::new()),
            frame_requested: AtomicBool::new(false),
            tools: Mutex::default(),
            tool_preparations: Mutex::new(HashMap::new()),
            transcript_renderer: Mutex::new(None),
            transcript_groups: Mutex::default(),
            transcript_tool_views: Mutex::new(HashMap::new()),
            transcript_block_kinds: Mutex::new(HashMap::new()),
            transcript_top_inset: AtomicU64::new(0),
            callbacks: Mutex::new(HashMap::new()),
            ask_callbacks: Mutex::new(HashMap::new()),
            scheduled_continuation: Mutex::new(None),
            next_external_id: AtomicU64::new(1),
            tasks: Mutex::new(LuaTaskRuntime::new()),
            work_quota: Mutex::new(None),
            task_inbox: Mutex::new(VecDeque::new()),
            resume_inbox: Arc::new(Mutex::new(VecDeque::new())),
            jobs_in_flight: Arc::new(AtomicUsize::new(0)),
            waker: Waker::default(),
            providers: Mutex::default(),
            modes: Mutex::default(),
            path_rules: Mutex::new(crate::permissions::RuleSet::default()),
            file_rules: Mutex::new(FileRuleSets::default()),
            call_sandboxes: Mutex::new(HashMap::new()),
            mcp_configs: Mutex::default(),
            lsp_config: Mutex::new(crate::lsp::LspConfig {
                servers: HashMap::new(),
            }),
            settings_overrides: Mutex::new(HashMap::new()),
            defaults: Mutex::new(crate::config::DefaultsConfig::default()),
            remember: Mutex::new(crate::config::RememberConfig::default()),
            disabled_modules: Mutex::new(HashSet::new()),
            cli_flag_specs: Mutex::new(Vec::new()),
            cli_flag_values: Mutex::new(HashMap::new()),
            cli_command_specs: Mutex::new(Vec::new()),
            cli_command: Mutex::new(None),
            hooks: Hooks::default(),
            watchers: Default::default(),
            children: Mutex::new(HashMap::new()),
            next_child_id: AtomicU64::new(1),
            live: Arc::new(AtomicBool::new(true)),
            candidate_skills: Mutex::new(None),
            staged_logs: Mutex::new(Vec::new()),
            staged_notices: Mutex::new(Vec::new()),
            staged_env: Mutex::new(BTreeMap::new()),
            runtime_home: Mutex::new(PathBuf::new()),
            init_lua_path: Mutex::new(None),
            config_args: Mutex::new(Vec::new()),
            project_cwd: Mutex::new(PathBuf::new()),
            phase: AtomicU8::new(Phase::Early as u8),
            generation_id: AtomicU64::new(0),
        }
    }

    /// Make `files` follow the rules and filters of this generation, once it
    /// is live.
    pub fn configure_file_search(&self, files: &mut crate::workspace_files::WorkspaceFiles) {
        if self.is_live() {
            files.configure(&lock(&self.file_rules).user, self.hooks.file_filter.ids());
        }
    }

    /// Marks the renderer of window `win` dirty and requests the frame that
    /// repaints it. Returns `false` when the window has no renderer.
    pub fn invalidate_win_renderer(&self, win: u64) -> bool {
        let found = self.win_renderers.lock().is_ok_and(|mut renderers| {
            renderers
                .get_mut(&win)
                .map(|renderer| renderer.dirty = true)
                .is_some()
        });
        if found {
            self.request_frame();
        }
        found
    }

    /// Marks every renderer dirty and requests the frame that repaints them.
    pub fn invalidate_win_renderers(&self) {
        if let Ok(mut renderers) = self.win_renderers.lock() {
            for renderer in renderers.values_mut() {
                renderer.dirty = true;
            }
        }
        self.request_frame();
    }

    /// Ask for a frame: Lua may have changed what windows show. Renderer
    /// invalidations ask, and so does every task step, timer, signal
    /// handler, window callback and command, whatever drove it.
    pub fn request_frame(&self) {
        self.frame_requested.store(true, Ordering::Release);
    }

    /// Takes the pending frame request, so each change schedules one frame.
    /// A renderer of an unmounted window stays dirty without asking for more.
    pub fn take_frame_request(&self) -> bool {
        self.frame_requested.swap(false, Ordering::AcqRel)
    }

    /// Set the wall-clock limit of one pump. `None` bounds a pump by work count
    /// alone, so how much one pump runs does not depend on machine load.
    pub fn set_pump_time(&self, time: Option<std::time::Duration>) {
        *self
            .session
            .pump_time
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = time;
    }

    pub fn begin_work(self: &Arc<Self>) -> LuaWorkGuard {
        let pump_time = *self
            .session
            .pump_time
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut quota = self
            .work_quota
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = quota.is_none();
        if root {
            *quota = Some(LuaWorkQuota {
                remaining: MAX_LUA_WORK_PER_PUMP,
                deadline: pump_time.map(|time| std::time::Instant::now() + time),
            });
        }
        LuaWorkGuard {
            shared: Arc::clone(self),
            root,
        }
    }

    pub fn has_work_budget(&self) -> bool {
        self.work_quota
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(LuaWorkQuota::available)
    }

    pub fn claim_work(&self) -> bool {
        let mut quota = self
            .work_quota
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(quota) = quota.as_mut().filter(|quota| quota.available()) else {
            return false;
        };
        quota.remaining -= 1;
        true
    }

    pub fn set_clock(&self, clock: Arc<dyn protocol::clock::Clock>) {
        *self
            .session
            .clock
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = clock;
    }

    pub fn clock(&self) -> Arc<dyn protocol::clock::Clock> {
        Arc::clone(
            &self
                .session
                .clock
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(crate) fn lua_handle_ledger(&self) -> Arc<LuaHandleLedger> {
        Arc::clone(&self.session.lua_handle_ledger)
    }

    pub fn lua_handles_live(&self) -> u64 {
        self.session.lua_handle_ledger.live()
    }

    pub fn generation_id(&self) -> u64 {
        self.generation_id.load(Ordering::Acquire)
    }

    pub fn set_generation_id(&self, id: u64) {
        self.generation_id.store(id, Ordering::Release);
    }

    /// Whether this generation is live: external effects apply and
    /// live-only APIs work. A candidate is not live until it activates;
    /// until then its effects are staged.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(crate) fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::Release);
    }

    pub(crate) fn live_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.live)
    }

    /// Freeze this generation's early-phase declarations, with the argv
    /// values parsed against them, as the session's launch inputs. The first
    /// call wins.
    pub(crate) fn freeze_launch_inputs(&self) {
        let _ = self.session.launch.set(self.declared_launch_inputs());
    }

    /// This generation's own early-phase declarations.
    pub(crate) fn declared_launch_inputs(&self) -> LaunchInputs {
        LaunchInputs {
            disabled_modules: lock(&self.disabled_modules).clone(),
            cli_flag_specs: lock(&self.cli_flag_specs).clone(),
            cli_flag_values: lock(&self.cli_flag_values).clone(),
            cli_command_specs: lock(&self.cli_command_specs).clone(),
            cli_command: lock(&self.cli_command).clone(),
        }
    }

    /// Install the session's launch declarations over the ones this
    /// generation's early files made. Flag values only survive for flags this
    /// generation still declares; the others read their declared default.
    /// Returns whether the early files declared something else.
    pub(crate) fn install_launch_inputs(&self) -> bool {
        let Some(launch) = self.session.launch.get() else {
            return false;
        };
        let declared = self.declared_launch_inputs();
        let changed = declared.disabled_modules != launch.disabled_modules
            || declared.cli_flag_specs != launch.cli_flag_specs
            || declared.cli_command_specs != launch.cli_command_specs;
        let mut values = launch.cli_flag_values.clone();
        values.retain(|name, _| {
            declared
                .cli_flag_specs
                .iter()
                .any(|spec| &spec.name == name)
        });
        *lock(&self.disabled_modules) = launch.disabled_modules.clone();
        *lock(&self.cli_flag_values) = values;
        *lock(&self.cli_command_specs) = launch.cli_command_specs.clone();
        *lock(&self.cli_command) = launch.cli_command.clone();
        changed
    }

    pub fn set_candidate_skills(&self, skills: Arc<crate::skills::SkillLoader>) {
        *self
            .candidate_skills
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(skills);
    }

    pub fn candidate_skills(&self) -> Option<Arc<crate::skills::SkillLoader>> {
        self.candidate_skills
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn log_entry(
        &self,
        level: protocol::log::Level,
        event: String,
        payload: serde_json::Value,
    ) {
        if self.is_live() {
            protocol::log::entry(level, &event, &payload);
        } else {
            self.staged_logs
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((level, event, payload));
        }
    }

    pub fn commit_staged_logs(&self) {
        let logs = std::mem::take(
            &mut *self
                .staged_logs
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        for (level, event, payload) in logs {
            protocol::log::entry(level, &event, &payload);
        }
    }

    /// Records a notice Lua raised. A live generation inside a Lua entry
    /// appends it to the message log and shows it through the lent host.
    /// Otherwise no frontend can show it yet, so it waits in
    /// [`Self::take_staged_notices`].
    pub fn notice(&self, notice: Notice) {
        if !self.is_live() || !crate::host::host_access_active() {
            self.staged_notices
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(notice);
            return;
        }
        self.log_notice(&notice);
        crate::host::try_with_host(|host| host.show_notice(notice));
    }

    /// Appends `notice` to the message log.
    pub fn log_notice(&self, notice: &Notice) {
        if let Ok(mut messages) = self.session.messages.lock() {
            messages.append(notice.kind, notice.source.clone(), notice.body.clone());
        }
    }

    /// The notices raised while no frontend could show them, as while a
    /// candidate loads, for the frontend to record once it can.
    pub fn take_staged_notices(&self) -> Vec<Notice> {
        std::mem::take(
            &mut *self
                .staged_notices
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    /// Read an environment variable as this generation sees it: staged
    /// writes first, then the process environment.
    pub fn env_var(&self, name: &str) -> Option<String> {
        let staged = self
            .staged_env
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match staged.get(name) {
            Some(value) => value.clone(),
            None => std::env::var(name).ok(),
        }
    }

    /// Set (`Some`) or remove (`None`) an environment variable. Staged until
    /// the generation activates when external effects are staged.
    pub fn set_env_var(&self, name: String, value: Option<String>) {
        if self.is_live() {
            apply_env_var(&name, value.as_deref());
        } else {
            self.staged_env
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(name, value);
        }
    }

    fn commit_staged_env(&self) {
        let writes = std::mem::take(
            &mut *self
                .staged_env
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        for (name, value) in writes {
            apply_env_var(&name, value.as_deref());
        }
    }

    pub fn set_runtime_home(&self, home: &Path) {
        *self
            .runtime_home
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = home.to_path_buf();
    }

    pub fn set_init_lua_path(&self, path: Option<PathBuf>) {
        *self
            .init_lua_path
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = path;
    }

    pub fn init_lua_path(&self) -> Option<PathBuf> {
        self.init_lua_path
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_config_args(&self, args: Vec<String>) {
        *self
            .config_args
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = args;
    }

    pub fn config_args(&self) -> Vec<String> {
        self.config_args
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn runtime_home(&self) -> PathBuf {
        self.runtime_home
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_project_cwd(&self, cwd: Option<&Path>) {
        *self
            .project_cwd
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            cwd.map(Path::to_path_buf).unwrap_or_default();
    }

    pub fn frontend(&self) -> crate::FrontendKind {
        *lock(&self.session.frontend)
    }

    /// Decide what this process is, before `init.lua` can ask.
    pub fn set_frontend(&self, frontend: crate::FrontendKind) {
        *lock(&self.session.frontend) = frontend;
    }

    /// The files and processes the session works on.
    pub fn workspace(&self) -> Arc<dyn smelt_tools::workspace::Workspace> {
        Arc::clone(&self.session.workspace)
    }

    pub fn authorize_workspace_change(
        &self,
        update: &crate::projects::WorkspaceUpdate,
    ) -> Result<(), String> {
        if let Some(call) = crate::lua::current_tool_invocation() {
            if call.execution_mode != protocol::ToolExecutionMode::Sequential
                || !self.take_workspace_change(call.invocation_id, update)
            {
                return Err("tool call not authorized for this workspace change".into());
            }
        }
        Ok(())
    }

    /// Consume the exact operation evaluated for this invocation, never its
    /// ambient sandbox access. A child task cannot reuse the approval.
    pub fn take_workspace_change(
        &self,
        id: protocol::InvocationId,
        update: &crate::projects::WorkspaceUpdate,
    ) -> bool {
        self.tool_preparations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
            .and_then(|p| p.workspace.take())
            .as_ref()
            == Some(update)
    }

    /// Resolve cwd-sensitive reads against this generation's runtime project.
    pub fn evaluation_cwd(&self) -> PathBuf {
        self.project_cwd
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn resolve_project_path(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.evaluation_cwd().join(path)
        }
    }

    /// Start the filesystem watchers this generation declared while it
    /// loaded. A failure leaves it not live.
    pub fn start_watchers(&self) -> Result<(), String> {
        lock(&self.watchers).start()
    }

    /// Make this generation live: lift the candidate gate and apply the
    /// environment writes it staged.
    pub fn go_live(&self) {
        self.set_live(true);
        self.commit_staged_env();
        self.candidate_skills
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }

    pub fn phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::Acquire))
    }
    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Release);
    }

    /// Register `/name`, and return the token that removes it.
    pub fn register_command(
        &self,
        name: String,
        command: RegisteredCommand,
    ) -> Result<u64, String> {
        if name.is_empty() || name.contains(['/', '\0']) || name.contains(char::is_whitespace) {
            return Err("expected a nonempty command name without /, whitespace or NUL".into());
        }
        lock(&self.command_names).insert(name.clone());
        Ok(lock(&self.commands).register(name, command))
    }

    pub fn remove_command(&self, name: &str, token: u64) -> bool {
        let mut commands = lock(&self.commands);
        let removed = commands.remove(name, token);
        if !commands.contains(name) {
            lock(&self.command_names).remove(name);
        }
        removed
    }

    /// Kill the child processes this generation started.
    pub fn kill_children(&self) {
        lock(&self.children).clear();
    }

    /// End a generation that has been replaced. Its tasks are cancelled
    /// before handles drop, so no parked coroutine resumes with stale
    /// registry keys; its filesystem watchers stop and its child processes
    /// are killed; and every registry that outlives it in other holders is
    /// emptied, so they observe a retired generation instead of dangling Lua
    /// handles. Its plain declarations drop with it.
    pub fn retire(&self) {
        lock(&self.tasks).cancel_and_clear();
        lock(&self.task_inbox).clear();
        lock(&self.resume_inbox).clear();
        lock(&self.watchers).clear();
        self.kill_children();
        lock(&self.commands).clear();
        lock(&self.command_names).clear();
        lock(&self.keymaps).clear();
        lock(&self.win_renderers).clear();
        lock(&self.tools).clear();
        lock(&self.tool_preparations).clear();
        *lock(&self.transcript_renderer) = None;
        // Transcript caches built from this generation's renderer and groups
        // must not match the next generation's.
        self.session
            .transcript_renderer_generation
            .fetch_add(1, Ordering::AcqRel);
        self.session
            .transcript_groups_generation
            .fetch_add(1, Ordering::AcqRel);
        lock(&self.callbacks).clear();
        lock(&self.ask_callbacks).clear();
        self.hooks.response.clear();
        self.hooks.context_limit.clear();
        self.hooks.prepare_request.clear();
    }

    pub fn remove_callback(&self, id: u64) {
        lock(&self.callbacks).remove(&id);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn apply_env_var(name: &str, value: Option<&str>) {
    // SAFETY: Lua runs on a single thread; setenv on POSIX is safe so long
    // as nothing else is reading concurrently.
    match value {
        Some(value) => unsafe { std::env::set_var(name, value) },
        None => unsafe { std::env::remove_var(name) },
    }
}

impl LuaShared {
    /// Background timers need not keep an idle owner alive. An unfinished
    /// command, its controlled children or an outstanding ask still do.
    pub fn has_pending_operations(&self) -> bool {
        !self
            .ask_callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            || self
                .tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .has_pending_commands()
            || self.session.usage.redeeming()
    }

    pub fn has_pending_task_events(&self) -> bool {
        !self
            .task_inbox
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
            || !self
                .resume_inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
    }

    /// Whether host work a task waits for is still running. Once this is
    /// false, every finished job's payload is visible to
    /// `has_pending_task_events`.
    pub fn has_work_in_flight(&self) -> bool {
        self.jobs_in_flight.load(Ordering::Acquire) > 0
    }

    pub fn waker(&self) -> &Waker {
        &self.waker
    }

    /// Run `work` on the async runtime. Returns the ID that `internal.await`
    /// parks the calling task on until the value or error is ready.
    pub fn start<T: mlua::IntoLua + Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> u64 {
        let id = self.next_external_id();
        self.resume_sink()
            .spawn_with(id, async move { host_result(work.await) });
        id
    }

    /// [`Self::start`] for work to drop once the calling task is cancelled.
    pub fn start_cancellable<T: mlua::IntoLua + Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> u64 {
        let cancel = crate::lua::current_task_cancel().unwrap_or_default();
        self.start(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err("cancelled".into()),
                result = work => result,
            }
        })
    }

    /// [`Self::start`] for work that blocks its thread.
    pub fn start_blocking<T: mlua::IntoLua + Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> u64 {
        let id = self.next_external_id();
        self.resume_sink()
            .spawn_blocking_with(id, move || host_result(work()));
        id
    }

    pub fn next_external_id(&self) -> u64 {
        self.next_external_id.fetch_add(1, Ordering::Relaxed)
    }

    /// `Send`-safe handle for pushing resume payloads from other threads.
    /// `Arc<LuaShared>` is `!Send` (owns `mlua::Thread`s); this is the narrowest cross-thread surface.
    pub fn resume_sink(&self) -> LuaResumeSink {
        LuaResumeSink {
            inbox: Arc::clone(&self.resume_inbox),
            waker: self.waker.clone(),
            jobs_in_flight: Arc::clone(&self.jobs_in_flight),
        }
    }
}

/// The `{ value }` or `{ err }` table `internal.await` unpacks.
fn host_result<T: mlua::IntoLua>(
    result: Result<T, String>,
) -> impl FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> {
    move |lua| {
        let table = lua.create_table()?;
        match result {
            Ok(value) => table.raw_set("value", value)?,
            Err(error) => table.raw_set("err", error)?,
        }
        Ok(mlua::Value::Table(table))
    }
}

/// Why the main loop wakes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wakeup {
    /// Work is ready. Whatever it changes on screen asks for its own frame.
    Work,
    /// Something a window shows changed, so the loop owes a frame.
    Paint,
}

/// Wakes the main loop. The host installs its sender after the Lua API has
/// registered, so clones share one cell and read it only when they wake.
#[derive(Clone, Default)]
pub struct Waker(Arc<std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Wakeup>>>);

impl Waker {
    /// Installs the main loop's sender. The first one stays.
    pub fn install(&self, sender: tokio::sync::mpsc::UnboundedSender<Wakeup>) {
        let _ = self.0.set(sender);
    }

    pub fn wake(&self) {
        self.send(Wakeup::Work);
    }

    /// This waker as a callback for background work that a window shows, such
    /// as syntax colours or search matches.
    pub fn as_wake(&self) -> smelt_transcript::Wake {
        let waker = self.clone();
        smelt_transcript::Wake::new(move || waker.send(Wakeup::Paint))
    }

    fn send(&self, wakeup: Wakeup) {
        if let Some(sender) = self.0.get() {
            let _ = sender.send(wakeup);
        }
    }
}

/// A resume payload from another thread, built into its Lua value on the
/// main thread. A build error raises in the task.
pub type ResumeValue = Box<dyn FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send>;

/// `Send`-safe handle for resuming a parked Lua coroutine from a tokio task.
#[derive(Clone)]
pub struct LuaResumeSink {
    inbox: Arc<Mutex<VecDeque<(u64, ResumeValue)>>>,
    waker: Waker,
    jobs_in_flight: Arc<AtomicUsize>,
}

/// Counts one job until its payload is queued or its work panics.
struct Job(Arc<AtomicUsize>);

impl Job {
    fn start(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl LuaResumeSink {
    pub fn resolve_json(&self, external_id: u64, value: serde_json::Value) {
        self.resolve_with(external_id, move |lua| {
            crate::lua::value::from_json(lua, &value)
        });
    }

    /// Resume `external_id` with the value `build` makes on the main thread,
    /// for payloads JSON cannot carry, such as raw bytes.
    pub fn resolve_with<F>(&self, external_id: u64, build: F)
    where
        F: FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send + 'static,
    {
        self.queue(external_id, build);
        self.waker.wake();
    }

    fn queue<F>(&self, external_id: u64, build: F)
    where
        F: FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send + 'static,
    {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.push_back((external_id, Box::new(build)));
        }
    }

    /// Resume `external_id` with the value a finished `job` built. The job
    /// ends before the wakeup, so a job still in flight always has its wakeup
    /// to come.
    fn finish<F>(&self, job: Job, external_id: u64, build: F)
    where
        F: FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send + 'static,
    {
        self.queue(external_id, build);
        drop(job);
        self.waker.wake();
    }

    /// Run `work` on tokio's blocking-thread pool and resolve `task_id`
    /// with the produced JSON payload. The common bridge for sync work
    /// (file I/O, blocking process calls) that needs to surface back to
    /// a yielded Lua coroutine without blocking the main loop.
    pub fn spawn_blocking_resolve<F>(self, task_id: u64, work: F)
    where
        F: FnOnce() -> serde_json::Value + Send + 'static,
    {
        self.spawn_blocking_with(task_id, move || {
            let payload = work();
            move |lua: &mlua::Lua| crate::lua::value::from_json(lua, &payload)
        });
    }

    /// Build a Lua-only result (userdata or binary data) after blocking work.
    pub fn spawn_blocking_with<F, B>(self, task_id: u64, work: F)
    where
        F: FnOnce() -> B + Send + 'static,
        B: FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send + 'static,
    {
        let job = Job::start(&self.jobs_in_flight);
        tokio::task::spawn_blocking(move || {
            let build = work();
            self.finish(job, task_id, build);
        });
    }

    /// Run `work` on the async runtime and resolve `task_id` with the JSON
    /// payload it produces.
    pub fn spawn_resolve<F>(self, task_id: u64, work: F)
    where
        F: Future<Output = serde_json::Value> + Send + 'static,
    {
        self.spawn_with(task_id, async move {
            let payload = work.await;
            move |lua: &mlua::Lua| crate::lua::value::from_json(lua, &payload)
        });
    }

    /// Run `work` on the async runtime and resolve `task_id`, which
    /// `internal.await` waits for.
    pub fn spawn_result<F>(self, task_id: u64, work: F)
    where
        F: Future<Output = Result<serde_json::Value, String>> + Send + 'static,
    {
        self.spawn_resolve(task_id, async move {
            match work.await {
                Ok(value) => serde_json::json!({ "value": value }),
                Err(error) => serde_json::json!({ "err": error }),
            }
        });
    }

    /// Run `work` on the async runtime and resolve `task_id` with the value
    /// its result builds on the main thread.
    pub fn spawn_with<B>(self, task_id: u64, work: impl Future<Output = B> + Send + 'static)
    where
        B: FnOnce(&mlua::Lua) -> mlua::Result<mlua::Value> + Send + 'static,
    {
        let job = Job::start(&self.jobs_in_flight);
        tokio::spawn(async move {
            let build = work.await;
            self.finish(job, task_id, build);
        });
    }
}
