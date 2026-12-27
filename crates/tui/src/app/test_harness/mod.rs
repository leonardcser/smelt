//! End-to-end test harness for a session and its UI.
//!
//! Input is a `SourceEvent` stream (Term / Engine / Tick); output is a
//! structured `Action` log plus snapshots of inspectable state.
//!
//! Side effects are contained by pointing every `$HOME`/XDG path at a
//! managed per-process directory under `/tmp/smelt-fuzz-harness`.

#![allow(dead_code)]

use crate::app::{AppFocus, QueueStage, TuiApp, Viewer};
use crate::commands::CommandSource;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use engine::EngineHandle;
pub(crate) use part::PartLua;
use protocol::clock::{Clock, VirtualClock};
use protocol::{AgentMode, EngineEvent, ReasoningEffort, UiCommand};
use smelt_core::env::RuntimeEnv;
use smelt_core::lua::{BringUpKind, CommandArgs, LuaBringUpError, LuaShared};
use smelt_core::part::Part as _;
use smelt_core::FrontendKind;
use smelt_edit::{ModalId, OverlayId, VimMode, WinId};
use smelt_harness::session::{Session, SessionOptions};
use smelt_lifecycle::Configured;
use smelt_session::SessionPersistence;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use smelt_test_support::ProcessEnvironmentGuard;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;

pub use driver::{key_press, SourceEvent};

/// Pause between polls while a wait helper watches a background worker finish.
const POLL_INTERVAL: Duration = Duration::from_micros(100);

/// How long a wait helper polls for background work before giving up. Long
/// enough for a sanitizer build on a loaded machine, many times slower than
/// a normal test run.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Nothing that `recorded` read or rebuilt a whole session.
#[track_caller]
pub(crate) fn assert_no_full_session_reads(recorded: &smelt_perf::perf::Snapshot) {
    assert_eq!(recorded.duration("session:load_full").count, 0);
    let rebuilt = recorded.value("transcript:build_from_session:history_items");
    assert_eq!(rebuilt.count, 0);
}

/// The deadline of a wait that starts now.
pub(crate) fn wait_deadline() -> Instant {
    Instant::now() + WAIT_TIMEOUT
}

/// Fail a wait for background work once `deadline` passed. The message names
/// it a harness timeout, so fuzz triage can tell a stalled worker on a slow
/// machine from a failed app assertion.
#[track_caller]
pub(crate) fn assert_before(deadline: Instant, what: impl std::fmt::Display) {
    assert!(Instant::now() < deadline, "harness wait timed out: {what}");
}

/// Unwrap a filesystem step of building the test app. It fails because of
/// the machine (a full disk, an unwritable temp directory), not the app, and
/// the message says so.
#[track_caller]
fn setup<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> T {
    result.unwrap_or_else(|error| panic!("test app setup failed: {what}: {error}"))
}

/// Time after which every received stream chunk is fully revealed.
pub const STREAM_REVEAL_LIMIT: Duration = crate::app::stream_reveal::MAX_SPREAD;

mod driver;
mod invariants;
mod link;
mod lua;
pub(crate) mod part;
mod probes;
mod state;
mod synthetic;
mod transcript_scroll;
mod transcript_selection;

pub use transcript_scroll::{TranscriptScrollProbeCommand, TranscriptScrollProbeEdge};

/// One observed out-bound effect of a `SourceEvent`.
#[derive(Debug, Clone)]
pub enum Action {
    /// A `UiCommand` was sent on the engine channel.
    EngineSend(Box<UiCommand>),
    /// The event dispatch asked the app to quit.
    Quit,
}

/// Immutable snapshot of state observable by tests.
#[derive(Debug, Clone)]
pub struct AppSnapshot {
    pub app_focus: AppFocus,
    pub vim_mode: VimMode,
    pub cmdline_open: bool,
    pub cmdline_text: String,
    pub focused_overlay: Option<OverlayId>,
    pub active_modal: Option<ModalId>,
    pub picker_count: usize,
    pub prompt_text: String,
    pub queued_inputs: Vec<String>,
    pub agent_running: bool,
    pub term_focused: bool,
    pub quit_requested: bool,
    pub notification: Option<WinId>,
    pub pending_quit: bool,
}

/// Read-only window state exposed to external scenario and replay drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub cpos: usize,
    pub source_len: usize,
    pub vim_mode: VimMode,
    pub selection_anchor: Option<usize>,
    pub viewport: Option<smelt_edit::WindowViewport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaterializedWindowSnapshot {
    pub win: WinId,
    pub lines: Vec<String>,
    pub rows: smelt_edit::MaterializedRows,
    pub viewport: smelt_edit::WindowViewport,
    pub scroll_top: smelt_edit::RowIndex,
}

/// Read-only transcript viewport state used by interaction and rendering tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TranscriptWindowSnapshot {
    pub buf: smelt_edit::BufId,
    pub scroll_top: smelt_edit::RowIndex,
    pub following_tail: bool,
    pub viewport: Option<smelt_edit::WindowViewport>,
    pub document_view: smelt_edit::DocumentViewState,
    pub row_cursor: Option<smelt_edit::DocPosition>,
    pub materialized_rows: Option<smelt_edit::MaterializedRows>,
    pub vim_mode: VimMode,
    pub effective_endpoint: usize,
    cursor_absolute_row: Option<smelt_edit::RowIndex>,
    pub search_ranges: Vec<smelt_edit::SelectionRange>,
}

impl TranscriptWindowSnapshot {
    pub fn scroll_top(&self) -> smelt_edit::RowIndex {
        self.scroll_top
    }

    pub fn is_following_tail(&self) -> bool {
        self.following_tail
    }

    pub fn document_view_state(&self) -> smelt_edit::DocumentViewState {
        self.document_view
    }

    pub fn row_cursor(&self) -> Option<smelt_edit::DocPosition> {
        self.row_cursor
    }

    pub fn materialized_rows(&self) -> Option<smelt_edit::MaterializedRows> {
        self.materialized_rows
    }

    pub fn has_materialized_rows(&self) -> bool {
        self.materialized_rows.is_some()
    }

    pub fn local_row(&self, absolute_row: smelt_edit::RowIndex) -> smelt_edit::RowIndex {
        if self.document_view.active {
            self.document_view.materialized.local_row(absolute_row)
        } else {
            absolute_row
        }
    }

    pub fn effective_endpoint(&self) -> usize {
        self.effective_endpoint
    }

    pub fn cursor_screen_row(&self, viewport_rows: u16) -> Option<u16> {
        let relative = self.cursor_absolute_row?.checked_sub(self.scroll_top)?;
        (relative < viewport_rows as smelt_edit::RowIndex).then_some(relative as u16)
    }
}

/// Snapshot of the streaming buffers (`text`, `thinking`, `exec`) at one
/// point in time. Used by fuzz-time transitional invariants that need to
/// assert a specific event flushed the relevant buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamingState {
    pub text: bool,
    pub thinking: bool,
    pub exec: bool,
}

/// Snapshot of `WorkingState`. `animating` is true while a live turn
/// exists; `busy` is true while any `smelt.work.busy` token is held
/// by a plugin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkingSnapshot {
    pub animating: bool,
    pub busy: bool,
}

/// Per-event allocation delta captured by `TestApp::feed_one`. Snapshots
/// `(alloc_count, alloc_bytes_grown)` for the calling thread before and after
/// the event runs and stores the difference. Per-thread TLS counters mean
/// parallel `nextest` workers do not contaminate each other's numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AllocDelta {
    pub allocs: u64,
    pub bytes_grown: u64,
}

/// Tunable per-event allocation budget. [`TestApp::feed_one_within_budget`]
/// panics when any single `SourceEvent` exceeds either field; external
/// drivers can use the same seam to flag runaway-allocation scenarios.
#[derive(Debug, Clone, Copy)]
pub struct AllocBudget {
    pub max_allocs: u64,
    pub max_bytes: u64,
}

impl AllocBudget {
    /// Default per-event budget. Tight enough to surface runaway per-event
    /// growth; loose enough that normal large pastes / engine deltas pass.
    /// Ratcheted down after initial fuzz waves cleared.
    pub const DEFAULT: AllocBudget = AllocBudget {
        max_allocs: 5_000,
        max_bytes: 2 * 1024 * 1024,
    };
}

/// Test driver around a real session and the UI that shows it.
pub struct TestApp {
    // Unit tests of this crate may inspect internals. External harness
    // consumers stay on semantic APIs.
    #[cfg(test)]
    pub(crate) tui: TuiApp,
    #[cfg(not(test))]
    tui: TuiApp,
    /// Runs what `tui` shows, unless that is a Lua subcommand.
    #[cfg(test)]
    pub(crate) session: Session,
    #[cfg(not(test))]
    session: Session,
    linked: Option<link::Linked>,
    /// What another session of the test is made from.
    parts: Parts,
    pub clock: Arc<VirtualClock>,
    cmd_rx: Option<mpsc::UnboundedReceiver<UiCommand>>,
    output_injector: Option<engine::EngineOutputInjector>,
    actions: Vec<Action>,
    quit: bool,
    /// Allocation delta for the most recent `feed_one`. `None` when no event
    /// has been fed yet.
    last_alloc: Option<AllocDelta>,
    transcript_scroll_probe: transcript_scroll::TranscriptScrollProbeState,
    _runtime_dir: Option<tempfile::TempDir>,
}

/// Like a quit, a dropped app waits until its session is saved and released, so
/// the next app of the test can open it.
impl Drop for TestApp {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.close_session();
        }
    }
}

/// Declares the test model, at the start of the `early.lua` of a test without
/// its own.
const TEST_PROVIDER_LUA: &str = r#"smelt.provider.register("test", {
  type = "openai-compatible",
  api_base = "https://example.invalid/v1",
  api_key_env = "",
  models = { "test-model" },
})
"#;

pub struct TestAppBuilder {
    vim: Option<bool>,
    mode: AgentMode,
    mode_cycle: Option<Vec<AgentMode>>,
    reasoning_cycle: Option<Vec<ReasoningEffort>>,
    /// `--model` on the command line.
    session_id: Option<String>,
    startup_model: Option<String>,
    config_dir: Option<std::path::PathBuf>,
    early_source: Option<String>,
    upgrade_plugin: bool,
    init_source: Option<String>,
    lua_runtime_override: Option<std::path::PathBuf>,
    runtime_home: Option<std::path::PathBuf>,
    cwd: Option<std::path::PathBuf>,
    ephemeral: bool,
    model_available: bool,
    /// The name and words of `smelt <name> <words>`.
    cli_command: Option<(String, Vec<String>)>,
    /// Whether a Lua launch failure falls back to the bundled runtime
    /// instead of failing the test.
    lua_launch_may_fail: bool,
    wall_time: Option<SystemTime>,
    engine: Option<EngineHandle>,
}

impl Default for TestAppBuilder {
    fn default() -> Self {
        Self {
            vim: None,
            mode: AgentMode::read(),
            mode_cycle: None,
            reasoning_cycle: None,
            session_id: None,
            startup_model: None,
            config_dir: None,
            early_source: None,
            upgrade_plugin: false,
            init_source: None,
            lua_runtime_override: None,
            runtime_home: None,
            cwd: None,
            ephemeral: false,
            model_available: true,
            cli_command: None,
            lua_launch_may_fail: false,
            wall_time: None,
            engine: None,
        }
    }
}

impl TestAppBuilder {
    /// Set a fixed startup override for vim-mode on the prompt window.
    pub fn with_vim(mut self, vim: bool) -> Self {
        self.vim = Some(vim);
        self
    }

    pub fn with_mode(mut self, mode: AgentMode) -> Self {
        self.mode = mode;
        self
    }

    pub(crate) fn with_mode_cycle(mut self, modes: Vec<AgentMode>) -> Self {
        self.mode_cycle = Some(modes);
        self
    }

    pub(crate) fn with_reasoning_cycle(mut self, efforts: Vec<ReasoningEffort>) -> Self {
        self.reasoning_cycle = Some(efforts);
        self
    }

    /// Launch with `--model model`. The app starts on a runtime that ignores
    /// it, as production's provisional runtime does, until Lua launches.
    pub(crate) fn with_startup_model(mut self, model: &str) -> Self {
        self.startup_model = Some(model.to_string());
        self
    }

    /// Gives the first session the ID `id`.
    #[cfg(test)]
    pub(crate) fn with_session_id(mut self, id: String) -> Self {
        self.session_id = Some(id);
        self
    }

    /// Load the user config directory `dir`, as `--config <dir>` does: its
    /// `early.lua`, `init.lua` and `lua/` during build and on every
    /// `reload_lua()`. The harness writes its test provider to the
    /// directory's `early.lua` unless the test brings its own.
    pub fn with_config_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    /// Load the upgrade plugin too, which other tests do without.
    #[cfg(test)]
    pub(crate) fn with_upgrade_plugin(mut self) -> Self {
        self.upgrade_plugin = true;
        self
    }

    /// Write `source` as `early.lua` in the app's own config directory.
    pub fn with_early_source(mut self, source: impl Into<String>) -> Self {
        self.early_source = Some(source.into());
        self
    }

    /// Write `source` as `init.lua` in the app's own config directory.
    pub fn with_init_source(mut self, source: impl Into<String>) -> Self {
        self.init_source = Some(source.into());
        self
    }

    /// Resolve bundled modules from `dir` before the embedded runtime, as
    /// `SMELT_RUNTIME_DIR` does.
    pub(crate) fn with_runtime_override(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.lua_runtime_override = Some(dir.into());
        self
    }

    pub(crate) fn with_runtime_home(mut self, home: impl Into<std::path::PathBuf>) -> Self {
        self.runtime_home = Some(home.into());
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<std::path::PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    /// Let the Lua config fail to load at launch, as production allows: the
    /// app starts on the bundled runtime and records the failure.
    pub(crate) fn with_lua_launch_failure(mut self) -> Self {
        self.lua_launch_may_fail = true;
        self
    }

    /// Launch as `smelt <name> <args>`, a Lua subcommand such as `smelt diff`,
    /// instead of an agent session.
    /// The words, flags among them, are read by the spec `name` registered
    /// in `early.lua`, as on the command line. Without one, they are its
    /// free arguments.
    pub(crate) fn with_cli_command(mut self, name: &str, words: &[&str]) -> Self {
        let words = words.iter().map(|word| (*word).to_string()).collect();
        self.cli_command = Some((name.to_string(), words));
        self
    }

    pub fn without_model(mut self) -> Self {
        self.model_available = false;
        self
    }

    pub fn with_wall_time(mut self, wall_time: SystemTime) -> Self {
        self.wall_time = Some(wall_time);
        self
    }

    pub(crate) fn with_engine(mut self, engine: EngineHandle) -> Self {
        self.engine = Some(engine);
        self
    }

    pub fn build(self) -> TestApp {
        if let Some(home) = self.runtime_home.clone() {
            return self.build_with_runtime_home(home, None);
        }
        let runtime_dir = setup(
            tempfile::Builder::new()
                .prefix("app-")
                .tempdir_in(managed_harness_dir("apps")),
            "create isolated app runtime directory",
        );
        let home = runtime_dir.path().to_path_buf();
        self.build_with_runtime_home(home, Some(runtime_dir))
    }

    pub(crate) fn build_with_test_home_guard(self, guard: &ProcessEnvironmentGuard) -> TestApp {
        reset_test_home(guard);
        let home = smelt_paths::home_dir();
        self.build_with_runtime_home(home, None)
    }

    pub(crate) fn build_with_test_environment_guard(self, guard: &TestEnvironmentGuard) -> TestApp {
        reset_test_home(guard);
        let home = smelt_paths::home_dir();
        self.build_with_runtime_home(home, None)
    }

    pub(crate) fn build_without_test_home_reset(self, _guard: &ProcessEnvironmentGuard) -> TestApp {
        let home = smelt_paths::home_dir();
        self.build_with_runtime_home(home, None)
    }

    fn build_with_runtime_home(
        self,
        home: PathBuf,
        runtime_dir: Option<tempfile::TempDir>,
    ) -> TestApp {
        // The harness waits by blocking its thread, so work it spawns runs
        // only on other worker threads, as it does in the app.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            assert_ne!(
                runtime.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::CurrentThread,
                "run app tests on a multi-thread runtime: \
                 #[tokio::test(flavor = \"multi_thread\", worker_threads = 2)]"
            );
        }
        let (engine, mut cmd_rx, output_injector) = match self.engine {
            Some(engine) => (engine, None, None),
            None => {
                let (engine, cmd_rx, output_injector) = EngineHandle::for_test();
                (engine, Some(cmd_rx), Some(output_injector))
            }
        };

        let config_dir = self
            .config_dir
            .clone()
            .unwrap_or_else(|| home.join("config").join("smelt"));
        // The test model comes from the user's `early.lua`, as a provider a
        // user declares would. A test that brings its own `early.lua` picks
        // its model itself.
        let early_lua = config_dir.join("early.lua");
        for (path, source) in [
            (&early_lua, &self.early_source),
            (&config_dir.join("init.lua"), &self.init_source),
        ] {
            if let Some(source) = source {
                setup(
                    std::fs::create_dir_all(&config_dir),
                    "create Lua config directory",
                );
                setup(std::fs::write(path, source), "write Lua config");
            }
        }
        let model_available = self.model_available
            && std::fs::read_to_string(&early_lua)
                .map_or(true, |source| source.starts_with(TEST_PROVIDER_LUA));
        if model_available {
            let mut source = TEST_PROVIDER_LUA.to_owned();
            if !self.upgrade_plugin {
                // Its checks run a process, which ends at any time.
                source.push_str(r#"smelt.builtins.disable({ plugins = { "upgrade" } })"#);
            }
            setup(
                std::fs::create_dir_all(&config_dir),
                "create Lua config directory",
            );
            setup(
                std::fs::write(&early_lua, source),
                "write the harness early.lua",
            );
        }

        let settings = smelt_core::config::ResolvedSettings {
            vim: self.vim.unwrap_or_default(),
            ..Default::default()
        };

        let explicit_mode_cycle = self.mode_cycle.clone();
        let mode_cycle = self.mode_cycle.unwrap_or_else(|| {
            vec![
                AgentMode::read(),
                AgentMode::parse("plan").unwrap(),
                AgentMode::parse("write").unwrap(),
                AgentMode::parse("yolo").unwrap(),
            ]
        });
        let providers = model_available
            .then(|| smelt_core::config::ProviderConfig {
                name: Some("test".into()),
                provider_type: Some("openai-compatible".into()),
                api_base: Some("https://example.invalid/v1".into()),
                api_key_env: Some(String::new()),
                models: vec![protocol::ModelConfig {
                    name: Some("test-model".into()),
                    ..Default::default()
                }],
                agent: None,
            })
            .into_iter()
            .collect();
        let desired = smelt_core::config::Config {
            providers,
            settings,
            ..Default::default()
        };
        let available_models = desired.resolve_models();
        let startup_overrides = smelt_core::StartupOverrides {
            mode_cycle: explicit_mode_cycle,
            reasoning_cycle: self.reasoning_cycle,
            settings: self
                .vim
                .map(|vim| {
                    (
                        "vim".to_string(),
                        smelt_core::config::SettingValue::Bool(vim),
                    )
                })
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let selections = smelt_core::RuntimeSelections {
            model: model_available.then(|| "test/test-model".to_string()),
            mode: Some(self.mode),
            reasoning_effort: Some(ReasoningEffort::Off),
            ..Default::default()
        };
        let config = smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
            config: &desired,
            startup: &startup_overrides,
            available_models: &available_models,
            registered_modes: &mode_cycle,
            selections: &selections,
            previous: None,
            runs_session: true,
        })
        .unwrap();
        let startup_overrides = smelt_core::StartupOverrides {
            model: self.startup_model,
            ..startup_overrides
        };

        let clock = Arc::new(VirtualClock::new(
            Instant::now(),
            self.wall_time.unwrap_or_else(SystemTime::now),
        ));
        let state_dir = home.join("state").join("smelt");
        let cache_dir = home.join("cache").join("smelt");
        let data_dir = home.join("data").join("smelt");
        let app_runtime_dir = home.join("runtime");
        let cwd = self.cwd.unwrap_or_else(|| home.join("cwd"));
        for path in [
            &home,
            &config_dir,
            &state_dir,
            &cache_dir,
            &data_dir,
            &app_runtime_dir,
            &cwd,
        ] {
            setup(
                std::fs::create_dir_all(path),
                "create isolated app runtime path",
            );
        }
        let env = move |cwd: PathBuf| {
            Arc::new(smelt_core::env::RuntimeEnv::scripted(
                4242,
                home.clone(),
                config_dir.clone(),
                state_dir.clone(),
                cache_dir.clone(),
                data_dir.clone(),
                app_runtime_dir.clone(),
                cwd,
                std::num::NonZeroUsize::new(1).unwrap(),
            ))
        };
        let parts = Parts {
            session_id: self.session_id,
            ephemeral: self.ephemeral,
            config,
            startup_overrides,
            selections,
            clock: Arc::clone(&clock),
            env: Arc::new(env),
            cwd,
            lua_runtime_override: self.lua_runtime_override,
            cli_command: self.cli_command,
            lua_launch_may_fail: self.lua_launch_may_fail,
        };
        let mut session = parts.session(engine);
        let (tui, linked) = if parts.cli_command.is_some() {
            (parts.ui(None), None)
        } else {
            let client = smelt_control::Host::here().session(session.conversation.id());
            let (viewer, shows) = Viewer::linked(client);
            let tui = parts.ui(Some(viewer));
            (tui, Some(link::Linked::new(&mut session, shows)))
        };
        if let Some(rx) = cmd_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }

        // Turn on per-thread allocation counters so `feed_one` snapshots see
        // real numbers. Idempotent; cheap when re-called.
        smelt_perf::alloc::enable();

        let mut app = TestApp {
            tui,
            session,
            linked,
            parts,
            clock,
            cmd_rx,
            output_injector,
            actions: Vec::new(),
            quit: false,
            last_alloc: None,
            transcript_scroll_probe: transcript_scroll::TranscriptScrollProbeState::default(),
            _runtime_dir: runtime_dir,
        };
        app.sync();
        app
    }
}

/// What a session and its UI are both made from.
#[derive(Clone)]
struct Parts {
    /// `--session-id` on the command line.
    session_id: Option<String>,
    ephemeral: bool,
    config: smelt_core::RuntimeState,
    startup_overrides: smelt_core::StartupOverrides,
    selections: smelt_core::RuntimeSelections,
    clock: Arc<VirtualClock>,
    /// The environment of one part that starts in a directory.
    env: Arc<dyn Fn(PathBuf) -> Arc<smelt_core::env::RuntimeEnv>>,
    cwd: PathBuf,
    lua_runtime_override: Option<PathBuf>,
    cli_command: Option<(String, Vec<String>)>,
    lua_launch_may_fail: bool,
}

impl Parts {
    /// The VM of a part before its first config, as production starts it, so
    /// every generation inherits what `early.lua` says as launch inputs.
    fn early_lua(&self, frontend: FrontendKind, env: &RuntimeEnv) -> smelt_core::lua::LuaRuntime {
        let mut lua = smelt_core::lua::LuaRuntime::new_for_runtime(
            env,
            frontend,
            self.lua_runtime_override.clone(),
            Some(self.cwd.clone()),
        )
        .with_api(smelt_harness::session::api::register);
        // Bound each Lua pump by work count alone, so how far one pump gets
        // does not depend on machine load.
        lua.shared().set_pump_time(None);
        lua.load_bundled_early();
        lua.load_early_init();
        lua.load_project_early_init(&self.cwd);
        if frontend == FrontendKind::Command {
            *lua.shared().cli_command.lock().unwrap() = Some(self.cli_command(lua.shared()));
        }
        lua.freeze_launch_inputs();
        lua
    }

    /// The parsed command line of a Lua subcommand.
    fn cli_command(&self, shared: &LuaShared) -> CommandArgs {
        let (name, args) = self.cli_command.clone().expect("a Lua subcommand");
        let specs = shared.cli_command_specs.lock().unwrap().clone();
        match specs.into_iter().find(|spec| spec.name == name) {
            Some(spec) => spec.parse_words(args).expect("valid command line"),
            None => CommandArgs {
                name,
                args,
                ..Default::default()
            },
        }
    }

    fn session(&self, engine: EngineHandle) -> Session {
        let env = (self.env)(self.cwd.clone());
        let mut session = Session::new(
            self.config.clone(),
            self.startup_overrides.clone(),
            engine,
            self.early_lua(FrontendKind::Session, &env),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            env,
            SessionOptions {
                startup_selections: self.selections.clone(),
                persistence: match self.ephemeral {
                    true => setup(
                        SessionPersistence::ephemeral(),
                        "create ephemeral session directory",
                    ),
                    false => SessionPersistence::Persistent,
                },
                origin: smelt_session::SessionOrigin {
                    id: self.session_id.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        self.launch(&mut session);
        session.conversation.pending.take();
        settle_launch(&mut session);
        session
    }

    /// The UI of `viewer`, or of a Lua subcommand without one.
    fn ui(&self, viewer: Option<Viewer>) -> TuiApp {
        let env = (self.env)(self.cwd.clone());
        let frontend = match viewer {
            Some(_) => FrontendKind::Viewer,
            None => FrontendKind::Command,
        };
        let mut ui = TuiApp::new(
            self.config.clone(),
            self.startup_overrides.clone(),
            crate::lua::LuaRuntime::from_core(self.early_lua(frontend, &env)),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            env,
            crate::app::TuiAppOptions {
                startup_selections: self.selections.clone(),
                viewer,
                ..Default::default()
            },
        );
        ui.screen = crate::app::screen::Screen::for_tests();
        let failure = self.launch(&mut ui);
        if frontend == FrontendKind::Command {
            ui.finish_launch(failure.as_ref());
        }
        settle_launch(&mut ui);
        // Copies would reach the terminal of the test.
        ui.clipboard = smelt_buffer::Clipboard::internal();
        ui
    }

    /// Loads the config of `part`. Stories hold back the launch `ready` event
    /// on purpose: it is reserved for interactive decoration that storybook
    /// snapshots should not include. A subcommand opens its view there, so it
    /// fires.
    fn launch(&self, part: &mut impl Configured) -> Option<LuaBringUpError> {
        let failure = part.launch_lua();
        if let Some(error) = failure.as_ref().filter(|_| !self.lua_launch_may_fail) {
            panic!("test app Lua launch failed: {error}");
        }
        failure
    }
}

fn settle_launch(part: &mut impl Configured) {
    part.pump_lua();
    part.poll_lifecycle();
    // Working-indicator animations derive from `smelt.time.now_ms()`, so a
    // frozen one makes frames and colors independent of when a test runs.
    part.run_lua("smelt.time.now_ms = function() return 0 end")
        .expect("pin Lua wall-clock time");
    // File search answers inline within a wall-clock budget. Wait for it
    // instead, so whether a completer opens does not depend on load.
    part.parts_mut().0.workspace_files.set_inline_budget(None);
}

fn cmdline_text(app: &TuiApp) -> String {
    app.ui
        .named_win("smelt.command_line")
        .and_then(|id| app.ui.win(id))
        .and_then(|win| app.ui.buf(win.buf))
        .and_then(|buf| buf.get_line(0))
        .unwrap_or_default()
        .to_owned()
}

// ── Process-wide managed directories for $HOME and XDG vars ─────────────

static TEST_HOME: OnceLock<PathBuf> = OnceLock::new();

pub(crate) type TestEnvironmentGuard = ProcessEnvironmentGuard;

pub(crate) fn test_environment_guard() -> TestEnvironmentGuard {
    ProcessEnvironmentGuard::capture()
}

pub(crate) fn test_home_guard() -> ProcessEnvironmentGuard {
    test_environment_guard()
}

pub(super) fn managed_harness_dir(kind: &str) -> PathBuf {
    let dir = harness_root(kind).join(process_dir_name());
    cleanup_stale_harness_dirs(kind, &dir);
    setup(std::fs::create_dir_all(&dir), "create managed harness dir");
    dir
}

/// Initialize `$HOME` + XDG env vars on first call, then wipe the
/// directory's contents on every call so each `TestApp::build` starts
/// against an empty filesystem. Without this, session / history / state
/// files written by one scenario survive into the next - a real source
/// of nondeterminism for libFuzzer, which runs every iteration in the
/// same process.
fn reset_test_home(environment: &ProcessEnvironmentGuard) {
    let dir = TEST_HOME.get_or_init(|| managed_harness_dir("home"));
    // `AppStoryCtx::new` canonicalizes `HOME` before setting cwd, so keep env
    // vars on the same canonical path that the app will use.
    let home = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
    environment.set_var("HOME", &home);
    environment.set_var("XDG_CONFIG_HOME", home.join("config"));
    environment.set_var("XDG_STATE_HOME", home.join("state"));
    environment.set_var("XDG_CACHE_HOME", home.join("cache"));
    environment.set_var("XDG_DATA_HOME", home.join("data"));
    // Wipe everything in `home` so the next scenario sees an empty
    // filesystem. We can't `remove_dir_all` `home` itself because the current
    // process reuses it across fuzz inputs.
    //
    // Keep a stable `cwd` directory under HOME. The scripted RuntimeEnv
    // uses it as the app cwd so story snapshots render `~/cwd`.
    let preserved = home.join("cwd");
    let _ = std::fs::create_dir_all(&preserved);
    if let Ok(entries) = std::fs::read_dir(&home) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == preserved {
                continue;
            }
            let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }

    let sessions = smelt_session::SessionStorage::in_state_dir();
    sessions
        .create_private_dir_all(sessions.state_root())
        .expect("recreate test state directory");
}

fn harness_root(kind: &str) -> PathBuf {
    std::env::temp_dir().join("smelt-fuzz-harness").join(kind)
}

fn process_dir_name() -> String {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let exe: String = exe
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("p{}-{exe}", std::process::id())
}

fn cleanup_stale_harness_dirs(kind: &str, current_dir: &Path) {
    let root = harness_root(kind);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current_dir {
            continue;
        }
        let Some(pid) = entry.file_name().to_str().and_then(process_dir_pid) else {
            continue;
        };
        if !process_is_alive(pid) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn process_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix('p')?;
    let digits = rest.split_once('-')?.0;
    digits.parse().ok()
}

fn process_is_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new("/proc").join(pid.to_string()).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(test)]
mod runtime_path_tests {
    use super::*;

    #[test]
    fn ordinary_apps_coexist_with_independent_runtime_storage() {
        let process_cwd = std::env::current_dir().expect("process cwd");
        let process_home = std::env::var_os("HOME");
        let process_state = std::env::var_os("XDG_STATE_HOME");

        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();

        assert_ne!(first.runtime_home(), second.runtime_home());
        assert_ne!(first.session_storage_root(), second.session_storage_root());
        assert_ne!(first.cwd_str(), second.cwd_str());

        let first_id = first.session_id();
        let second_id = second.session_id();
        first.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
            "first runtime",
        )));
        second.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
            "second runtime",
        )));
        first.session.save_session_and_flush();
        second.session.save_session_and_flush();

        assert!(first.session.core.sessions.reader(&first_id).is_ok());
        assert!(second.session.core.sessions.reader(&second_id).is_ok());
        assert!(first.session.core.sessions.reader(&second_id).is_err());
        assert!(second.session.core.sessions.reader(&first_id).is_err());
        let only_session = |app: &TestApp| {
            let sessions = app.session.core.sessions.list_all_sessions().unwrap();
            assert_eq!(sessions.len(), 1);
            sessions[0].id.clone()
        };
        assert_eq!(only_session(&first), first_id);
        assert_eq!(only_session(&second), second_id);

        assert_eq!(std::env::current_dir().unwrap(), process_cwd);
        assert_eq!(std::env::var_os("HOME"), process_home);
        assert_eq!(std::env::var_os("XDG_STATE_HOME"), process_state);
    }

    #[test]
    fn ordinary_apps_publish_status_in_independent_runtime_roots() {
        let process_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();
        first.publish_public_status();
        second.publish_public_status();

        let first_path = first
            .public_status_path()
            .expect("first status publisher")
            .to_path_buf();
        let second_path = second
            .public_status_path()
            .expect("second status publisher")
            .to_path_buf();
        assert!(first_path.starts_with(first.runtime_dir()));
        assert!(second_path.starts_with(second.runtime_dir()));
        assert_ne!(first_path, second_path);
        assert!(first_path.is_file());
        assert!(second_path.is_file());

        drop(first);
        assert!(!first_path.exists());
        assert!(second_path.is_file());
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR"), process_runtime);

        drop(second);
        assert!(!second_path.exists());
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR"), process_runtime);
    }

    #[test]
    fn ordinary_apps_use_independent_lua_http_caches() {
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();
        let key = format!("runtime-cache-isolation-{}", std::process::id());
        let quoted_key = serde_json::to_string(&key).expect("quote HTTP cache key");

        for (app, value) in [
            (&mut first, "first runtime"),
            (&mut second, "second runtime"),
        ] {
            assert!(app.run_bundled_lua(&format!(
                "__smelt_internal.http.__cache_write({quoted_key}, '{value}')"
            )));
        }
        let read = |app: &mut TestApp| -> String {
            assert!(app.run_bundled_lua(&format!(
                "_G.cached = assert(__smelt_internal.http.__cache_read({quoted_key}))"
            )));
            app.session
                .eval_lua("return _G.cached")
                .expect("read runtime cache")
        };
        let first_value = read(&mut first);
        let second_value = read(&mut second);
        assert_eq!(first_value, "first runtime");
        assert_eq!(second_value, "second runtime");

        let first_root = first.runtime_cache_root();
        let second_root = second.runtime_cache_root();
        assert_ne!(first_root, second_root);
        let first_files = std::fs::read_dir(first_root.join("web"))
            .expect("read first runtime cache directory")
            .map(|entry| entry.expect("first runtime cache entry").path())
            .collect::<Vec<_>>();
        let second_files = std::fs::read_dir(second_root.join("web"))
            .expect("read second runtime cache directory")
            .map(|entry| entry.expect("second runtime cache entry").path())
            .collect::<Vec<_>>();
        assert_eq!(first_files.len(), 1);
        assert_eq!(second_files.len(), 1);
        assert!(first_files[0].starts_with(&first_root));
        assert!(second_files[0].starts_with(&second_root));
        assert_ne!(first_files[0], second_files[0]);
    }

    #[test]
    fn ordinary_apps_resolve_lua_filesystem_and_display_paths_independently() {
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();
        let file_name = format!("runtime-path-{}.txt", first.session_id());
        let quoted_name = serde_json::to_string(&file_name).expect("quote runtime file name");

        first
            .run_lua_result(&format!(
                "assert(smelt.fs.write({quoted_name}, 'first runtime'))"
            ))
            .expect("write first runtime file");
        second
            .run_lua_result(&format!(
                "assert(smelt.fs.write({quoted_name}, 'second runtime'))"
            ))
            .expect("write second runtime file");

        let first_path = Path::new(first.cwd_str()).join(&file_name);
        let second_path = Path::new(second.cwd_str()).join(&file_name);
        assert_eq!(
            std::fs::read_to_string(&first_path).unwrap(),
            "first runtime"
        );
        assert_eq!(
            std::fs::read_to_string(&second_path).unwrap(),
            "second runtime"
        );
        assert_ne!(first_path, second_path);

        let first_display: String = first
            .eval_lua(&format!(
                "return smelt.path.display({})",
                serde_json::to_string(&first_path.to_string_lossy()).unwrap()
            ))
            .unwrap();
        let second_display: String = second
            .eval_lua(&format!(
                "return smelt.path.display({})",
                serde_json::to_string(&second_path.to_string_lossy()).unwrap()
            ))
            .unwrap();
        assert_eq!(first_display, file_name);
        assert_eq!(second_display, file_name);

        let first_expanded: String = first
            .eval_lua("return smelt.path.expand('~/nested')")
            .unwrap();
        let second_expanded: String = second
            .eval_lua("return smelt.path.expand('$HOME/nested')")
            .unwrap();
        assert_eq!(
            PathBuf::from(first_expanded),
            first.runtime_home().join("nested")
        );
        assert_eq!(
            PathBuf::from(second_expanded),
            second.runtime_home().join("nested")
        );

        let first_summary: String = first
            .eval_lua(&format!(
                "return smelt.tools.default_summary({{ file_path = {} }})",
                serde_json::to_string(&first_path.to_string_lossy()).unwrap()
            ))
            .unwrap();
        let second_summary: String = second
            .eval_lua(&format!(
                "return smelt.tools.default_summary({{ file_path = {} }})",
                serde_json::to_string(&second_path.to_string_lossy()).unwrap()
            ))
            .unwrap();
        assert_eq!(first_summary, file_name);
        assert_eq!(second_summary, file_name);
        assert!(!std::env::current_dir().unwrap().join(&file_name).exists());
    }

    #[test]
    fn ordinary_apps_display_notebook_paths_from_their_runtime_roots() {
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();

        for app in [&mut first, &mut second] {
            let missing = app.runtime_home().join("missing.ipynb");
            let quoted_path =
                serde_json::to_string(&missing.to_string_lossy()).expect("quote notebook path");
            assert!(app.run_bundled_lua(&format!(
                "smelt.spawn(function() local _, err = __smelt_internal.notebook.apply_edit({{ notebook_path = {quoted_path} }}); _G.notebook_error = err end)"
            )));
            app.drive_lua_tasks();
            let error: String = app
                .session
                .eval_lua("return assert(_G.notebook_error)")
                .expect("evaluate missing notebook edit");
            assert_eq!(error, "file not found: ~/missing.ipynb");
        }
    }

    #[test]
    fn ordinary_apps_persist_lua_state_in_independent_runtime_roots() {
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();
        let key = format!("runtime_isolation_{}", first.session_id());
        let quoted_key = serde_json::to_string(&key).expect("quote Lua state key");

        first
            .run_lua_result(&format!(
                "smelt.state.persistent({quoted_key}):set('value', 'first')"
            ))
            .expect("persist first runtime state");
        second
            .run_lua_result(&format!(
                "smelt.state.persistent({quoted_key}):set('value', 'second')"
            ))
            .expect("persist second runtime state");

        let relative_path = Path::new("state")
            .join("smelt")
            .join("plugins")
            .join(format!("{key}.json"));
        let first_path = first.runtime_home().join(&relative_path);
        let second_path = second.runtime_home().join(&relative_path);
        let process_path = smelt_paths::state_dir()
            .join("plugins")
            .join(format!("{key}.json"));
        let first_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&first_path).expect("read first runtime state"))
                .expect("parse first runtime state");
        let second_json: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&second_path).expect("read second runtime state"),
        )
        .expect("parse second runtime state");

        assert_eq!(first_json["value"], "first");
        assert_eq!(second_json["value"], "second");
        assert_ne!(first_path, second_path);
        assert!(!process_path.exists(), "process-global state was mutated");
    }

    #[test]
    fn ordinary_apps_refresh_agent_inputs_from_their_runtime_paths() {
        let mut first = TestApp::builder().build();
        let mut second = TestApp::builder().build();

        for (app, label) in [(&first, "first"), (&second, "second")] {
            let config_dir = app.runtime_home().join("config/smelt");
            std::fs::create_dir_all(&config_dir).expect("create runtime config directory");
            std::fs::write(
                config_dir.join("AGENTS.md"),
                format!("{label} global instructions"),
            )
            .expect("write runtime instructions");
            std::fs::write(
                std::path::Path::new(app.cwd_str()).join("AGENTS.md"),
                format!("{label} project instructions"),
            )
            .expect("write project instructions");
            let skill_dir = app.runtime_home().join("config/smelt/skills/runtime_probe");
            std::fs::create_dir_all(&skill_dir).expect("create runtime skill directory");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!(
                    "---\nname: runtime-probe\ndescription: {label} runtime skill\n---\n{label} skill body\n"
                ),
            )
            .expect("write runtime skill");
        }

        first.reload_lua();
        second.reload_lua();

        let first_instructions = first
            .session
            .core
            .prompt_inputs
            .instructions_text()
            .expect("first runtime instructions");
        let second_instructions = second
            .session
            .core
            .prompt_inputs
            .instructions_text()
            .expect("second runtime instructions");
        assert!(first_instructions.contains("first global instructions"));
        assert!(first_instructions.contains("first project instructions"));
        assert!(!first_instructions.contains("second"));
        assert!(second_instructions.contains("second global instructions"));
        assert!(second_instructions.contains("second project instructions"));
        assert!(!second_instructions.contains("first"));

        let first_skill = first
            .session
            .core
            .prompt_inputs
            .skills
            .content("runtime-probe")
            .expect("first runtime skill");
        let second_skill = second
            .session
            .core
            .prompt_inputs
            .skills
            .content("runtime-probe")
            .expect("second runtime skill");
        assert!(first_skill.contains("first skill body"));
        assert!(!first_skill.contains("second skill body"));
        assert!(second_skill.contains("second skill body"));
        assert!(!second_skill.contains("first skill body"));
    }
}
