mod acp;
mod cli;
mod control;
mod logging;
mod restart;
mod setup;
mod startup;
mod status;
mod upgrade;

use cli::{
    ColorMode, Commands, ConfigCommand, ExportCommand, ExportJsonlArgs, LaunchKind, OutputFormat,
    SessionCommand, SessionDoctorArgs,
};
use std::path::PathBuf;
use std::sync::Arc;

#[global_allocator]
static ALLOCATOR: smelt_core::allocator::Allocator<false> = smelt_core::allocator::CLI_ALLOCATOR;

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

/// The `autoupgrade_channel` setting from the user's config. Project config
/// is not loaded: a repository must not choose which smelt build gets
/// installed.
fn configured_upgrade_channel(
    lua: smelt_core::lua::LuaRuntime,
    env: Arc<smelt_core::env::RuntimeEnv>,
) -> Result<upgrade::Channel, String> {
    let settings = tui::app::TuiApp::user_settings(lua, env)
        .map_err(|err| format!("{err}\nhint: fix the config, or pass --channel stable|unstable"))?;
    Ok(match settings.autoupgrade_channel.as_str() {
        "unstable" => upgrade::Channel::Unstable,
        _ => upgrade::Channel::Stable,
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
            if let Err(err) = tui::app::TuiApp::user_settings(lua, env) {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    }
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
        handoff_path: take_env(tui::app::handoff::PATH_ENV).map(PathBuf::from),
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
    );
    lua_runtime.set_cli_lua(cli_lua);
    lua_runtime.load_bundled_early();
    lua_runtime.load_early_init();
    lua_runtime.load_project_early_init(&cwd);
    drop(lua_early_startup);

    let cli_parse_startup = smelt_perf::perf::begin("startup:cli_parse");
    let lua_flag_specs: Vec<tui::FlagSpec> = lua_runtime
        .shared()
        .cli_flag_specs
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();

    let lua_command_specs: Vec<tui::CommandSpec> = lua_runtime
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
        let id = tui::FlagValue::String(id.clone());
        lua_flag_values.insert(cli::RESUME_FLAG.into(), id);
    }
    let resume_flag = match lua_flag_values.get(cli::RESUME_FLAG) {
        Some(tui::FlagValue::String(id)) => Some(id.clone()),
        _ => None,
    };
    // In a UI the flag only opens the picker. The session it shows resumes.
    if kind.takes_terminal() && resume_flag.as_deref().is_some_and(|id| !id.is_empty()) {
        let separate = args.host.is_some() || (cfg!(unix) && !args.ephemeral);
        if separate {
            lua_flag_values.insert(cli::RESUME_FLAG.into(), tui::FlagValue::None);
        }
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
                    configured_upgrade_channel(lua_runtime, env)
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
    // A session that is saved runs in a process of its own, so it outlives this
    // terminal and others can show it.
    let apart = cfg!(unix) && kind == LaunchKind::Window && agent_session && !args.ephemeral;
    let frontend = match kind.frontend() {
        _ if apart => smelt_core::FrontendKind::Viewer,
        frontend => frontend,
    };
    lua_runtime.shared().set_frontend(frontend);
    let has_ui = frontend.is_interactive();

    if !terminal && kind.takes_terminal() {
        eprintln!("error: smelt needs a terminal; see `smelt --help` for other ways to run it");
        std::process::exit(1);
    }

    if args.host.is_some() && !agent_session {
        eprintln!("error: --host shows a session, not a subcommand");
        std::process::exit(2);
    }
    let restart_config = lua_runtime.config_args();
    let launcher = env
        .exe()
        .map(|exe| smelt_core::sessions::launcher(exe, env.state_dir(), restart_config.clone()));
    let sessions = smelt_session::SessionStorage::new(env.state_dir().clone());
    let here = smelt_core::sessions::host(sessions, launcher);
    let resume = resume_flag.as_deref().filter(|id| !id.is_empty());
    // A preview waits for a session whose ID was chosen before it starts.
    let awaited = args.origin.id.take_if(|_| args.preview);
    if args.preview && awaited.is_none() && resume.is_none() {
        eprintln!("error: --preview needs the session to show; add --resume <ID>");
        std::process::exit(2);
    }
    // The session to show, which may not have started yet.
    let find = awaited.as_deref().or(resume);
    let find = find.filter(|_| apart || args.preview);
    let find = find.map(|id| match args.host.as_ref().filter(|_| args.preview) {
        Some(host) => format!("{host}/{id}"),
        None => id.to_owned(),
    });
    // A preview with a whole ID asks nobody before it draws.
    let is_whole = |address: &str| {
        let id = address.rsplit('/').next();
        id.is_some_and(smelt_session::is_session_id)
    };
    let shown = match find {
        Some(address) if args.preview && is_whole(&address) => Some(here.session(&address)),
        Some(address) => match here.find(&address).await {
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
    if let Some(id) = resume.filter(|_| args.host.is_none()) {
        match restore_canonical_session_cwd_for_launch(&env, id) {
            Ok(restored) => cwd = restored.unwrap_or(cwd),
            // Nobody watches a session in the background, so it must not work
            // in a directory that its conversation is not about.
            Err(error) if kind == LaunchKind::Detached => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
            Err(_) => {}
        }
    }
    let session_flags = |explicit: &[(String, Option<std::ffi::OsString>)]| {
        let flags = restart::session_flags(explicit);
        flags
            .map(|(name, value)| restart::flag(name, value))
            .collect::<Vec<_>>()
    };

    if kind == LaunchKind::Acp {
        if resume_flag.is_some() {
            eprintln!("error: --acp opens sessions through the client; drop --resume");
            std::process::exit(2);
        }
        if cfg!(not(unix)) {
            eprintln!("error: --acp needs Unix");
            std::process::exit(1);
        }
        let shutdown = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(cancel_on_signal(Arc::clone(&shutdown)));
        let sessions = acp::Sessions {
            host: here.clone(),
            flags: session_flags(&args.explicit_flags),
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
    if kind == LaunchKind::Window
        && agent_session
        && !has_provider_cli_flags
        && default_init_lua.as_deref().is_some_and(|p| !p.exists())
        && !setup::has_authed_provider()
        && !setup::run_initial_setup(default_init_lua.as_deref().unwrap()).await
    {
        std::process::exit(1);
    }

    let start_on = args.host.take().filter(|_| !args.preview);
    let (initial_message, shows) = match (start_on, shown) {
        (Some(host), _) => {
            let start = smelt_control::Start {
                task: initial_message,
                host: Some(host),
                resume: resume_flag.clone(),
                cwd: host_cwd,
                model: args.model.take(),
                mode: args.mode.take(),
                reasoning: args.reasoning_effort.take(),
                idle_exit: Some(HOST_IDLE_EXIT.as_secs()),
                ..Default::default()
            };
            let shows = open_on_host(&here, start).await.unwrap_or_else(|error| {
                eprintln!("error: {error}");
                std::process::exit(1);
            });
            (None, Some(shows))
        }
        (None, Some(client)) => {
            let opening = match (args.preview, &awaited) {
                (true, Some(_)) => tui::app::Opening::Await,
                (true, None) => tui::app::Opening::Runs,
                // The host that its address names starts it, if need be.
                _ if !client.host().is_here() => tui::app::Opening::Runs,
                _ => tui::app::Opening::Launch(session_flags(&args.explicit_flags)),
            };
            let shows = tui::app::Shows {
                client,
                opening,
                preview: args.preview,
            };
            (initial_message, Some(shows))
        }
        (None, None) => (initial_message, None),
    };
    // Whether this process runs the agent.
    let runs_session = agent_session && shows.is_none();
    if !runs_session {
        args.ephemeral = true;
    }

    // Git runs while Lua loads; the workspace reads the result when it is built.
    smelt_worktree::ProjectSnapshot::prefetch(env.cwd().to_path_buf());

    let resolution_startup = smelt_perf::perf::begin("startup:resolution");
    let clock: Arc<dyn protocol::clock::Clock> = Arc::new(protocol::clock::RealClock);
    let resolved = if !has_ui {
        tui::lua::register_host_extensions(&mut lua_runtime);
        if let Err(err) = lua_runtime.load_host(&cwd) {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
        smelt_harness::startup::resolve(
            startup::parse(&args, &env),
            lua_runtime.to_config(),
            &lua_runtime.mode_names(),
        )
    } else {
        smelt_harness::startup::resolve_provisional(
            &startup::parse(&args, &env),
            lua_runtime.to_config(),
            &lua_runtime.mode_names(),
        )
    };
    let smelt_harness::startup::ResolvedStartup {
        runtime,
        overrides: startup_overrides,
        selections: startup_selections,
        managed_models,
    } = resolved.unwrap_or_else(|error| {
        eprintln!("error: {error}");
        std::process::exit(1);
    });
    // Language servers serve the agent's tools.
    if runs_session {
        lua_runtime
            .shared()
            .session
            .lsp
            .configure_detached(runtime.lsp.clone(), &cwd, env.home());
    }

    if let Some(level) = protocol::log::parse_level(&args.log_level) {
        protocol::log::set_level(level);
    } else {
        eprintln!(
            "warning: invalid --log-level {}, defaulting to info",
            args.log_level
        );
    }

    if has_ui {
        smelt_perf::perf::record_value("startup:syntax_warmup_scheduled", 1);
        std::thread::spawn(tui::warm_up_syntect);
    }

    drop(resolution_startup);

    // Share one client across TUI startup tasks (auth refresh and
    // context-window fetch). Headless uses only the engine's client. Loading
    // TLS roots takes milliseconds, so it overlaps service startup.
    let startup_http_client = has_ui.then(|| {
        std::thread::spawn(|| {
            smelt_llm::http_client_builder()
                .user_agent(concat!("smelt/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_else(|_| smelt_llm::http_client())
        })
    });
    let services_startup = smelt_perf::perf::begin("startup:services");
    let (app_event_tx, app_event_rx) = tokio::sync::mpsc::unbounded_channel();
    let headless_cancel = Arc::new(tokio::sync::Notify::new());
    if has_ui {
        tui::signals::watch(app_event_tx.clone()).expect("install signal handlers");
    } else {
        tokio::spawn(cancel_on_signal(Arc::clone(&headless_cancel)));
    }

    let cwd = env.cwd();
    let instructions = if args.no_system_prompt {
        None
    } else {
        smelt_core::instructions::load(env.config_dir(), &cwd)
    };
    // Both reload and restart must find the same file after a cwd change.
    let mut system_prompt_path: Option<std::path::PathBuf> = None;
    let system_prompt_override = if args.no_system_prompt {
        Some(String::new())
    } else {
        args.system_prompt.take().map(|s| {
            let path = std::path::Path::new(&s);
            if path.is_file() {
                let pb = cwd.join(path);
                let content = std::fs::read_to_string(&pb).unwrap_or_else(|e| {
                    eprintln!(
                        "error: failed to read system prompt file {}: {e}",
                        pb.display()
                    );
                    std::process::exit(1);
                });
                system_prompt_path = Some(pb);
                content
            } else {
                s
            }
        })
    };

    // Extra skill search roots (today the empty default; once a Lua API
    // for declaring them lands, plumb the resolved list through here).
    let skill_extra_paths: Vec<std::path::PathBuf> = Vec::new();
    let (prompt_inputs, skill_loader) = smelt_core::prompt_inputs::PromptInputs::load(
        &env,
        skill_extra_paths,
        system_prompt_path.clone(),
        instructions,
        system_prompt_override,
    );

    // Without a session here no tool runs, so no MCP server or engine starts.
    let services = if runs_session {
        smelt_harness::startup::Services::start(&runtime.mcp, &cwd, Arc::clone(&clock))
    } else {
        smelt_harness::startup::Services::idle(&cwd)
    };
    drop(services_startup);

    let color_mode = match args.color {
        ColorMode::Auto => smelt_harness::headless::ColorMode::Auto,
        ColorMode::Always => smelt_harness::headless::ColorMode::Always,
        ColorMode::Never => smelt_harness::headless::ColorMode::Never,
    };

    let session_persistence = if args.ephemeral {
        match smelt_session::SessionPersistence::ephemeral() {
            Ok(persistence) => persistence,
            Err(err) => {
                eprintln!("error: failed to create ephemeral session directory: {err}");
                std::process::exit(1);
            }
        }
    } else {
        smelt_session::SessionPersistence::Persistent
    };

    if !has_ui {
        let project = smelt_worktree::project_context(
            &cwd,
            Some(std::path::Path::new(&runtime.settings.worktree_root)),
        );
        let core = smelt_core::Core::new(
            runtime,
            services.engine,
            Arc::clone(&clock),
            Arc::clone(&env),
            smelt_core::CoreOptions {
                startup_overrides,
                skills: Some(Arc::clone(&skill_loader)),
                mcp: Some(services.mcp),
                ..smelt_core::CoreOptions::new(lua_runtime.shared(), project, prompt_inputs)
            },
        );
        let (session, handle, events) =
            smelt_harness::session::Session::new(core, lua_runtime, session_persistence);
        if kind == LaunchKind::OneShot && resume_flag.as_deref() == Some("") {
            eprintln!("error: --resume needs a session id without a terminal UI");
            std::process::exit(2);
        }
        let output_format = match args.format {
            OutputFormat::Text => smelt_harness::headless::OutputFormat::Text,
            OutputFormat::Json => smelt_harness::headless::OutputFormat::Json,
        };
        let sink =
            smelt_harness::headless::HeadlessSink::new(output_format, color_mode, args.verbose);
        let client = smelt_harness::headless::HeadlessClient::new(sink, headless_cancel);
        let resume = resume_flag.map(smelt_harness::session::Open::Resume);
        let run = async move {
            if let Some(resume) = resume {
                handle.open(resume).await?;
            }
            Ok::<_, String>(client.run(handle, events, initial_message.unwrap()).await)
        };
        let ((), exit) = tokio::join!(session.run(), run);
        match exit {
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
            Ok(exit) if exit != smelt_harness::headless::HeadlessExit::Success => {
                std::process::exit(exit.code());
            }
            Ok(_) => {}
        }
    } else {
        let startup_http_client = startup_http_client
            .expect("the TUI starts its HTTP client")
            .join()
            .expect("build startup HTTP client");
        let tui_construct_startup = smelt_perf::perf::begin("startup:tui_construct");
        let lua_runtime = tui::lua::LuaRuntime::from_core(lua_runtime);
        let mut app = tui::app::TuiApp::new(
            runtime,
            startup_overrides,
            services.engine,
            lua_runtime,
            Arc::clone(&clock),
            Arc::clone(&env),
            tui::app::TuiAppOptions {
                app_events: Some((app_event_tx, app_event_rx)),
                managed_models: Some(managed_models),
                skills: Some(Arc::clone(&skill_loader)),
                mcp: Some(services.mcp),
                prompt_inputs: Some(prompt_inputs),
                startup_selections,
                session_persistence,
                origin: args.origin,
                shows,
            },
        );
        drop(tui_construct_startup);
        let handoff = launched.handoff_path.and_then(|path| {
            tui::app::handoff::Handoff::take(&path)
                .inspect_err(|error| eprintln!("smelt: read handoff: {error}"))
                .ok()
        });
        let options = tui::app::RunOptions {
            screen: terminal.then(|| tui::app::ScreenOptions {
                resume_token: launched.resume_token.clone(),
                // The shell command stands above, unless a restart comes after
                // the line it already printed. A Lua subcommand prints only an
                // error, which goes right under the command.
                blank_line: agent_session && handoff.is_none(),
            }),
            stay: match kind {
                LaunchKind::Detached => {
                    tui::app::Stay::Background(args.idle_exit.map(std::time::Duration::from_secs))
                }
                _ => tui::app::Stay::Attended,
            },
            logs: logging::logs_dir(),
        };
        app.run(startup_http_client, initial_message, options, handoff)
            .await;
        // Fire the exit-time `unload` event. The TUI is torn down at this
        // point so stdout is in cooked mode - plugins (e.g. the bundled
        // resume-hint banner) can `print(...)` straight to the user's
        // terminal scrollback.
        for error in app.shutdown_lua() {
            eprintln!("smelt: {error}");
        }
        let exit = app.quit_exit().cloned().unwrap_or_default();
        if let Some(message) = &exit.message {
            eprintln!("{message}");
        }
        if let Some(next) = app.restart() {
            let handoff = next
                .handoff
                .save(env.runtime_dir())
                .inspect_err(|error| eprintln!("smelt: write handoff: {error}"))
                .ok();
            let explicit_flags = match next.same_session {
                true => args.explicit_flags.as_slice(),
                false => &[],
            };
            let mut argv = next.argv;
            // A session without a terminal goes on as what it was started as,
            // also when nothing of it is saved yet.
            let stays = match kind {
                LaunchKind::Detached => Some("--detached"),
                LaunchKind::Attended => Some("--attended"),
                _ => None,
            };
            if let Some(stays) = stays {
                argv.truncate(1);
                argv.extend([
                    stays.into(),
                    format!("--session-id={}", app.shown_session()),
                ]);
            }
            return Some(restart::Restart::new(
                argv,
                handoff,
                restart_config,
                explicit_flags,
                next.selections,
                system_prompt_path,
                launched.resume_token,
            ));
        }
        smelt_perf::perf::print_summary();
        if exit.code != 0 {
            std::process::exit(exit.code);
        }
        return None;
    }
    smelt_perf::perf::print_summary();
    None
}

/// How long a session started on another machine waits there without work and
/// without anyone showing it. It continues when it is resumed.
const HOST_IDLE_EXIT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The session on another machine that `start` starts, or that runs there
/// already. Its UI does not wait for it, only for `ssh`, which may ask for a
/// passphrase while the terminal is still free.
async fn open_on_host(
    here: &smelt_control::Host,
    mut start: smelt_control::Start,
) -> Result<tui::app::Shows, smelt_control::SessionError> {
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
    Ok(tui::app::Shows {
        client,
        opening: tui::app::Opening::Start(Box::new(start)),
        preview: false,
    })
}

async fn cancel_on_signal(cancel: Arc<tokio::sync::Notify>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let interrupt = signal(SignalKind::interrupt());
        let mut interrupt = interrupt.expect("failed to install SIGINT handler");
        let terminate = signal(SignalKind::terminate());
        let mut terminate = terminate.expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    cancel.notify_one();
}
