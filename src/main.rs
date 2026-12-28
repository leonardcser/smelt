mod acp;
mod build;
mod cli;
mod control;
mod headless;
mod logging;
mod parts;
mod restart;
mod setup;
mod startup;
mod status;
mod upgrade;

use cli::{
    Commands, ConfigCommand, ExportCommand, ExportJsonlArgs, LaunchKind, SessionCommand,
    SessionDoctorArgs,
};
use headless::Printer;
use smelt_core::prompt_inputs::{PromptInputs, SystemPrompt};
use smelt_core::FrontendKind;
use smelt_harness::session::{RunOptions, Stay};
use smelt_lifecycle::exit::HANDOFF_ENV;
use smelt_lifecycle::signals;
use smelt_lifecycle::startup::Services;
use std::path::PathBuf;
use std::sync::Arc;
use tui::app::Opening;

smelt_core::install_allocator!(CLI_ALLOCATOR<false>);

#[derive(Debug, serde::Serialize)]
struct SessionDoctorOutput {
    database: PathBuf,
    schema_version: i32,
    issues: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<smelt_store::StorageStats>,
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), String> {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    serde_json::to_writer(&mut handle, value).map_err(|err| err.to_string())?;
    use std::io::Write;
    writeln!(handle).map_err(|err| err.to_string())
}

/// The upgrade settings from the user's config. Project config is not loaded: a
/// repository must not choose which smelt build gets installed.
fn configured_upgrades(
    lua: smelt_core::lua::LuaRuntime,
    env: Arc<smelt_core::env::RuntimeEnv>,
) -> Result<upgrade::Configured, String> {
    let runtime =
        tui::app::TuiApp::preview_config(lua, env, smelt_core::lua::LoadSource::UserConfig)
            .map_err(|err| {
                format!("{err}\nhint: fix the config, or pass --channel stable|unstable")
            })?;
    let settings = &runtime.settings;
    Ok(upgrade::Configured {
        channel: match settings.autoupgrade_channel.as_str() {
            "unstable" => upgrade::Channel::Unstable,
            _ => upgrade::Channel::Stable,
        },
        installs: matches!(settings.autoupgrade.as_str(), "auto" | "install"),
    })
}

fn run_config_command(
    command: ConfigCommand,
    lua: smelt_core::lua::LuaRuntime,
    env: Arc<smelt_core::env::RuntimeEnv>,
) {
    match command {
        ConfigCommand::Default => setup::print_default_config(),
        ConfigCommand::Check => {
            if let Err(err) =
                tui::app::TuiApp::preview_config(lua, env, smelt_core::lua::LoadSource::UserConfig)
            {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    }
}

fn run_models_command(
    json: bool,
    lua: smelt_core::lua::LuaRuntime,
    env: Arc<smelt_core::env::RuntimeEnv>,
) -> Result<(), String> {
    let runtime = tui::app::TuiApp::preview_config(lua, env, smelt_core::lua::LoadSource::Config)?;
    let models = smelt_harness::session::models(&runtime);
    if json {
        return print_json(&models);
    }
    for model in models {
        match model.resolved.filter(|id| id != &model.name) {
            Some(id) => println!("{}\t{id}", model.key),
            None => println!("{}", model.key),
        }
    }
    Ok(())
}

fn run_export_command(command: ExportCommand) {
    let sessions = smelt_session::SessionStorage::in_state_dir();
    let result = match command {
        ExportCommand::History(args) => export_jsonl(args, |session, out| {
            sessions
                .export_history_jsonl(session, out)
                .map_err(|err| err.to_string())
        }),
        ExportCommand::Requests(args) => export_jsonl(args, |session, out| {
            sessions
                .export_requests_jsonl(session, out)
                .map_err(|err| err.to_string())
        }),
    };
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn export_jsonl<F>(args: ExportJsonlArgs, export: F) -> Result<(), String>
where
    F: FnOnce(&str, &mut dyn std::io::Write) -> Result<(), String>,
{
    if let Some(path) = args.output {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&path)
            .map_err(|err| format!("failed to create {}: {err}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|err| format!("failed to secure {}: {err}", path.display()))?;
        }
        export(&args.session, &mut file)
    } else {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        export(&args.session, &mut handle)
    }
}

fn session_doctor(session: Option<&str>) -> Result<SessionDoctorOutput, String> {
    let sessions = smelt_session::SessionStorage::in_state_dir();
    let store = sessions.store();
    let issues = store
        .integrity_issues()
        .map_err(|err| format!("failed to check session database: {err}"))?;
    let (session_id, stats) = match session {
        Some(reference) => {
            let reader = sessions.reader(reference).map_err(|err| err.to_string())?;
            let stats = reader
                .storage_stats(store)
                .map_err(|err| format!("failed to read storage stats: {err}"))?;
            (Some(reader.session_id().to_owned()), Some(stats))
        }
        None => (None, None),
    };
    Ok(SessionDoctorOutput {
        database: store.database_path(),
        schema_version: smelt_store::SCHEMA_VERSION,
        issues,
        session_id,
        stats,
    })
}

fn print_doctor_output(output: &SessionDoctorOutput) {
    println!("database: {}", output.database.display());
    println!("schema_version: {}", output.schema_version);
    println!(
        "status: {}",
        if output.issues.is_empty() {
            "healthy"
        } else {
            "degraded"
        }
    );
    for issue in &output.issues {
        println!("issue: {issue}");
    }
    if let (Some(session_id), Some(stats)) = (&output.session_id, &output.stats) {
        println!("session: {session_id}");
        println!("database_bytes: {}", stats.database_bytes);
        println!("wal_bytes: {}", stats.wal_bytes);
        println!("history_rows: {}", stats.history_rows);
        println!("history_text_bytes: {}", stats.history_text_bytes);
        println!("transcript_rows: {}", stats.transcript_rows);
        println!("request_rows: {}", stats.request_rows);
    }
}

fn run_session_doctor(args: SessionDoctorArgs) -> Result<(), String> {
    let output = session_doctor(args.session.as_deref())?;
    if args.json {
        print_json(&output)?;
    } else {
        print_doctor_output(&output);
    }
    if output.issues.is_empty() {
        Ok(())
    } else {
        Err("session database failed its integrity check".into())
    }
}

async fn run_session_command(command: SessionCommand) {
    let result = match command {
        // Control must own stdin before any user or project code can run.
        SessionCommand::Live => Err("local control does not accept Lua-defined flags".into()),
        SessionCommand::Complete => smelt_control::door::complete_from_env()
            .await
            .map(|()| {
                println!("session completion requested; applies when the current work succeeds");
            })
            .map_err(|error| error.to_string()),
        SessionCommand::Doctor(args) => run_session_doctor(args),
        SessionCommand::Backup(args) => smelt_session::SessionStorage::in_state_dir()
            .store()
            .backup_to(&args.output)
            .map(|()| println!("backup: {}", args.output.display()))
            .map_err(|err| format!("failed to back up sessions: {err}")),
    };
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn maybe_run_lsp_daemon_command(runtime: &tokio::runtime::Runtime) -> bool {
    let mut args = std::env::args_os();
    let _program = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new("lsp-daemon")) {
        return false;
    }
    let Some(socket) = args.next() else {
        eprintln!("error: lsp-daemon requires a socket path");
        std::process::exit(2);
    };
    let result = runtime.block_on(smelt_core::lsp::run_daemon(PathBuf::from(socket)));
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    true
}

/// Moves to the directory the saved session worked in. `None` without a saved
/// directory; an error once that directory is gone.
fn restore_canonical_session_cwd_for_launch(
    env: &smelt_core::env::RuntimeEnv,
    id_or_prefix: &str,
) -> Result<Option<PathBuf>, String> {
    let sessions = smelt_session::SessionStorage::new(env.state_dir().clone());
    let Some(saved) = sessions
        .load_state(id_or_prefix)
        .ok()
        .and_then(|session| session.cwd)
        .filter(|cwd| !cwd.trim().is_empty())
    else {
        return Ok(None);
    };
    let enter = || {
        let cwd = std::fs::canonicalize(saved.trim())?;
        std::env::set_current_dir(&cwd)?;
        std::io::Result::Ok(cwd)
    };
    let cwd = enter().map_err(|error| format!("cannot continue in {}: {error}", saved.trim()))?;
    std::env::set_var("PWD", &cwd);
    env.set_cwd(cwd.clone());
    Ok(Some(cwd))
}

fn main() {
    smelt_core::build_info::install(build::INFO);
    // Before an upgrade can replace it: afterwards some platforms name the
    // running image after its deleted file.
    let exe = std::env::current_exe().ok();
    // Keep what only this process should know out of environment snapshots, Lua
    // and child processes. Do this before starting any threads.
    let take_env = |name| {
        let value = std::env::var_os(name);
        std::env::remove_var(name);
        value
    };
    let launched = Launched {
        resume_token: take_env(tui::program_resume::TOKEN_ENV)
            .and_then(|token| token.into_string().ok()),
        handoff_path: take_env(HANDOFF_ENV).map(PathBuf::from),
        exe: exe.clone(),
    };
    logging::install();
    smelt_core::allocator::configure();
    upgrade::cleanup_stale_staging();
    std::panic::set_hook(Box::new(|info| {
        tui::window::restore_after_crash();
        eprintln!("{info}");
    }));

    if status::maybe_run_fast_status_command() {
        return;
    }

    if startup::option_args(std::env::args_os()).any(|arg| arg == "--bench") {
        smelt_perf::perf::enable();
        smelt_perf::alloc::enable();
        smelt_perf::perf::timestamp_us();
    }

    let runtime_startup = smelt_perf::perf::begin("startup:tokio_runtime");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("create tokio runtime");
    drop(runtime_startup);
    if control::try_run(&runtime, exe.as_deref()) || maybe_run_lsp_daemon_command(&runtime) {
        return;
    }
    let restart = runtime.block_on(async_main(launched));
    // Background work ends with the runtime, as it does on exit.
    drop(runtime);
    if let Some(restart) = restart {
        let Some(exe) = exe else {
            eprintln!("smelt: restart failed: cannot locate the smelt executable");
            std::process::exit(1);
        };
        let error = restart.run(&exe);
        eprintln!("smelt: restart failed: {error}");
        if let Some(hint) = restart.hint() {
            eprintln!("\nresume with:\n{hint}\n");
        }
        std::process::exit(1);
    }
}

/// What whoever started this process gave it besides its arguments.
struct Launched {
    /// Lets smelt tell its terminal how to reopen the session.
    resume_token: Option<String>,
    /// What the process that this one takes over from left.
    handoff_path: Option<PathBuf>,
    exe: Option<PathBuf>,
}

/// Returns the command that continues the session when it asked to restart.
async fn async_main(launched: Launched) -> Option<restart::Restart> {
    // Argv's launch flags apply before anything reads the environment: `-C`
    // moves the process, and `--config` or `--clean` picks the user config.
    let lua_early_startup = smelt_perf::perf::begin("startup:lua_early");
    let startup::Launch {
        mut cwd,
        initial_message,
        host_cwd,
        kind,
        config,
        lua: cli_lua,
    } = startup::prepare_launch(std::env::args_os(), smelt_paths::process_cwd());
    // The prompt may have come from what was piped to smelt. Without a terminal
    // this process goes on, and says what is wrong with the command line, if
    // anything, before it asks for one.
    #[cfg(unix)]
    let terminal = kind.takes_terminal() && tui::window::read_from_terminal().is_ok();
    #[cfg(not(unix))]
    let terminal = kind.takes_terminal();
    let environment_startup = smelt_perf::perf::begin("startup:environment");
    let env = Arc::new(
        smelt_core::env::RuntimeEnv::snapshot()
            .with_user_config(config)
            .with_exe(launched.exe),
    );
    drop(environment_startup);

    // Mirror the embedded runtime tree to the user data directory's `builtins/` tree
    // on first launch / after a version bump, so the `customize` skill
    // can point the agent at on-disk source for inspection. Nothing reads the
    // mirror during startup, so it is written off the startup path. Best-effort:
    // a failure here just means the skill's example links won't resolve,
    // not that smelt can't run.
    let data_dir = env.data_dir().clone();
    std::thread::spawn(move || {
        if let Err(e) = smelt_core::lua::ensure_builtins_extracted(&data_dir) {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "builtins_extract_failed",
                &serde_json::json!({ "error": e.to_string() }),
            );
        }
    });

    // Two-pass startup so `early.lua` can declare extra CLI flags
    // before argv is parsed:
    //
    //   1. Build a Lua runtime and run `early.lua` (restricted `smelt`
    //      table, only `cli`/`builtins`/`provider`/`phase` available).
    //      Any `smelt.cli.register_flag{}` calls push specs onto
    //      `LuaShared::cli_flag_specs`.
    //   2. Parse argv with those specs next to the built-in command
    //      line. Built-in flags land in `Args`; Lua flag values land in
    //      `cli_flag_values` for `smelt.cli.get(name)` to read back.
    //
    // We do the early run BEFORE detecting the `auth` subcommand
    // because the parser can't know about Lua flags until early has fired.
    env.set_cwd(cwd.clone());
    let mut lua_runtime = smelt_core::lua::LuaRuntime::new_for_runtime(
        &env,
        kind.frontend(),
        std::env::var_os("SMELT_RUNTIME_DIR").map(std::path::PathBuf::from),
        Some(cwd.clone()),
    )
    .with_api(smelt_harness::session::api::register);
    lua_runtime.set_cli_lua(cli_lua);
    lua_runtime.load_bundled_early();
    lua_runtime.load_early_init();
    lua_runtime.load_project_early_init(&cwd);
    drop(lua_early_startup);

    let cli_parse_startup = smelt_perf::perf::begin("startup:cli_parse");
    let lua_flag_specs: Vec<smelt_core::lua::FlagSpec> = lua_runtime
        .shared()
        .cli_flag_specs
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();

    let lua_command_specs: Vec<smelt_core::lua::CommandSpec> = lua_runtime
        .shared()
        .cli_command_specs
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    // `-C` and the other launch flags were applied above and are left out.
    let argv = startup::cli_args(std::env::args_os().skip(1));
    let (mut args, mut lua_flag_values, lua_command) =
        cli::parse(argv, &lua_flag_specs, &lua_command_specs).unwrap_or_else(|error| error.exit());
    // Whoever chose the ID wants that session, started before or not.
    if let Some(id) = args.origin.id.as_ref().filter(|id| {
        let storage = smelt_session::SessionStorage::in_state_dir();
        storage.resolve(id).is_ok()
    }) {
        let id = smelt_core::lua::FlagValue::String(id.clone());
        lua_flag_values.insert(cli::RESUME_FLAG.into(), id);
    }
    let resume_flag = match lua_flag_values.get(cli::RESUME_FLAG) {
        Some(smelt_core::lua::FlagValue::String(id)) => Some(id.clone()),
        _ => None,
    };
    if resume_flag.is_none() && args.origin.started_by.is_none() {
        args.origin.started_by = control::calling_session();
    }
    // In a UI the flag only opens the picker. The session it shows resumes.
    if kind.takes_terminal() && resume_flag.as_deref().is_some_and(|id| !id.is_empty()) {
        lua_flag_values.insert(cli::RESUME_FLAG.into(), smelt_core::lua::FlagValue::None);
    }
    if let Ok(mut map) = lua_runtime.shared().cli_flag_values.lock() {
        *map = lua_flag_values;
    }
    if let Ok(mut command) = lua_runtime.shared().cli_command.lock() {
        command.clone_from(&lua_command);
    }
    lua_runtime.freeze_launch_inputs();
    drop(cli_parse_startup);

    if let Some(command) = args.command.take() {
        match command {
            Commands::Auth => {
                setup::run_auth_command().await;
                return None;
            }
            Commands::Config(command) => {
                run_config_command(command, lua_runtime, env);
                return None;
            }
            Commands::Export(command) => {
                run_export_command(command);
                return None;
            }
            Commands::Models { json } => {
                if let Err(err) = run_models_command(json, lua_runtime, env) {
                    eprintln!("error: {err}");
                    std::process::exit(1);
                }
                return None;
            }
            Commands::Session(command) => {
                run_session_command(command).await;
                return None;
            }
            Commands::Status(status_args) => {
                status::run_status_command(status_args);
                return None;
            }
            Commands::Upgrade(upgrade_args) => {
                upgrade::run_upgrade_command(upgrade_args, || {
                    configured_upgrades(lua_runtime, env)
                })
                .await;
                return None;
            }
        }
    }

    let initial_message = initial_message
        .unwrap_or_else(|error| {
            eprintln!("error: {error}");
            std::process::exit(1);
        })
        .or_else(|| args.message.take());
    if kind == LaunchKind::OneShot
        && initial_message
            .as_deref()
            .is_none_or(|message| message.trim().is_empty())
    {
        eprintln!("error: --headless requires a non-empty message or --prompt-file");
        std::process::exit(1);
    }
    debug_assert_eq!(kind, args.kind, "argv pre-scan and parser disagree");
    // A Lua subcommand such as `smelt diff` runs its plugin's UI without an
    // agent session: nothing to resume, set up, persist or publish.
    let agent_session = lua_command.is_none();
    // The session runs in a process of its own, so it outlives this terminal
    // and others can show it. `--host` starts it on another machine.
    let apart = kind == LaunchKind::Window && agent_session && args.host.is_none();

    if !terminal && kind.takes_terminal() {
        eprintln!("error: smelt needs a terminal; see `smelt --help` for other ways to run it");
        std::process::exit(1);
    }

    if args.host.is_some() && !agent_session {
        eprintln!("error: --host shows a session, not a subcommand");
        std::process::exit(2);
    }
    let restart_config = lua_runtime.config_args();
    let here = smelt_core::sessions::here(env.state_dir(), env.exe(), restart_config.clone());
    let resume = resume_flag.as_deref().filter(|id| !id.is_empty());
    // A preview waits for a session whose ID was chosen before it starts.
    let awaited = args.origin.id.take_if(|_| args.preview);
    if args.preview && awaited.is_none() && resume.is_none() {
        eprintln!("error: --preview needs the session to show; add --resume <ID>");
        std::process::exit(2);
    }
    // The session to show, which may not have started yet.
    let find = awaited.as_deref().or(resume).filter(|_| apart);
    // A preview with a whole ID asks nobody before it draws.
    let is_whole = |address: &str| {
        let id = address.rsplit('/').next();
        id.is_some_and(smelt_session::is_session_id)
    };
    let shown = match find {
        Some(address) if args.preview && is_whole(address) => Some(here.session(address)),
        Some(address) => match here.find(address).await {
            Ok(session) => Some(session),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        },
        None => apart.then(|| {
            let now = protocol::clock::unix_ms(std::time::SystemTime::now());
            let id = smelt_session::new_session_id(now, std::process::id());
            here.session(&id)
        }),
    };
    let resumed_here = resume.filter(|id| args.host.is_none() && !id.contains('/'));
    if let Some(id) = resumed_here {
        match restore_canonical_session_cwd_for_launch(&env, id) {
            Ok(restored) => cwd = restored.unwrap_or(cwd),
            // Nobody watches the session, so it must not work in a directory
            // that its conversation is not about.
            Err(error) if matches!(kind, LaunchKind::Detached | LaunchKind::OneShot) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
            Err(_) => {}
        }
    }

    if kind == LaunchKind::OneShot && resume_flag.as_deref() == Some("") {
        eprintln!("error: --resume needs a session id without a terminal UI");
        std::process::exit(2);
    }
    if kind == LaunchKind::Acp {
        if resume_flag.is_some() {
            eprintln!("error: --acp opens sessions through the client; drop --resume");
            std::process::exit(2);
        }
        let shutdown = Arc::new(tokio::sync::Notify::new());
        notify_on_signal(&shutdown);
        let sessions = acp::Sessions {
            host: here.clone(),
            flags: restart::session_flags(&args.explicit_flags)
                .map(|(name, value)| restart::flag(name, value))
                .collect(),
            cwd,
        };
        let input = tokio::io::BufReader::new(tokio::io::stdin());
        acp::serve(sessions, input, tokio::io::stdout(), shutdown).await;
        return None;
    }

    // First-run wizard: only prompt when startup has no provider source at all:
    // no provider CLI overrides, no config file, and no stored OAuth login.
    // The wizard writes to init.lua; the config loads it below.
    let default_init_lua = (*env.user_config() == smelt_paths::UserConfig::default())
        .then(|| env.user_config().init_lua())
        .flatten();
    let has_provider_cli_flags = args.api_base.is_some()
        || args.api_key_env.is_some()
        || args.provider_type.is_some()
        || args.model.is_some();
    let shows_here = |session: &smelt_control::Client| session.host().is_here();
    if shown.as_ref().is_some_and(shows_here)
        && !has_provider_cli_flags
        && default_init_lua.as_deref().is_some_and(|p| !p.exists())
        && !setup::has_authed_provider()
        && !setup::run_initial_setup(default_init_lua.as_deref().unwrap()).await
    {
        std::process::exit(1);
    }

    let flags = restart::window_flags(&args.explicit_flags, args.ephemeral);
    let (initial_message, viewer) = match (args.host.take(), shown) {
        (Some(host), _) => {
            let start = smelt_control::Start {
                task: initial_message,
                host: Some(host),
                started_by: args.origin.started_by.clone(),
                resume: resume_flag.clone(),
                cwd: host_cwd,
                model: args.model.take(),
                mode: args.mode.take(),
                reasoning: args.reasoning_effort.take(),
                idle_exit: Some(smelt_control::HOST_IDLE_EXIT.as_secs()),
                ..Default::default()
            };
            let (session, opening) = open_on_host(&here, start).await.unwrap_or_else(|error| {
                eprintln!("error: {error}");
                std::process::exit(1);
            });
            let viewer = tui::app::Viewer::new(session, opening, flags, false);
            (None, Some(viewer))
        }
        (None, Some(session)) => {
            let opening = match (args.preview, &awaited) {
                (true, Some(_)) => Opening::Await,
                (true, None) => Opening::Runs,
                // The host that its address names starts it, if need be.
                _ if !session.host().is_here() => Opening::Runs,
                _ => Opening::Saved {
                    flags: flags.for_new(),
                },
            };
            let viewer = tui::app::Viewer::new(session, opening, flags, args.preview);
            (initial_message, Some(viewer))
        }
        (None, None) => (initial_message, None),
    };
    let frontend = match &viewer {
        Some(viewer) if viewer.is_here() => FrontendKind::Viewer,
        Some(_) => FrontendKind::RemoteViewer,
        None if agent_session => kind.frontend(),
        None => FrontendKind::Command,
    };
    lua_runtime.shared().set_frontend(frontend);
    let shows_ui = frontend.shows_ui();

    // Git runs while Lua loads; the workspace reads the result when it is built.
    smelt_worktree::ProjectSnapshot::prefetch(env.cwd().to_path_buf());

    let resolution_startup = smelt_perf::perf::begin("startup:resolution");
    let clock: Arc<dyn protocol::clock::Clock> = Arc::new(protocol::clock::RealClock);
    let resolved = smelt_lifecycle::startup::resolve(
        &startup::parse(&args, &env),
        lua_runtime.to_config(),
        &lua_runtime.mode_names(),
    );
    let smelt_lifecycle::startup::ResolvedStartup {
        runtime,
        overrides: startup_overrides,
        selections: startup_selections,
        managed_models,
    } = resolved.unwrap_or_else(|error| {
        eprintln!("error: {error}");
        std::process::exit(1);
    });
    if let Some(level) = protocol::log::parse_level(&args.log_level) {
        protocol::log::set_level(level);
    } else {
        eprintln!(
            "warning: invalid --log-level {}, defaulting to info",
            args.log_level
        );
    }

    if shows_ui {
        smelt_perf::perf::record_value("startup:syntax_warmup_scheduled", 1);
        std::thread::spawn(tui::warm_up_syntect);
    }

    drop(resolution_startup);

    // Both reload and restart must find the same file after a cwd change.
    let system_prompt = startup::system_prompt(&args, &env.cwd());
    let system_prompt_path = match &system_prompt {
        SystemPrompt::File(path) => Some(path.clone()),
        _ => None,
    };

    let setup = parts::Setup {
        runtime,
        overrides: startup_overrides,
        selections: startup_selections,
        lua: lua_runtime,
        env,
        handoff: launched.handoff_path,
    };
    let ended = if shows_ui {
        let resume_token = launched.resume_token.clone();
        let launch = |handoff: Option<_>| tui::app::RunOptions {
            screen: tui::app::ScreenOptions {
                resume_token,
                // The shell command stands above, unless a restart comes after
                // the line it already printed. A Lua subcommand prints only an
                // error, which goes right under the command.
                blank_line: agent_session && handoff.is_none(),
            },
            logs: logging::logs_dir(),
            initial_message,
            handoff,
        };
        parts::run_ui(setup, viewer, launch).await
    } else {
        let services_startup = smelt_perf::perf::begin("startup:services");
        setup.lua.shared().services.lsp.configure_detached(
            setup.runtime.lsp.clone(),
            &cwd,
            setup.env.home(),
        );
        // Loading TLS roots takes milliseconds, so it overlaps what follows.
        let http_client = std::thread::spawn(|| {
            smelt_llm::http_client_builder()
                .user_agent(concat!("smelt/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_else(|_| smelt_llm::http_client())
        });
        let prompt_inputs = PromptInputs::read(Arc::clone(&setup.env), system_prompt)
            .unwrap_or_else(|error| {
                eprintln!("error: {error}");
                std::process::exit(1);
            });
        let agent = parts::Agent {
            services: Services::start(&setup.runtime.mcp, &setup.env.cwd(), clock),
            prompt_inputs,
            managed_models,
            persistence: persistence(args.ephemeral),
            origin: args.origin,
        };
        drop(services_startup);
        let http_client = http_client.join().expect("build HTTP client");
        let launch = |stay| {
            move |handoff| RunOptions {
                http_client,
                resume: resume_flag.filter(|id| !id.is_empty()),
                initial_message,
                stay,
                handoff,
            }
        };
        let run = |stay| parts::run_session(setup, agent, launch(stay));
        match kind {
            LaunchKind::OneShot => {
                let (reports, received) = tokio::sync::mpsc::unbounded_channel();
                let printer = Printer::new(args.format, args.color, args.verbose);
                let (ended, printer) =
                    tokio::join!(run(Stay::Once(reports)), printer.follow(received));
                printer.finish(&ended.status);
                ended
            }
            LaunchKind::Detached => {
                let idle_exit = args.idle_exit.map(std::time::Duration::from_secs);
                run(Stay::Background(idle_exit)).await
            }
            _ => run(Stay::Attended).await,
        }
    };
    if let Some(message) = &ended.status.message {
        eprintln!("{message}");
    }
    if let Some(next) = ended.next {
        let explicit_flags = match next.same_session {
            true => args.explicit_flags.as_slice(),
            false => &[],
        };
        return Some(restart::Restart::new(
            next.argv,
            next.handoff,
            restart_config,
            explicit_flags,
            next.selections.as_ref(),
            system_prompt_path,
            launched.resume_token,
        ));
    }
    smelt_perf::perf::print_summary();
    if ended.status.code != 0 {
        std::process::exit(ended.status.code);
    }
    None
}

/// The session on another machine that `start` starts, or that runs there
/// already. Its UI does not wait for it, only for `ssh`, which may ask for a
/// passphrase while the terminal is still free.
async fn open_on_host(
    here: &smelt_control::Host,
    mut start: smelt_control::Start,
) -> Result<(smelt_control::Client, Opening), smelt_control::SessionError> {
    if start.resume.as_deref() == Some("") {
        return Err("--resume needs a session id with --host".into());
    }
    let host = start.take_host()?;
    let host = host.map_or_else(|| here.clone(), |name| here.host(&name));
    let client = match &start.resume {
        Some(session) => {
            let client = host.find(session).await?;
            start.resume = Some(client.session().to_owned());
            client
        }
        None => {
            host.connect().await?;
            let now = protocol::clock::unix_ms(std::time::SystemTime::now());
            // With a key its ID is known before it starts.
            start.key = Some(smelt_session::new_session_id(now, std::process::id()));
            host.session(&start.keyed_session().expect("it has a key"))
        }
    };
    Ok((client, Opening::Start(Box::new(start))))
}

/// Where the session is saved.
fn persistence(ephemeral: bool) -> smelt_session::SessionPersistence {
    if !ephemeral {
        return smelt_session::SessionPersistence::Persistent;
    }
    smelt_session::SessionPersistence::ephemeral().unwrap_or_else(|error| {
        eprintln!("error: failed to create ephemeral session directory: {error}");
        std::process::exit(1);
    })
}

/// Wakes `end` once a signal asks the process to end.
fn notify_on_signal(end: &Arc<tokio::sync::Notify>) {
    let end = Arc::clone(end);
    let end = move |_| {
        end.notify_one();
        true
    };
    signals::watch(end, || {}).expect("install signal handlers");
}
